import { useCallback, useEffect, useState } from 'react';
import {
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Copy,
  Download,
  KeyRound,
  Loader2,
  RefreshCw,
  ShieldCheck,
  TriangleAlert,
} from 'lucide-react';
import {
  e2eeAbortRootRotation,
  e2eeApproveEnrollment,
  e2eeBeginEnrollment,
  e2eeBeginRootRotation,
  e2eeBootstrap,
  e2eeCommitRecoveryCode,
  e2eeCommitRootRotation,
  e2eeEnrollmentStatus,
  e2eePendingEnrollments,
  e2eePrepareRecoveryCode,
  e2eePublishInitialSnapshot,
  e2eeRecoverWithCode,
  e2eeRestoreLatestSnapshot,
  e2eeStatus,
  saveTextFile,
  type AuthInfo,
  type E2eeClientStatus,
  type E2eeEnrollmentBeginResult,
  type E2eePendingEnrollment,
} from '@/lib/tauri';
import { Modal } from '@/components/ui/Modal';
import { ErrorNotice } from '@/components/ui/ErrorNotice';
import { parseApiError, type ApiErrorInfo } from '@/lib/syncErrors';
import { notify, notifyError } from '@/lib/notify';
import { listen } from '@/lib/events';
import { ensureE2eeRestoreListeners, useE2eeRestoreStore } from '@/stores/e2eeRestoreStore';

interface Props {
  auth: AuthInfo;
}

function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

function formatLocalDateTime(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function recoveryFileName() {
  const now = new Date();
  const stamp = `${now.getFullYear()}${String(now.getMonth() + 1).padStart(2, '0')}${String(now.getDate()).padStart(2, '0')}`;
  return `siku-recovery-code-${stamp}.txt`;
}

/**
 * Account-level E2EE controls: key bootstrap, one-time recovery-code
 * confirmation, first encrypted snapshot, new-device approval and recovery.
 */
export function E2eeSettings({ auth }: Props) {
  const [status, setStatus] = useState<E2eeClientStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState('');
  const [snapshotProgress, setSnapshotProgress] = useState<{
    phase: string;
    done_bytes: number;
    total_bytes: number;
  } | null>(null);
  const [error, setError] = useState<ApiErrorInfo | null>(null);
  const [notice, setNotice] = useState('');
  const [recoveryCode, setRecoveryCode] = useState('');
  const [recoveryConfirmed, setRecoveryConfirmed] = useState(false);
  const [recoveryOpen, setRecoveryOpen] = useState(false);
  const [recoveryMode, setRecoveryMode] = useState<'initial' | 'regenerate' | 'rotate'>('initial');
  const [recoveryInput, setRecoveryInput] = useState('');
  const [recoveryInputOpen, setRecoveryInputOpen] = useState(false);
  const [forceRestore, setForceRestore] = useState(false);
  const [pendingEnrollments, setPendingEnrollments] = useState<E2eePendingEnrollment[]>([]);
  const [enrollment, setEnrollment] = useState<E2eeEnrollmentBeginResult | null>(null);
  const [enrollmentState, setEnrollmentState] = useState('');
  const [copied, setCopied] = useState(false);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const restoreProgress = useE2eeRestoreStore((state) => state.progress);
  const restoreRunning = useE2eeRestoreStore((state) => state.running);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const next = await e2eeStatus();
      setStatus(next);
      if (next.pending_recovery_code) {
        setRecoveryCode(next.pending_recovery_code);
        setRecoveryConfirmed(false);
        if (next.state === 'pending') {
          setRecoveryMode('initial');
          setRecoveryOpen(true);
        } else if (next.rotation_pending) {
          setRecoveryMode('rotate');
        } else if (next.state === 'active') {
          setRecoveryMode('regenerate');
        }
      }
      setError(null);
    } catch (e) {
      setError(parseApiError(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [auth.user_id, refresh]);

  useEffect(() => {
    ensureE2eeRestoreListeners();
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    listen<{ phase: string; done_bytes: number; total_bytes: number }>(
      'e2ee:snapshot_progress',
      (event) => setSnapshotProgress(event.payload),
    ).then((u) => {
      unlisten = u;
    });
    return () => unlisten?.();
  }, []);

  // Existing trusted devices poll for enrollment requests while the settings
  // section is open. The relay requires an online approval; this makes the
  // existing device visible to the new device without any push channel.
  useEffect(() => {
    if (!status || status.state !== 'active' || !status.local_ready) {
      setPendingEnrollments([]);
      return;
    }
    let stopped = false;
    const load = async () => {
      try {
        const list = await e2eePendingEnrollments();
        if (!stopped) setPendingEnrollments(list);
      } catch {
        // A transient refresh failure must not clear the last known list.
      }
    };
    void load();
    const timer = window.setInterval(load, 5000);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [status]);

  useEffect(() => {
    if (!enrollment) return;
    let stopped = false;
    const poll = async () => {
      try {
        const result = await e2eeEnrollmentStatus(enrollment.request_id);
        if (stopped) return;
        setEnrollmentState(result.status);
        if (result.local_ready) {
          setEnrollment(null);
          setEnrollmentState('');
          await refresh();
        }
      } catch {
        // Keep the request visible; the user can retry with the refresh button.
      }
    };
    const timer = window.setInterval(poll, 3000);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [enrollment, refresh]);

  const run = async (label: string, fn: () => Promise<void>) => {
    setBusy(label);
    setError(null);
    setNotice('');
    try {
      await fn();
    } catch (e) {
      setError(parseApiError(e));
    } finally {
      setBusy('');
      setSnapshotProgress(null);
    }
  };

  const copyRecoveryCode = async () => {
    if (!navigator.clipboard) return;
    await navigator.clipboard.writeText(recoveryCode);
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  const downloadRecoveryCode = async () => {
    const content = [
      '思库端到端加密恢复码\n',
      '请离线保存。任何拥有此恢复码的人都能恢复你的云端加密数据。\n',
      '思库支持人员无法替你找回此恢复码。\n\n',
      recoveryCode,
      '\n',
    ].join('');
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: recoveryFileName(),
        filters: [{ name: '文本文件', extensions: ['txt'] }],
      });
      if (!target) return;
      await saveTextFile(target, content);
      notify('恢复码文件已保存');
    } catch (err) {
      notifyError(err, '保存恢复码失败');
    }
  };

  const handleBootstrap = () =>
    run('创建加密密钥', async () => {
      const result = await e2eeBootstrap();
      setRecoveryCode(result.recovery_code);
      setRecoveryConfirmed(false);
      setRecoveryMode('initial');
      setRecoveryOpen(true);
      await refresh();
    });

  const handlePublish = () =>
    run('上传首次加密快照', async () => {
      await e2eePublishInitialSnapshot(true);
      setRecoveryOpen(false);
      setRecoveryCode('');
      setRecoveryConfirmed(false);
      await refresh();
      setNotice('端到端加密已启用，首次加密快照已上传。');
    });

  const handlePrepareRecovery = () =>
    run('生成恢复码', async () => {
      const result = await e2eePrepareRecoveryCode();
      setRecoveryCode(result.recovery_code);
      setRecoveryConfirmed(false);
      setRecoveryMode('regenerate');
      setRecoveryOpen(true);
      await refresh();
    });

  const handleBeginRotation = (mode: 'current_device_only' | 'all_devices') => {
    const allDevices = mode === 'all_devices';
    const warning = allDevices
      ? '全部设备轮换会保留所有已批准设备，要求所有设备在线且已同步；其他设备需要下载最新云端数据。尚未同步的改动可能丢失，且不会自动降级为仅当前设备。继续？'
      : '轮换根密钥只会保留当前设备：其他设备会被撤销，需要重新批准或使用新恢复码恢复；本机或其他设备尚未同步的改动可能丢失。请确认本机已同步后再继续。继续？';
    if (!window.confirm(warning)) {
      return;
    }
    void run(allDevices ? '全部设备轮换' : '轮换根密钥', async () => {
      const result = await e2eeBeginRootRotation(mode);
      setRecoveryCode(result.recovery_code);
      setRecoveryConfirmed(false);
      setRecoveryMode('rotate');
      setRecoveryOpen(true);
      await refresh();
      setNotice(
        allDevices
          ? '全部设备轮换正在等待保存新恢复码并提交；请保持所有设备在线。'
          : '根密钥轮换正在等待保存新恢复码并提交。',
      );
    });
  };

  const handleCommitRotation = () => {
    const allDevices = status?.rotation_mode === 'all_devices';
    void run('提交根密钥轮换', async () => {
      const result = await e2eeCommitRootRotation(true);
      setRecoveryOpen(false);
      setRecoveryCode('');
      setRecoveryConfirmed(false);
      await refresh();
      setNotice(
        allDevices
          ? `根密钥已轮换到版本 ${result.key_version}。其他设备将采纳新密钥并需要下载最新云端数据。`
          : `根密钥已轮换到版本 ${result.key_version}。其他设备需要重新批准。`,
      );
    });
  };

  const handleAbortRotation = () => {
    if (!window.confirm('取消根密钥轮换会恢复旧密钥和旧恢复码，新恢复码将失效。继续？')) {
      return;
    }
    void run('取消根密钥轮换', async () => {
      await e2eeAbortRootRotation();
      setRecoveryOpen(false);
      setRecoveryCode('');
      setRecoveryConfirmed(false);
      await refresh();
      setNotice('已取消根密钥轮换，旧密钥和旧恢复码继续有效。');
    });
  };

  const handleCommitRecovery = () =>
    run('更新恢复码', async () => {
      await e2eeCommitRecoveryCode(true);
      setRecoveryOpen(false);
      setRecoveryCode('');
      setRecoveryConfirmed(false);
      await refresh();
      setNotice('恢复码已更新，旧恢复码已失效。');
    });

  const handleRestore = () =>
    run('下载云端数据', async () => {
      const result = await e2eeRestoreLatestSnapshot(forceRestore);
      await refresh();
      setNotice(
        `云端数据已下载完成：${result.blob_count} 个附件，${result.applied_rows} 行数据已导入。`,
      );
    });

  const handleRecover = () => {
    const recoveringPending = status?.state === 'pending';
    void run('使用恢复码恢复', async () => {
      await e2eeRecoverWithCode(recoveryInput.trim());
      setRecoveryInput('');
      setRecoveryInputOpen(false);
      await refresh();
      setNotice(
        recoveringPending
          ? 'Root Key 已恢复。请确认恢复码并上传首次加密快照。'
          : 'Root Key 已恢复。如果本机还没有数据快照，请继续恢复最新快照。',
      );
    });
  };

  const handleBeginEnrollment = () =>
    run('请求加入', async () => {
      const result = await e2eeBeginEnrollment();
      setEnrollment(result);
      setEnrollmentState('pending');
      setNotice('已向已有设备发起批准请求。请核对两端的验证码。');
    });

  const handleApprove = (requestId: string) =>
    run('批准设备', async () => {
      await e2eeApproveEnrollment(requestId);
      setNotice('已批准该设备。请让新设备继续下载云端数据。');
    });

  const pendingCount = pendingEnrollments.length;
  const setup = status?.state === 'none' || status?.state === 'required';
  const pending = status?.state === 'pending';
  const active = status?.state === 'active';

  return (
    <div className="space-y-2 pt-1">
      <div className="flex items-center justify-between">
        <div className="text-xs font-medium text-text-secondary flex items-center gap-1.5">
          <ShieldCheck size={13} className="text-primary" /> 端到端加密
        </div>
        <button
          onClick={() => void refresh()}
          disabled={loading || Boolean(busy)}
          className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-primary disabled:opacity-30 transition-colors"
        >
          {loading ? <Loader2 size={11} className="animate-spin" /> : <RefreshCw size={11} />}
          刷新
        </button>
      </div>

      <div className="px-3 py-3 bg-surface border border-surface-hover rounded-lg space-y-2">
        {error && (
          <ErrorNotice
            error={error}
            title="端到端加密状态失败"
            onDismiss={() => setError(null)}
          />
        )}
        {status && !status.secret_storage_available && (
          <div className="text-[11px] leading-relaxed text-amber-500/90">
            本机系统密钥链不可用。已经启用的 E2EE 账号仍可使用旧的本机密钥；新设备启用 E2EE
            前需要先解锁或配置系统密钥链，避免把设备私钥写入明文存储。
          </div>
        )}
        {!status && loading && (
          <div className="flex items-center gap-2 text-xs text-text-secondary/60">
            <Loader2 size={12} className="animate-spin" /> 正在检查加密状态…
          </div>
        )}

        {setup && (
          <div className="space-y-2">
            <div className="text-xs text-text-primary font-medium">尚未启用端到端加密</div>
            <div className="text-[11px] leading-relaxed text-text-secondary/75">
              {status?.state === 'required'
                ? '当前客户端已停用旧的明文同步路径；请先启用端到端加密，保存恢复码后再继续同步。'
                : '启用后，笔记、对话、智能体输出和附件会在本机加密后再上传。云端无法解密；变更同步仍由本机密钥完成。'}
            </div>
            <button
              onClick={() => void handleBootstrap()}
              disabled={Boolean(busy)}
              className="flex items-center gap-1.5 px-3 py-1.5 bg-primary text-primary-foreground text-xs rounded-lg hover:bg-primary-hover disabled:opacity-50"
            >
              {busy ? <Loader2 size={12} className="animate-spin" /> : <KeyRound size={12} />}
              {busy || '启用端到端加密'}
            </button>
          </div>
        )}

        {pending && (
          <div className="space-y-2">
            <div className="text-xs text-text-primary font-medium">等待首次加密快照上传</div>
            {status.local_ready ? (
              <>
                <div className="text-[11px] text-text-secondary/75">
                  本机已经生成 Root Key。请保存恢复码，然后上传首次加密快照并激活账号。
                </div>
                <div className="flex flex-wrap gap-2">
                  {recoveryCode && (
                    <button
                      onClick={() => {
                        setRecoveryMode('initial');
                        setRecoveryOpen(true);
                      }}
                      className="flex items-center gap-1.5 px-2.5 py-1.5 bg-surface-hover text-text-primary text-[11px] rounded-lg hover:bg-surface transition-colors"
                    >
                      <KeyRound size={12} /> 查看恢复码
                    </button>
                  )}
                  <button
                    onClick={() => {
                      setRecoveryMode('initial');
                      setRecoveryOpen(true);
                    }}
                    disabled={Boolean(busy) || !recoveryCode}
                    className="flex items-center gap-1.5 px-3 py-1.5 bg-primary text-primary-foreground text-[11px] rounded-lg hover:bg-primary-hover disabled:opacity-50"
                  >
                    {busy ? <Loader2 size={12} className="animate-spin" /> : <ShieldCheck size={12} />}
                    {busy || '确认恢复码并上传快照'}
                  </button>
                </div>
              </>
            ) : (
              <div className="space-y-2">
                <div className="text-[11px] leading-relaxed text-text-secondary/75">
                  账号仍在等待首次加密快照。本机没有 Root Key：如果另一台设备保留了初始化状态，请先在那台设备完成首次快照；否则请使用初始化时保存的恢复码。没有可用设备且恢复码丢失时，云端数据无法恢复。
                </div>
                <div className="flex flex-wrap gap-2">
                  <button
                    onClick={() => setRecoveryInputOpen((v) => !v)}
                    className="flex items-center gap-1.5 px-2.5 py-1.5 bg-surface border border-surface-hover text-text-primary text-[11px] rounded-lg hover:bg-surface-hover"
                  >
                    <KeyRound size={12} /> 使用恢复码
                  </button>
                </div>
                {recoveryInputOpen && (
                  <div className="space-y-2">
                    <textarea
                      value={recoveryInput}
                      onChange={(e) => setRecoveryInput(e.target.value)}
                      placeholder="粘贴恢复码"
                      rows={3}
                      className="w-full px-2.5 py-2 bg-surface border border-surface-hover rounded-lg text-[11px] font-mono text-text-primary outline-none focus:border-focus"
                    />
                    <button
                      onClick={() => void handleRecover()}
                      disabled={Boolean(busy) || !recoveryInput.trim()}
                      className="px-3 py-1.5 bg-amber-500/80 text-white text-[11px] rounded-lg hover:bg-amber-500 disabled:opacity-50"
                    >
                      {busy ? '恢复中…' : '恢复 Root Key'}
                    </button>
                  </div>
                )}
              </div>
            )}
          </div>
        )}

        {status && status.rotation_pending && (
          <div className="space-y-2 px-2.5 py-2 bg-amber-500/10 border border-amber-500/30 rounded-lg">
            <div className="text-[11px] text-amber-300 font-medium">根密钥轮换待确认</div>
            <div className="text-[10px] leading-relaxed text-text-secondary/75">
              {status.rotation_mode === 'all_devices'
                ? '新恢复码尚未确认，自动同步已暂停。请先保存新恢复码并提交；提交后会保留其他设备，但其他设备需要下载最新云端数据。'
                : '新恢复码尚未确认，自动同步已暂停。请先保存新恢复码并提交；提交后其他设备将被撤销。'}
              {status.rotation_key_version ? ` 目标密钥版本 ${status.rotation_key_version}。` : ''}
            </div>
            <div className="flex flex-wrap gap-2">
              <button
                onClick={() => {
                  setRecoveryMode('rotate');
                  setRecoveryOpen(true);
                }}
                disabled={Boolean(busy)}
                className="flex items-center gap-1.5 px-2.5 py-1.5 bg-primary text-primary-foreground text-[11px] rounded-lg hover:bg-primary-hover disabled:opacity-50"
              >
                {busy ? <Loader2 size={11} className="animate-spin" /> : <KeyRound size={11} />}
                保存并提交轮换
              </button>
              <button
                onClick={() => void handleAbortRotation()}
                disabled={Boolean(busy)}
                className="px-2.5 py-1.5 bg-surface border border-surface-hover text-text-primary text-[11px] rounded-lg hover:bg-surface-hover disabled:opacity-50"
              >
                取消轮换
              </button>
            </div>
          </div>
        )}

        {active && status.local_ready && status.snapshot_ready && (
          <div className="flex items-start gap-2">
            <CheckCircle2 size={14} className="text-emerald-400 mt-0.5 shrink-0" />
            <div className="space-y-0.5">
              <div className="text-xs text-text-primary font-medium">端到端加密已启用</div>
              <div className="text-[11px] text-text-secondary/70">
                本机已获得 Root Key，云端数据已下载。
              </div>
              <div className="text-[11px] text-text-secondary/70">
                {status.pending_recovery_code
                  ? '新的恢复码待确认保存'
                  : status.recovery_updated_at
                    ? `恢复码已设置 · 更新于 ${formatLocalDateTime(status.recovery_updated_at)}`
                    : '恢复码已设置'}
              </div>
              {!status.rotation_pending && (
                <>
                  <div className="mt-2 flex flex-wrap items-center gap-2">
                    <button
                      onClick={() => {
                        if (status.pending_recovery_code && recoveryCode) {
                          setRecoveryMode('regenerate');
                          setRecoveryOpen(true);
                        } else {
                          void handlePrepareRecovery();
                        }
                      }}
                      disabled={Boolean(busy)}
                      className="flex items-center gap-1.5 px-2.5 py-1 bg-surface border border-surface-hover text-text-primary text-[10px] rounded-lg hover:bg-surface-hover disabled:opacity-50"
                    >
                      {busy ? <Loader2 size={11} className="animate-spin" /> : <KeyRound size={11} />}
                      {status.pending_recovery_code ? '保存新恢复码' : '更新恢复码'}
                    </button>
                    <button
                      onClick={() => setAdvancedOpen((open) => !open)}
                      className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-text-primary transition-colors"
                    >
                      高级操作
                      {advancedOpen ? <ChevronUp size={11} /> : <ChevronDown size={11} />}
                    </button>
                  </div>
                  {advancedOpen && (
                    <div className="mt-2 rounded-lg border border-surface-hover bg-surface/60 px-2.5 py-2 space-y-2">
                      <div className="text-[10px] text-text-secondary/60">
                        当前密钥版本 {status.key_version ?? '?'}
                      </div>
                      <button
                        onClick={() => handleBeginRotation('current_device_only')}
                        disabled={Boolean(busy)}
                        className="flex items-center gap-1.5 px-2.5 py-1 bg-surface border border-amber-500/30 text-amber-300 text-[10px] rounded-lg hover:bg-amber-500/10 disabled:opacity-50"
                      >
                        <ShieldCheck size={11} /> 轮换（仅当前设备）
                      </button>
                      <div className="text-[10px] leading-relaxed text-text-secondary/60">
                        只保留本机，其他设备将被撤销；这些设备需要重新批准或使用新恢复码恢复。
                      </div>
                      <button
                        onClick={() => handleBeginRotation('all_devices')}
                        disabled={Boolean(busy)}
                        className="flex items-center gap-1.5 px-2.5 py-1 bg-surface border border-amber-500/30 text-amber-300 text-[10px] rounded-lg hover:bg-amber-500/10 disabled:opacity-50"
                      >
                        <ShieldCheck size={11} /> 轮换（全部设备）
                      </button>
                      <div className="text-[10px] leading-relaxed text-text-secondary/60">
                        保留所有已批准设备，要求全部在线；其他设备需要下载最新云端数据。
                      </div>
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
        )}

        {active && status.local_ready && !status.snapshot_ready && (
          <div className="space-y-2">
            <div className="text-xs text-text-primary font-medium">这台设备已获得密钥，还需要下载云端数据</div>
            <div className="text-[11px] leading-relaxed text-text-secondary/75">
              下载完成后，这台设备才会加入同步。这里只会下载云端数据，不会修改云端内容。
            </div>
            {restoreProgress && (
              <div className="space-y-1 rounded-lg border border-surface-hover bg-surface/60 px-2.5 py-2">
                <div className="flex items-center justify-between gap-2 text-[11px]">
                  <span className="text-text-secondary">
                    {restoreProgress.phase === 'preparing'
                      ? '正在准备下载…'
                      : restoreProgress.phase === 'downloading'
                        ? '正在下载云端数据…'
                        : restoreProgress.phase === 'applying'
                          ? '正在写入本地数据…'
                          : restoreProgress.phase === 'done'
                            ? '云端数据已下载完成'
                            : '云端数据下载失败'}
                  </span>
                  {restoreProgress.objects_total > 0 && (
                    <span className="tabular-nums text-text-secondary/70">
                      {Math.min(
                        100,
                        Math.round(
                          (restoreProgress.objects_done / restoreProgress.objects_total) * 100,
                        ),
                      )}
                      %
                    </span>
                  )}
                </div>
                <div className="h-1.5 w-full overflow-hidden rounded-full bg-surface-hover">
                  <div
                    className="h-full rounded-full bg-primary transition-[width] duration-200"
                    style={{
                      width: `${
                        restoreProgress.objects_total > 0
                          ? Math.min(
                              100,
                              Math.round(
                                (restoreProgress.objects_done / restoreProgress.objects_total) * 100,
                              ),
                            )
                          : 0
                      }%`,
                    }}
                  />
                </div>
                <div className="text-[10px] tabular-nums text-text-secondary/70">
                  {restoreProgress.objects_done} / {restoreProgress.objects_total} 个加密块
                  {' · '}已下载 {formatBytes(restoreProgress.bytes_done)}
                  {restoreProgress.cache_hits > 0
                    ? ` · 其中 ${restoreProgress.cache_hits} 个来自上次进度`
                    : ''}
                </div>
              </div>
            )}
            {!restoreRunning && restoreProgress?.phase !== 'done' && (
              <>
                <label className="flex items-center gap-2 text-[11px] text-text-secondary/80">
                  <input
                    type="checkbox"
                    checked={forceRestore}
                    onChange={(e) => setForceRestore(e.target.checked)}
                  />
                  本机已有数据时仍然继续
                </label>
                <button
                  onClick={() => void handleRestore()}
                  disabled={Boolean(busy)}
                  className="flex items-center gap-1.5 px-3 py-1.5 bg-primary text-primary-foreground text-[11px] rounded-lg hover:bg-primary-hover disabled:opacity-50"
                >
                  {busy ? <Loader2 size={12} className="animate-spin" /> : <RefreshCw size={12} />}
                  {busy || '下载云端数据'}
                </button>
              </>
            )}
          </div>
        )}

        {active && !status.local_ready && (
          <div className="space-y-2">
            <div className="text-xs text-text-primary font-medium">此设备还没有解密密钥</div>
            <div className="text-[11px] leading-relaxed text-text-secondary/75">
              新设备需要由一台在线的已授权设备批准。若没有可用的已有设备，可以使用离线恢复码。
            </div>
            <div className="flex flex-wrap gap-2">
              <button
                onClick={() => void handleBeginEnrollment()}
                disabled={Boolean(busy) || Boolean(enrollment)}
                className="flex items-center gap-1.5 px-3 py-1.5 bg-primary text-primary-foreground text-[11px] rounded-lg hover:bg-primary-hover disabled:opacity-50"
              >
                {busy ? <Loader2 size={12} className="animate-spin" /> : <ShieldCheck size={12} />}
                {busy || '请求已有设备批准'}
              </button>
              <button
                onClick={() => setRecoveryInputOpen((v) => !v)}
                className="flex items-center gap-1.5 px-3 py-1.5 bg-surface border border-surface-hover text-text-primary text-[11px] rounded-lg hover:bg-surface-hover"
              >
                <KeyRound size={12} /> 使用恢复码
              </button>
            </div>
            {recoveryInputOpen && (
              <div className="space-y-2">
                <textarea
                  value={recoveryInput}
                  onChange={(e) => setRecoveryInput(e.target.value)}
                  placeholder="粘贴恢复码"
                  rows={3}
                  className="w-full px-2.5 py-2 bg-surface border border-surface-hover rounded-lg text-[11px] font-mono text-text-primary outline-none focus:border-focus"
                />
                <button
                  onClick={() => void handleRecover()}
                  disabled={Boolean(busy) || !recoveryInput.trim()}
                  className="px-3 py-1.5 bg-amber-500/80 text-white text-[11px] rounded-lg hover:bg-amber-500 disabled:opacity-50"
                >
                  {busy ? '恢复中…' : '恢复 Root Key'}
                </button>
              </div>
            )}
          </div>
        )}

        {enrollment && (
          <div className="space-y-2 px-2.5 py-2 bg-amber-500/10 border border-amber-500/30 rounded-lg">
            <div className="text-[11px] text-amber-300 font-medium">
              等待已有设备批准
            </div>
            <div className="text-[10px] text-text-secondary/75">
              请在新设备和已有设备上核对验证码，只有两端一致才批准。
            </div>
            {enrollment.sas_candidates.length === 0 ? (
              <div className="text-[11px] text-text-secondary/75">
                没有在线的已批准设备。请改用恢复码。
              </div>
            ) : (
              <div className="space-y-1">
                {enrollment.sas_candidates.map((c) => (
                  <div key={c.device_id} className="flex items-center justify-between gap-2 text-[11px]">
                    <span className="font-mono text-text-secondary/70 truncate">{c.device_id}</span>
                    <span className="font-mono text-amber-200 tracking-wider">{c.sas}</span>
                  </div>
                ))}
              </div>
            )}
            <div className="text-[10px] text-text-secondary/60">
              状态：{enrollmentState || 'pending'} · 审批后会自动检查
            </div>
            <button
              onClick={() => {
                setEnrollment(null);
                setEnrollmentState('');
              }}
              className="text-[10px] text-text-secondary hover:text-text-primary"
            >
              取消这次加入请求
            </button>
          </div>
        )}
      </div>

      {pendingCount > 0 && (
        <div className="space-y-2">
          <div className="text-xs font-medium text-text-secondary flex items-center gap-1.5">
            <TriangleAlert size={12} className="text-amber-400" /> 待批准的新设备（{pendingCount}）
          </div>
          {pendingEnrollments.map((p) => (
            <div
              key={p.request_id}
              className="px-3 py-2 bg-amber-500/10 border border-amber-500/30 rounded-lg space-y-1.5"
            >
              <div className="flex items-center justify-between gap-2">
                <span className="text-[11px] text-text-primary">新设备</span>
                <span className="text-[10px] font-mono text-text-secondary/70 truncate">{p.device_id}</span>
              </div>
              <div className="text-[10px] text-text-secondary/70">
                请在两端核对验证码：
                <span className="ml-1.5 font-mono text-amber-200 tracking-wider">{p.sas}</span>
              </div>
              <button
                onClick={() => void handleApprove(p.request_id)}
                disabled={Boolean(busy)}
                className="px-2.5 py-1 text-[10px] rounded-md bg-amber-500/20 text-amber-300 hover:bg-amber-500/30 disabled:opacity-50"
              >
                验证码一致，批准
              </button>
            </div>
          ))}
        </div>
      )}

      {notice && <div className="text-xs text-emerald-400">{notice}</div>}

      {recoveryOpen && recoveryCode && (
        <Modal
          onClose={() => {
            if (!busy) setRecoveryOpen(false);
          }}
          backdropClassName="bg-black/60"
          className="w-full max-w-md bg-surface border border-surface-hover rounded-xl p-4 space-y-3"
        >
          <div className="flex items-center gap-2">
            <KeyRound size={16} className="text-amber-400" />
            <div className="text-sm font-medium text-text-primary">
              {recoveryMode === 'rotate'
                ? '保存轮换后的新恢复码'
                : recoveryMode === 'regenerate'
                  ? '保存新的恢复码'
                  : '保存端到端加密恢复码'}
            </div>
          </div>
          <div className="text-[11px] leading-relaxed text-text-secondary/80">
            {recoveryMode === 'rotate'
              ? '提交后当前设备保留新的 Root Key，其他设备的 E2EE 授权会被撤销；旧恢复码立即失效。请先把新恢复码保存到安全位置。'
              : recoveryMode === 'regenerate'
                ? '新恢复码只有在确认后才会生效；确认后旧恢复码立即失效。请先保存到安全位置。'
                : '恢复码是云端数据的唯一兜底。请将其保存在离线位置或密码管理器中。没有恢复码且所有设备丢失时，云端数据无法恢复；思库无法替你重置或找回。'}
          </div>
          <pre className="whitespace-pre-wrap break-all rounded-lg border border-surface-hover bg-background/60 p-3 font-mono text-[11px] text-text-primary">
            {recoveryCode}
          </pre>
          {error && (
            <ErrorNotice
              error={error}
              title={recoveryMode === 'rotate' ? '根密钥轮换失败' : '加密初始化失败'}
              onDismiss={() => setError(null)}
            />
          )}
          {snapshotProgress && busy && recoveryMode === 'initial' && (
            <div className="space-y-1.5 rounded-lg border border-surface-hover bg-background/40 p-2.5">
              <div className="flex items-center justify-between text-[11px] text-text-secondary/80">
                <span>
                  {snapshotProgress.phase === 'preparing'
                    ? '正在打包本地数据…'
                    : snapshotProgress.phase === 'finalizing'
                      ? '正在完成加密快照…'
                      : '正在上传加密快照'}
                </span>
                {snapshotProgress.total_bytes > 0 && (
                  <span className="font-mono">
                    {Math.min(
                      100,
                      Math.round(
                        (snapshotProgress.done_bytes / snapshotProgress.total_bytes) * 100,
                      ),
                    )}
                    %
                  </span>
                )}
              </div>
              <div className="h-1.5 overflow-hidden rounded-full bg-surface-hover">
                <div
                  className={`h-full rounded-full bg-primary transition-all ${
                    snapshotProgress.phase === 'preparing' ? 'animate-pulse' : ''
                  }`}
                  style={{
                    width:
                      snapshotProgress.phase === 'preparing'
                        ? '15%'
                        : `${Math.min(
                            100,
                            snapshotProgress.total_bytes > 0
                              ? (snapshotProgress.done_bytes /
                                  snapshotProgress.total_bytes) *
                                  100
                              : 0,
                          )}%`,
                  }}
                />
              </div>
              {snapshotProgress.total_bytes > 0 && (
                <div className="text-[10px] font-mono text-text-secondary/60">
                  {formatBytes(snapshotProgress.done_bytes)} /{' '}
                  {formatBytes(snapshotProgress.total_bytes)}
                </div>
              )}
            </div>
          )}
          <div className="flex flex-wrap gap-2">
            <button
              onClick={() => void copyRecoveryCode()}
              className="flex items-center gap-1.5 px-2.5 py-1.5 bg-surface border border-surface-hover text-text-primary text-[11px] rounded-lg hover:bg-surface-hover"
            >
              {copied ? <CheckCircle2 size={12} className="text-emerald-400" /> : <Copy size={12} />}
              {copied ? '已复制' : '复制'}
            </button>
            <button
              onClick={() => void downloadRecoveryCode()}
              className="flex items-center gap-1.5 px-2.5 py-1.5 bg-surface border border-surface-hover text-text-primary text-[11px] rounded-lg hover:bg-surface-hover"
            >
              <Download size={12} /> 下载文件
            </button>
          </div>
          <label className="flex items-start gap-2 text-[11px] text-text-secondary/80">
            <input
              type="checkbox"
              checked={recoveryConfirmed}
              onChange={(e) => setRecoveryConfirmed(e.target.checked)}
              className="mt-0.5"
            />
            我已将恢复码保存到安全位置，并理解丢失后无法恢复。
          </label>
          <div className="flex flex-wrap justify-end gap-2">
            {recoveryMode === 'rotate' && (
              <button
                onClick={() => void handleAbortRotation()}
                disabled={Boolean(busy)}
                className="px-3 py-1.5 text-[11px] text-amber-300 hover:text-amber-200 disabled:opacity-50"
              >
                取消轮换
              </button>
            )}
            <button
              onClick={() => setRecoveryOpen(false)}
              disabled={Boolean(busy)}
              className="px-3 py-1.5 text-[11px] text-text-secondary hover:text-text-primary disabled:opacity-50"
            >
              稍后处理
            </button>
            <button
              onClick={() => {
                if (recoveryMode === 'rotate') {
                  void handleCommitRotation();
                } else if (recoveryMode === 'regenerate') {
                  void handleCommitRecovery();
                } else {
                  void handlePublish();
                }
              }}
              disabled={Boolean(busy) || !recoveryConfirmed}
              className="px-3 py-1.5 bg-primary text-primary-foreground text-[11px] rounded-lg hover:bg-primary-hover disabled:opacity-50"
            >
              {busy
                ? recoveryMode === 'rotate'
                  ? '正在提交轮换…'
                  : recoveryMode === 'regenerate'
                    ? '正在更新恢复码…'
                    : '正在上传加密快照…'
                : recoveryMode === 'rotate'
                  ? '确认已保存并提交轮换'
                  : recoveryMode === 'regenerate'
                    ? '确认已保存并生效'
                    : '确认已保存并继续'}
            </button>
          </div>
        </Modal>
      )}
    </div>
  );
}
