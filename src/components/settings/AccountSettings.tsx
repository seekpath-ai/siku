import { useCallback, useEffect, useRef, useState } from 'react';
import {
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Cloud,
  Loader2,
  LogOut,
  RefreshCw,
  ShieldCheck,
  Smartphone,
  Trash2,
  User,
  X,
  Zap,
} from 'lucide-react';
import {
  authLogin,
  authLogout,
  authRegister,
  authSendCode,
  authStatus,
  deviceList,
  deviceRename,
  deviceRemove,
  storageOrderCreate,
  storageOrderList,
  storageOrderStatus,
  storagePlans,
  storageStatus,
  suggestDeviceName,
  type AccountDeviceRow,
  type AuthInfo,
  type StorageOrder,
  type StorageOrderCreateResult,
  type StoragePlan,
  type StorageStatus,
} from '@/lib/tauri';
import { openInBrowser } from '@/lib/externalLinks';
import { useDialog } from '@/hooks/useDialog';
import { Modal } from '@/components/ui/Modal';
import { ErrorNotice } from '@/components/ui/ErrorNotice';
import { parseApiError, type ApiErrorInfo } from '@/lib/syncErrors';
import { E2eeSettings } from './E2eeSettings';

/** 用量字节数转人类可读单位（GB/MB/KB）。 */
function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return '0 B';
  if (bytes >= 1 << 30) return `${(bytes / (1 << 30)).toFixed(1)} GB`;
  if (bytes >= 1 << 20) return `${(bytes / (1 << 20)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

/** RFC3339 时间转本地日期时间；解析失败时原样返回。 */
function formatDateTime(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function formatLastSeen(iso?: string | null): string {
  if (!iso) return '';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return '';
  const diff = Date.now() - d.getTime();
  if (diff < 60_000) return '刚刚';
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  if (diff < 7 * 86_400_000) return `${Math.floor(diff / 86_400_000)} 天前`;
  return formatDateTime(iso);
}

const ORDER_STATUS_VIEW: Record<StorageOrder['status'], { label: string; cls: string }> = {
  pending: { label: '待支付', cls: 'bg-amber-500/15 text-amber-400' },
  paid: { label: '已开通', cls: 'bg-emerald-500/15 text-emerald-400' },
  rejected: { label: '已拒绝', cls: 'bg-red-500/15 text-red-400' },
  cancelled: { label: '已取消', cls: 'bg-surface-hover text-text-secondary/50' },
};

const SERVER_URL_KEY = 'siku.sync.serverUrl';
const LEGACY_HOST_KEY = 'siku.sync.serverHost';
const LEGACY_PORT_KEY = 'siku.sync.serverPort';

/** 读取服务器地址：优先新 key，其次迁移旧的 host+port 组合。 */
function loadServerUrl(): string {
  const saved = localStorage.getItem(SERVER_URL_KEY);
  if (saved) return saved;
  const host = localStorage.getItem(LEGACY_HOST_KEY);
  const port = localStorage.getItem(LEGACY_PORT_KEY);
  if (host) return `http://${host}${port ? `:${port}` : ''}`;
  return 'https://relay.seekpath.com.cn';
}

interface Props {
  onLoggedIn: (info: AuthInfo) => void;
}

export function AccountSettings({ onLoggedIn }: Props) {
  // 服务器地址为完整 URL（支持 https://、wss://、ws://、http://），
  // 由后端 normalize_http_base / normalize_ws_url 统一归一化：
  //   wss://relay.example.com        → https://relay.example.com/api/login
  //                                 → wss://relay.example.com/v1/signaling
  //   https://relay.example.com/x    → 自动剥路径、补 /v1/signaling
  const [serverUrl, setServerUrl] = useState(() => loadServerUrl());
  const [auth, setAuth] = useState<AuthInfo | null>(null);
  const [email, setEmail] = useState('');
  const [suggestedName, setSuggestedName] = useState('');
  const [busy, setBusy] = useState(false);
  const [loggingOut, setLoggingOut] = useState(false);
  /** Login / registration / verification-code failures (shown in the form). */
  const [authError, setAuthError] = useState('');
  /** Failures of user actions in the logged-in view (rename, remove, order). */
  const [actionError, setActionError] = useState<{ title: string; info: ApiErrorInfo } | null>(null);
  // 邮箱验证码（passwordless 唯一凭证）；发送后 60s 倒计时防重发
  const [code, setCode] = useState('');
  const [codeSending, setCodeSending] = useState(false);
  const [codeCountdown, setCodeCountdown] = useState(0);
  // 无 SMTP 的自建 relay：发码返回 503 时回退到密码登录（旧路径）
  const [passwordMode, setPasswordMode] = useState(false);
  const [password, setPassword] = useState('');
  // 设备归属冲突：relay 返回 409 + 脱敏归属邮箱，用户确认后才转移
  const [deviceConflict, setDeviceConflict] = useState('');
  const [devices, setDevices] = useState<AccountDeviceRow[]>([]);
  const [loadingDevices, setLoadingDevices] = useState(false);
  /** Section-scoped load failures: never overwrite each other, and success
   *  clears them (a transient 5s-poll failure must not stay red forever). */
  const [devicesError, setDevicesError] = useState<ApiErrorInfo | null>(null);
  const [storageError, setStorageError] = useState<ApiErrorInfo | null>(null);
  const [section, setSection] = useState<'account' | 'e2ee' | 'storage'>('account');

  // 云端存储（配额 / 套餐 / 扩容订单）
  const [storage, setStorage] = useState<StorageStatus | null>(null);
  const [storageOrders, setStorageOrders] = useState<StorageOrder[]>([]);
  const [loadingStorage, setLoadingStorage] = useState(false);
  const [planModalOpen, setPlanModalOpen] = useState(false);
  const [plans, setPlans] = useState<StoragePlan[]>([]);
  const [loadingPlans, setLoadingPlans] = useState(false);
  const [selectedPlanId, setSelectedPlanId] = useState('');
  const [orderPeriod, setOrderPeriod] = useState<'month' | 'year'>('year');
  const [ordering, setOrdering] = useState(false);
  const [orderResult, setOrderResult] = useState<StorageOrderCreateResult | null>(null);
  // 待支付订单的付款方式弹窗 / 历史订单折叠
  const [paymentOrder, setPaymentOrder] = useState<StorageOrder | null>(null);
  const [historyOpen, setHistoryOpen] = useState(false);
  // 在线支付：已跳浏览器等待回调 / 轮询超时提示 / 成功提示
  const [payWaiting, setPayWaiting] = useState(false);
  const [payTimedOut, setPayTimedOut] = useState(false);
  const [notice, setNotice] = useState('');

  const httpBase = serverUrl.trim();

  const { prompt } = useDialog();

  const devicesInFlight = useRef(false);
  const storageInFlight = useRef(false);

  const isAuthError = (e: unknown) => parseApiError(e).kind === 'auth';

  // Persist server config.
  useEffect(() => {
    localStorage.setItem(SERVER_URL_KEY, serverUrl);
  }, [serverUrl]);

  useEffect(() => {
    if (!auth) {
      setSection('account');
    } else if (auth.e2ee_state !== 'active') {
      // New or incomplete E2EE setup is the blocking task; show it first.
      setSection('e2ee');
    }
  }, [auth]);

  useEffect(() => {
    authStatus()
      .then((info) => {
        if (info.access_token && info.user_id) {
          setAuth(info);
          setEmail(info.email);
          onLoggedIn(info);
        }
      })
      .catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Default device name: hostname + first 4 chars of the device id, so two
  // machines never both show up as "我的设备".
  useEffect(() => {
    suggestDeviceName()
      .then(setSuggestedName)
      .catch(() => {});
  }, []);

  const refreshDevices = useCallback(
    async (showLoading = true): Promise<boolean | null> => {
      if (!auth?.access_token || devicesInFlight.current) return null;
      devicesInFlight.current = true;
      if (showLoading) setLoadingDevices(true);
      try {
        setDevices(await deviceList(httpBase));
        setDevicesError(null);
        return true;
      } catch (e) {
        if (isAuthError(e)) {
          await authLogout().catch(() => {});
          setAuth(null);
          setDevices([]);
          setDevicesError(null);
          setAuthError('登录已过期，请重新登录');
        } else {
          // Keep the last successful list: stale is better than empty, and the
          // error banner explains that it may be outdated.
          setDevicesError(parseApiError(e));
        }
        return false;
      } finally {
        devicesInFlight.current = false;
        if (showLoading) setLoadingDevices(false);
      }
    },
    [auth, httpBase]
  );

  // 设备列表自动刷新：在线状态与设备名称会变化。失败后退避（5s→60s），
  // 网络恢复 / 页面重新可见时立即重试；隐藏窗口时不做无谓请求。
  useEffect(() => {
    if (!auth?.access_token) return;
    let cancelled = false;
    let timer: number | undefined;
    let delay = 5000;
    let first = true;
    const schedule = (ms: number) => {
      if (cancelled) return;
      timer = window.setTimeout(() => void tick(), ms);
    };
    const tick = async () => {
      if (cancelled) return;
      if (document.hidden) {
        schedule(5000);
        return;
      }
      // The first load shows the spinner; background polls stay silent.
      const showLoading = first;
      first = false;
      const ok = await refreshDevices(showLoading);
      if (cancelled) return;
      if (ok !== null) delay = ok ? 5000 : Math.min(delay * 2, 60000);
      schedule(delay);
    };
    const retryNow = () => {
      if (cancelled) return;
      if (timer) window.clearTimeout(timer);
      delay = 5000;
      void tick();
    };
    void tick();
    window.addEventListener('online', retryNow);
    document.addEventListener('visibilitychange', retryNow);
    return () => {
      cancelled = true;
      if (timer) window.clearTimeout(timer);
      window.removeEventListener('online', retryNow);
      document.removeEventListener('visibilitychange', retryNow);
    };
  }, [auth, refreshDevices]);

  const refreshStorage = useCallback(
    async (showLoading = true): Promise<boolean | null> => {
      if (!auth?.access_token || storageInFlight.current) return null;
      storageInFlight.current = true;
      if (showLoading) setLoadingStorage(true);
      try {
        const [status, orders] = await Promise.all([
          storageStatus(httpBase),
          storageOrderList(httpBase),
        ]);
        setStorage(status);
        setStorageOrders(orders);
        setStorageError(null);
        return true;
      } catch (e) {
        if (isAuthError(e)) {
          await authLogout().catch(() => {});
          setAuth(null);
          setDevices([]);
          setStorageError(null);
          setAuthError('登录已过期，请重新登录');
        } else {
          // Keep the last known usage card; it is only marked as stale.
          setStorageError(parseApiError(e));
        }
        return false;
      } finally {
        storageInFlight.current = false;
        if (showLoading) setLoadingStorage(false);
      }
    },
    [auth, httpBase]
  );

  // 进入设置页 / 登录状态变化时加载云端存储用量与订单；退出登录后清空
  useEffect(() => {
    if (!auth?.access_token) {
      setStorage(null);
      setStorageOrders([]);
      setPlanModalOpen(false);
      setOrderResult(null);
      setPaymentOrder(null);
      setPayWaiting(false);
      setPayTimedOut(false);
      setNotice('');
      setDevicesError(null);
      setStorageError(null);
      setActionError(null);
      return;
    }
    refreshStorage();
  }, [auth, refreshStorage]);

  // 网络恢复后自动重试一次失败的存储信息（设备列表由上面的轮询负责）。
  useEffect(() => {
    if (!auth?.access_token || !storageError) return;
    const retry = () => void refreshStorage(false);
    window.addEventListener('online', retry);
    return () => window.removeEventListener('online', retry);
  }, [auth, storageError, refreshStorage]);

  // 成功提示短暂展示后自动消失
  useEffect(() => {
    if (!notice) return;
    const id = window.setTimeout(() => setNotice(''), 6000);
    return () => window.clearTimeout(id);
  }, [notice]);

  // 在线支付等待中：每 3s 轮询订单状态，paid 即关闭弹窗并刷新；
  // 90s 仍无结果则提示稍后在历史订单查看。
  useEffect(() => {
    if (!payWaiting || !orderResult?.pay_url) return;
    const orderId = orderResult.order_id;
    const startedAt = Date.now();
    const id = window.setInterval(async () => {
      try {
        const o = await storageOrderStatus(httpBase, orderId);
        if (o.status === 'paid') {
          window.clearInterval(id);
          setPayWaiting(false);
          setPlanModalOpen(false);
          setOrderResult(null);
          setNotice('扩容已生效');
          refreshStorage(false);
        } else if (Date.now() - startedAt > 90_000) {
          window.clearInterval(id);
          setPayWaiting(false);
          setPayTimedOut(true);
        }
      } catch {
        // 网络抖动时继续轮询，到点由超时分支收尾
      }
    }, 3000);
    return () => window.clearInterval(id);
  }, [payWaiting, orderResult, httpBase, refreshStorage]);

  const openPlanModal = async () => {
    setPlanModalOpen(true);
    setOrderResult(null);
    setSelectedPlanId('');
    setPayWaiting(false);
    setPayTimedOut(false);
    setActionError(null);
    setLoadingPlans(true);
    try {
      const list = await storagePlans(httpBase);
      // 只展示付费套餐（free 免费档不参与扩容选择）
      setPlans(list.filter((p) => p.id !== 'free'));
    } catch (e) {
      setActionError({ title: '加载套餐失败', info: parseApiError(e) });
      setPlanModalOpen(false);
    } finally {
      setLoadingPlans(false);
    }
  };

  const handleCreateOrder = async () => {
    if (!selectedPlanId) return;
    setOrdering(true);
    setActionError(null);
    try {
      // 优先走支付宝在线支付；relay 未配置时响应无 pay_url，自动回退线下转账
      const result = await storageOrderCreate(httpBase, selectedPlanId, orderPeriod, 'alipay');
      setOrderResult(result);
      if (result.pay_url) {
        openInBrowser(result.pay_url);
        setPayWaiting(true);
        setPayTimedOut(false);
      }
      await refreshStorage(false);
    } catch (e) {
      setActionError({ title: '提交扩容申请失败', info: parseApiError(e) });
    } finally {
      setOrdering(false);
    }
  };

  const handleSendCode = async () => {
    setCodeSending(true);
    setAuthError('');
    try {
      await authSendCode(httpBase, email.trim());
      setCodeCountdown(60);
      const timer = window.setInterval(() => {
        setCodeCountdown((c) => {
          if (c <= 1) window.clearInterval(timer);
          return c - 1;
        });
      }, 1000);
    } catch (e) {
      const msg = String(e);
      if (msg.includes('503') || msg.includes('邮件服务未配置') || msg.includes('404')) {
        // 自建 relay 未配置 SMTP（503），或旧版 relay 没有验证码端点（404）：
        // 验证码不可用，回退密码登录
        setPasswordMode(true);
        setAuthError('该服务器不支持邮箱验证码，请使用密码登录');
      } else {
        setAuthError(msg);
      }
    } finally {
      setCodeSending(false);
    }
  };

  const doLogin = async (transferDevice: boolean) => {
    setBusy(true);
    setAuthError('');
    setDeviceConflict('');
    try {
      // 设备名自动为主机名 + id 前缀，不再让用户填写
      const name = suggestedName || '我的设备';
      let info: AuthInfo;
      if (passwordMode) {
        try {
          info = await authLogin(httpBase, email.trim(), { password, deviceName: name, transferDevice });
        } catch (e) {
          // 旧路径下的"账号不存在"：密码注册后立刻登录
          if (String(e).includes('404') || String(e).includes('账号不存在')) {
            await authRegister(httpBase, email.trim(), password);
            info = await authLogin(httpBase, email.trim(), { password, deviceName: name, transferDevice });
          } else {
            throw e;
          }
        }
      } else {
        info = await authLogin(httpBase, email.trim(), { code: code.trim(), deviceName: name, transferDevice });
      }
      setAuth(info);
      onLoggedIn(info);
      refreshDevices();
    } catch (e) {
      const msg = String(e);
      const conflict = msg.match(/device_conflict:(\S+)/);
      if (conflict) {
        setDeviceConflict(conflict[1]);
      } else {
        setAuthError(msg);
      }
    } finally {
      setBusy(false);
    }
  };

  const handleRename = async (deviceId: string, currentName: string) => {
    const next = await prompt('输入新的设备名称：', {
      title: '重命名设备',
      defaultValue: currentName || '我的设备',
      placeholder: '设备名称',
    });
    if (!next || next.trim() === currentName) return;
    setBusy(true);
    setActionError(null);
    try {
      await deviceRename(httpBase, deviceId, next.trim());
      await refreshDevices();
    } catch (e) {
      if (isAuthError(e)) {
        await authLogout().catch(() => {});
        setAuth(null);
        setDevices([]);
        setAuthError('登录已过期，请重新登录');
      } else {
        setActionError({ title: '重命名设备失败', info: parseApiError(e) });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleLogout = async () => {
    if (loggingOut) return;
    setLoggingOut(true);
    try {
      // Backend bounds the best-effort relay unregister to 2s, so this
      // cannot hang for the full HTTP timeout.
      await authLogout().catch(() => {});
    } finally {
      setAuth(null);
      setDevices([]);
      setAuthError('');
      setDevicesError(null);
      setStorageError(null);
      setActionError(null);
      setLoggingOut(false);
    }
  };

  const handleRemove = async (deviceId: string) => {
    if (!auth) return;
    setBusy(true);
    setActionError(null);
    try {
      await deviceRemove(httpBase, deviceId);
      await refreshDevices();
    } catch (e) {
      if (isAuthError(e)) {
        await authLogout().catch(() => {});
        setAuth(null);
        setDevices([]);
        setAuthError('登录已过期，请重新登录');
      } else {
        setActionError({ title: '移除设备失败', info: parseApiError(e) });
      }
    } finally {
      setBusy(false);
    }
  };

  // 套餐显示名：优先用已加载的套餐表，未加载时回退到 plan_id
  const planNameOf = (planId: string | null | undefined) => {
    if (!planId || planId === 'free') return '免费版';
    return plans.find((p) => p.id === planId)?.name ?? planId;
  };

  const storagePct =
    storage && storage.quota_bytes > 0
      ? Math.min(100, Math.round((storage.used_bytes / storage.quota_bytes) * 100))
      : 0;
  // 使用率 >90% 黄色预警，已满红色
  const storageBarCls = storagePct >= 100 ? 'bg-red-500' : storagePct > 90 ? 'bg-amber-400' : 'bg-primary';
  const storagePctCls =
    storagePct >= 100 ? 'text-red-400' : storagePct > 90 ? 'text-amber-400' : 'text-text-secondary';

  // 待支付订单单独置顶展示；已完结的订单折叠进「历史订单」。
  const pendingOrders = storageOrders
    .filter((o) => o.status === 'pending')
    .sort((a, b) => b.created_at.localeCompare(a.created_at));
  const historyOrders = storageOrders
    .filter((o) => o.status !== 'pending')
    .sort((a, b) => b.created_at.localeCompare(a.created_at));

  const selectedPlan = plans.find((p) => p.id === selectedPlanId) ?? null;
  // Trust the per-device E2EE wrap flag when present, even if the login-time
  // auth snapshot predates activation in this window.
  const showE2eeBadges =
    auth?.e2ee_state === 'active' || devices.some((device) => device.e2ee_has_wrap === true);

  const serverConfig = (
    <>
      <div className="text-sm font-medium text-text-primary">服务器</div>
      <div className="space-y-2">
        <input
          type="text"
          value={serverUrl}
          onChange={(e) => setServerUrl(e.target.value)}
          placeholder="服务器地址，如 wss://relay.example.com"
          className="w-full px-3 py-2 bg-surface border border-surface-hover rounded-lg text-sm text-text-primary outline-none focus:border-focus"
        />
        <div className="text-[11px] text-text-secondary/60 space-y-1">
          <div>
            示例：
            <code className="text-text-secondary">wss://relay.seekpath.com.cn</code>（官方）、
            <code className="text-text-secondary">https://relay.seekpath.com.cn</code>（官方）
          </div>
        </div>
      </div>
    </>
  );

  const tabs = [
    { key: 'account' as const, label: '账号与登录', icon: <User size={12} /> },
    { key: 'e2ee' as const, label: '端到端加密', icon: <ShieldCheck size={12} /> },
    { key: 'storage' as const, label: '存储与套餐', icon: <Cloud size={12} /> },
  ];

  return (
    <div className="space-y-3">
      {!auth ? (
        <>
          {serverConfig}
          <div className="space-y-3">
            <div className="text-sm font-medium text-text-primary pt-1">账号登录</div>
            <input
              type="email"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              placeholder="邮箱"
              className="w-full px-3 py-2 bg-surface border border-surface-hover rounded-lg text-sm text-text-primary outline-none focus:border-focus"
            />
            {passwordMode ? (
              <input
                type="password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="密码"
                className="w-full px-3 py-2 bg-surface border border-surface-hover rounded-lg text-sm text-text-primary outline-none focus:border-focus"
              />
            ) : (
              <div className="flex gap-2">
                <input
                  type="text"
                  value={code}
                  onChange={(e) => setCode(e.target.value)}
                  placeholder="邮箱验证码"
                  maxLength={8}
                  className="flex-1 min-w-0 px-3 py-2 bg-surface border border-surface-hover rounded-lg text-sm text-text-primary outline-none focus:border-focus"
                />
                <button
                  onClick={handleSendCode}
                  disabled={codeSending || codeCountdown > 0 || !email.trim() || !serverUrl.trim()}
                  className="shrink-0 px-3 py-2 bg-surface border border-surface-hover text-text-primary text-sm rounded-lg hover:bg-surface-hover disabled:opacity-50 transition-colors"
                >
                  {codeSending ? '发送中…' : codeCountdown > 0 ? `${codeCountdown}s 后重发` : '发送验证码'}
                </button>
              </div>
            )}
            <button
              onClick={() => doLogin(false)}
              disabled={busy || !email.trim() || !serverUrl.trim() || (passwordMode ? !password : !code.trim())}
              className="flex items-center gap-2 px-4 py-2 bg-primary text-primary-foreground text-sm rounded-lg hover:bg-primary-hover disabled:opacity-50 transition-opacity"
            >
              {busy ? <Loader2 size={14} className="animate-spin" /> : <User size={14} />}
              登录 / 注册
            </button>
            <div className="text-[11px] text-text-secondary/60">
              {passwordMode
                ? '该服务器未启用邮箱验证码；未注册的邮箱将自动创建账号'
                : '未注册的邮箱验证后将自动创建账号；验证码 10 分钟内有效'}
            </div>
            {deviceConflict && (
              <div className="px-3 py-2 bg-amber-500/10 border border-amber-500/30 rounded-lg space-y-2">
                <div className="text-xs text-amber-300">
                  本机当前绑定在 {deviceConflict} 名下，转移后将从该账号的设备列表移除。是否转移到当前账号？
                </div>
                <div className="flex gap-2">
                  <button
                    onClick={() => doLogin(true)}
                    disabled={busy}
                    className="px-3 py-1.5 bg-amber-500/80 text-white text-xs rounded-lg hover:bg-amber-500 disabled:opacity-50 transition-colors"
                  >
                    {busy ? '转移中…' : '转移并登录'}
                  </button>
                  <button
                    onClick={() => setDeviceConflict('')}
                    disabled={busy}
                    className="px-3 py-1.5 bg-surface border border-surface-hover text-text-secondary text-xs rounded-lg hover:bg-surface-hover disabled:opacity-50 transition-colors"
                  >
                    取消
                  </button>
                </div>
              </div>
            )}
            {authError && <div className="text-xs text-red-400">{authError}</div>}
          </div>
        </>
      ) : (
        <>
          <div className="flex gap-1 p-1 bg-surface border border-surface-hover rounded-xl">
            {tabs.map((tab) => (
              <button
                key={tab.key}
                onClick={() => setSection(tab.key)}
                className={`flex-1 flex items-center justify-center gap-1.5 py-1.5 text-xs rounded-lg transition-colors ${
                  section === tab.key
                    ? 'bg-primary/15 text-primary font-medium'
                    : 'text-text-secondary hover:bg-surface-hover'
                }`}
              >
                {tab.icon}
                {tab.label}
              </button>
            ))}
          </div>

          {actionError && (
            <ErrorNotice
              error={actionError.info}
              title={actionError.title}
              onDismiss={() => setActionError(null)}
            />
          )}

          {section === 'account' && (
            <div className="space-y-3">
              {serverConfig}
              <div className="flex items-center justify-between">
                <div className="text-sm font-medium text-text-primary">账号</div>
                <button
                  onClick={handleLogout}
                  disabled={loggingOut}
                  className="flex items-center gap-1 text-xs text-text-secondary hover:text-red-400 transition-colors disabled:opacity-50"
                >
                  {loggingOut ? (
                    <Loader2 size={12} className="animate-spin" />
                  ) : (
                    <LogOut size={12} />
                  )}
                  {loggingOut ? '正在退出…' : '退出登录'}
                </button>
              </div>
              <div className="px-3 py-2 bg-surface border border-surface-hover rounded-lg text-xs text-text-secondary">
                <div className="flex items-center gap-2">
                  <User size={12} className="text-primary" />
                  <span className="text-text-primary">{auth.email}</span>
                </div>
                <div className="flex items-center gap-2 mt-1">
                  <Smartphone size={12} className="text-primary" />
                  <span className="font-mono break-all">{auth.device_id}</span>
                </div>
              </div>
            </div>
          )}

          {section === 'e2ee' && (
            <div className="space-y-3">
              <E2eeSettings auth={auth} />

              <div className="flex items-center justify-between pt-1">
                <div className="text-xs font-medium text-text-secondary">授权设备</div>
                <button
                  onClick={() => void refreshDevices()}
                  disabled={loadingDevices}
                  title="刷新设备列表"
                  className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-primary disabled:opacity-30 transition-colors"
                >
                  {loadingDevices ? (
                    <Loader2 size={11} className="animate-spin" />
                  ) : (
                    <RefreshCw size={11} />
                  )}
                  刷新
                </button>
              </div>
              <div className="text-[11px] leading-relaxed text-text-secondary/60">
                E2EE 已授权的设备可以解密云端加密数据；仅账号登录的设备不能解密。
              </div>
              {devicesError && (
                <ErrorNotice
                  error={devicesError}
                  title="无法获取设备列表"
                  hint={devices.length > 0 ? '下面显示的是上次成功获取的列表' : undefined}
                  onRetry={() => void refreshDevices()}
                />
              )}
              <div className="space-y-2">
                {devices.map((d) => {
                  const isSelf = d.device_id === auth.device_id;
                  const e2eeBadge =
                    showE2eeBadges && typeof d.e2ee_has_wrap === 'boolean'
                      ? d.e2ee_revoked
                        ? { label: 'E2EE 已撤销', cls: 'bg-red-500/10 text-red-400' }
                        : d.e2ee_has_wrap
                          ? { label: 'E2EE 已授权', cls: 'bg-primary/15 text-primary' }
                          : { label: '仅账号登录', cls: 'bg-surface-hover text-text-secondary/70' }
                      : null;
                  const lastSeen = !d.online ? formatLastSeen(d.last_seen_at) : '';
                  return (
                    <div
                      key={d.device_id}
                      className="flex items-center justify-between px-3 py-2 bg-surface border border-surface-hover rounded-lg"
                    >
                      <div className="min-w-0">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="text-sm text-text-primary truncate">{d.name || '未命名设备'}</span>
                          {isSelf && (
                            <span className="text-[10px] px-1.5 py-0.5 rounded bg-primary/20 text-primary shrink-0">本机</span>
                          )}
                          <span
                            className={`text-[10px] px-1.5 py-0.5 rounded shrink-0 ${
                              d.online
                                ? 'bg-emerald-500/15 text-emerald-400'
                                : 'bg-surface-hover text-text-secondary/50'
                            }`}
                          >
                            {d.online ? '在线' : '离线'}
                          </span>
                          {e2eeBadge && (
                            <span
                              className={`text-[10px] px-1.5 py-0.5 rounded shrink-0 ${e2eeBadge.cls}`}
                            >
                              {e2eeBadge.label}
                            </span>
                          )}
                        </div>
                        <div className="mt-0.5 flex items-center gap-1.5 text-[10px] text-text-secondary/60">
                          <span className="font-mono truncate">{d.device_id}</span>
                          {lastSeen && <span className="shrink-0">· 最近在线 {lastSeen}</span>}
                        </div>
                      </div>
                      <div className="flex items-center gap-2 shrink-0">
                        <button
                          onClick={() => handleRename(d.device_id, d.name)}
                          disabled={busy}
                          title="重命名设备"
                          className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-primary disabled:opacity-30 transition-colors"
                        >
                          <RefreshCw size={11} /> 改名
                        </button>
                        {!isSelf && (
                          <button
                            onClick={() => handleRemove(d.device_id)}
                            disabled={busy}
                            title="移除该设备，其登录立即失效"
                            className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-red-400 disabled:opacity-30 transition-colors"
                          >
                            <Trash2 size={11} /> 移除
                          </button>
                        )}
                      </div>
                    </div>
                  );
                })}
                {devices.length === 0 && !loadingDevices && !devicesError && (
                  <div className="text-xs text-text-secondary/60">暂无设备，登录后将自动注册</div>
                )}
                {loadingDevices && (
                  <div className="flex items-center gap-2 text-xs text-text-secondary/60">
                    <Loader2 size={12} className="animate-spin" /> 加载中…
                  </div>
                )}
              </div>
            </div>
          )}

          {section === 'storage' && (
            <div className="space-y-3">
              <div className="flex items-center justify-between pt-1">
                <div className="text-xs font-medium text-text-secondary">云端存储</div>
                <div className="flex items-center gap-2">
                  <button
                    onClick={() => refreshStorage()}
                    disabled={loadingStorage}
                    title="刷新用量与订单"
                    className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-primary disabled:opacity-30 transition-colors"
                  >
                    {loadingStorage ? <Loader2 size={11} className="animate-spin" /> : <RefreshCw size={11} />} 刷新
                  </button>
                  <button
                    onClick={openPlanModal}
                    className="flex items-center gap-1 text-[10px] text-text-secondary hover:text-primary transition-colors"
                  >
                    <Zap size={11} /> 扩容
                  </button>
                </div>
              </div>
              {storageError && (
                <ErrorNotice
                  error={storageError}
                  title="云端存储信息刷新失败"
                  hint={storage ? '下面的用量可能不是最新数据' : undefined}
                  onRetry={() => void refreshStorage()}
                />
              )}
              {storage ? (
                <div className="px-3 py-2 bg-surface border border-surface-hover rounded-lg space-y-1.5">
                  <div className="flex items-center justify-between text-xs">
                    <span className="flex items-center gap-1.5 text-text-primary">
                      <Cloud size={12} className="text-primary" />
                      已用 {formatBytes(storage.used_bytes)} / {formatBytes(storage.quota_bytes)}
                    </span>
                    <span className={storagePctCls}>{storagePct}%</span>
                  </div>
                  <div className="h-1.5 rounded-full bg-surface-hover overflow-hidden">
                    <div className={`h-full rounded-full ${storageBarCls}`} style={{ width: `${storagePct}%` }} />
                  </div>
                  <div className="text-[11px] text-text-secondary/60">
                    当前套餐：{planNameOf(storage.plan_id)}
                    {storage.expires_at
                      ? ` · ${formatDateTime(storage.expires_at)} 到期`
                      : storage.plan_id && storage.plan_id !== 'free'
                        ? ' · 永久'
                        : ''}
                  </div>
                </div>
              ) : (
                loadingStorage && (
                  <div className="flex items-center gap-2 text-xs text-text-secondary/60">
                    <Loader2 size={12} className="animate-spin" /> 加载中…
                  </div>
                )
              )}
              {pendingOrders.map((o) => (
                <div
                  key={o.id}
                  className="flex items-start justify-between gap-2 px-3 py-2 bg-amber-500/10 border border-amber-500/40 rounded-lg"
                >
                  <div className="min-w-0">
                    <div className="flex items-center gap-1.5">
                      <span className="text-xs text-text-primary font-medium">
                        {planNameOf(o.plan_id)} · ¥{o.amount_cny}
                      </span>
                      <span className="text-[10px] px-1.5 py-0.5 rounded bg-amber-500/20 text-amber-300">
                        待支付
                      </span>
                    </div>
                    <div className="text-[10px] text-text-secondary/60">
                      {formatDateTime(o.created_at)}
                    </div>
                  </div>
                  <button
                    onClick={() => setPaymentOrder(o)}
                    className="shrink-0 px-2.5 py-1 text-[11px] rounded-md bg-amber-500/20 text-amber-300 hover:bg-amber-500/30 transition-colors"
                  >
                    查看付款方式
                  </button>
                </div>
              ))}
              {historyOrders.length > 0 && (
                <div className="space-y-1.5">
                  <button
                    onClick={() => setHistoryOpen((v) => !v)}
                    className="flex items-center gap-1 text-[11px] text-text-secondary hover:text-text-primary transition-colors"
                  >
                    {historyOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                    历史订单（{historyOrders.length}）
                  </button>
                  {historyOpen &&
                    historyOrders.map((o) => {
                      const view = ORDER_STATUS_VIEW[o.status] ?? ORDER_STATUS_VIEW.cancelled;
                      return (
                        <div
                          key={o.id}
                          className="flex items-center justify-between px-3 py-1.5 bg-surface/60 border border-surface-hover rounded-lg"
                        >
                          <div className="min-w-0">
                            <div className="text-xs text-text-primary">
                              {planNameOf(o.plan_id)} · ¥{o.amount_cny}
                            </div>
                            <div className="text-[10px] text-text-secondary/60">
                              {formatDateTime(o.created_at)}
                            </div>
                          </div>
                          <span className={`text-[10px] px-1.5 py-0.5 rounded shrink-0 ${view.cls}`}>{view.label}</span>
                        </div>
                      );
                    })}
                </div>
              )}
              {notice && <div className="text-xs text-emerald-400">{notice}</div>}
            </div>
          )}
        </>
      )}

      {/* 扩容套餐选择弹窗 */}
      {planModalOpen && (
        <Modal
          onClose={() => { if (!ordering) setPlanModalOpen(false); }}
          backdropClassName="bg-black/60"
          className="w-full max-w-md max-h-[85vh] overflow-y-auto bg-surface border border-surface-hover rounded-xl p-4 space-y-3"
        >
            <div className="flex items-center justify-between">
              <div className="text-sm font-medium text-text-primary">扩容云端存储</div>
              <button
                onClick={() => setPlanModalOpen(false)}
                disabled={ordering}
                className="text-text-secondary hover:text-text-primary disabled:opacity-30 transition-colors"
              >
                <X size={14} />
              </button>
            </div>

            {actionError && (
              <ErrorNotice
                error={actionError.info}
                title={actionError.title}
                onDismiss={() => setActionError(null)}
              />
            )}

            {orderResult ? (
              orderResult.pay_url ? (
                /* 在线支付：已跳浏览器打开支付宝收银台，轮询等待回调 */
                <div className="space-y-3">
                  {payTimedOut ? (
                    <div className="flex items-center gap-2 text-sm text-amber-400">
                      <RefreshCw size={14} /> 仍未收到支付结果，可稍后在历史订单查看
                    </div>
                  ) : (
                    <div className="flex items-center gap-2 text-sm text-primary">
                      <Loader2 size={14} className="animate-spin" /> 等待支付…请在浏览器中完成支付宝付款
                    </div>
                  )}
                  <div className="px-3 py-2 border border-surface-hover rounded-lg space-y-1.5">
                    <div className="text-xs text-text-secondary">
                      订单号：<span className="font-mono text-text-primary break-all">{orderResult.order_id}</span>
                    </div>
                    <div className="text-xs text-text-secondary">
                      金额：<span className="text-text-primary">¥{orderResult.amount_cny}</span>
                    </div>
                  </div>
                  <div className="text-[11px] text-text-secondary/60">
                    支付成功后扩容自动生效；30 分钟内未支付订单将自动关闭。
                  </div>
                  <div className="flex gap-2">
                    <button
                      onClick={() => openInBrowser(orderResult.pay_url!)}
                      className="flex-1 px-4 py-2 bg-surface border border-surface-hover text-text-primary text-sm rounded-lg hover:bg-surface-hover transition-colors"
                    >
                      重新打开支付页
                    </button>
                    <button
                      onClick={() => setPlanModalOpen(false)}
                      className="flex-1 px-4 py-2 bg-primary text-primary-foreground text-sm rounded-lg hover:bg-primary-hover transition-opacity"
                    >
                      完成
                    </button>
                  </div>
                </div>
              ) : (
              <div className="space-y-3">
                <div className="flex items-center gap-2 text-sm text-emerald-400">
                  <CheckCircle2 size={14} /> 申请已提交，等待管理员确认收款
                </div>
                <div className="px-3 py-2 border border-surface-hover rounded-lg space-y-1.5">
                  <div className="text-xs text-text-secondary">
                    订单号：<span className="font-mono text-text-primary break-all">{orderResult.order_id}</span>
                  </div>
                  <div className="text-xs text-text-secondary">
                    金额：<span className="text-text-primary">¥{orderResult.amount_cny}</span>
                  </div>
                  <div className="text-xs text-text-primary whitespace-pre-wrap">{orderResult.payment_info}</div>
                </div>
                <div className="text-[11px] text-amber-400">
                  转账时请备注订单号，管理员确认收款后将自动开通对应套餐。
                </div>
                <button
                  onClick={() => setPlanModalOpen(false)}
                  className="w-full px-4 py-2 bg-primary text-primary-foreground text-sm rounded-lg hover:bg-primary-hover transition-opacity"
                >
                  完成
                </button>
              </div>
              )
            ) : (
              <>
                {loadingPlans ? (
                  <div className="flex items-center gap-2 text-xs text-text-secondary/60">
                    <Loader2 size={12} className="animate-spin" /> 加载套餐…
                  </div>
                ) : (
                  <div className="space-y-2">
                    {plans.map((p) => {
                      const selected = p.id === selectedPlanId;
                      return (
                        <button
                          key={p.id}
                          onClick={() => setSelectedPlanId(p.id)}
                          className={`w-full flex items-center justify-between px-3 py-2.5 border rounded-lg text-left transition-colors ${
                            selected
                              ? 'border-primary bg-primary/10'
                              : 'border-surface-hover hover:border-primary/50'
                          }`}
                        >
                          <div className="min-w-0">
                            <div className="text-sm text-text-primary font-medium">{p.name}</div>
                            <div className="text-[11px] text-text-secondary/60">{formatBytes(p.quota_bytes)}</div>
                          </div>
                          <div className="text-right shrink-0">
                            <div className="text-xs text-text-primary">¥{p.monthly_cny}/月</div>
                            <div className="text-[11px] text-text-secondary/60">¥{p.yearly_cny}/年</div>
                          </div>
                        </button>
                      );
                    })}
                    {plans.length === 0 && (
                      <div className="text-xs text-text-secondary/60">暂无可选套餐</div>
                    )}
                  </div>
                )}

                <div className="flex gap-1 p-1 border border-surface-hover rounded-lg">
                  {(['month', 'year'] as const).map((per) => (
                    <button
                      key={per}
                      onClick={() => setOrderPeriod(per)}
                      className={`flex-1 py-1.5 text-xs rounded-md transition-colors ${
                        orderPeriod === per
                          ? 'bg-primary/20 text-primary font-medium'
                          : 'text-text-secondary hover:bg-surface-hover'
                      }`}
                    >
                      {per === 'month' ? '月付' : '年付（约 8.3 折）'}
                    </button>
                  ))}
                </div>

                <button
                  onClick={handleCreateOrder}
                  disabled={!selectedPlan || ordering}
                  className="w-full flex items-center justify-center gap-2 px-4 py-2 bg-primary text-primary-foreground text-sm rounded-lg hover:bg-primary-hover disabled:opacity-50 transition-opacity"
                >
                  {ordering ? <Loader2 size={14} className="animate-spin" /> : <Zap size={14} />}
                  {selectedPlan
                    ? `提交申请（¥${orderPeriod === 'month' ? selectedPlan.monthly_cny : selectedPlan.yearly_cny}/${
                        orderPeriod === 'month' ? '月' : '年'
                      }）`
                    : '请选择套餐'}
                </button>
                <div className="text-[11px] text-text-secondary/60">
                  提交后将打开支付宝在线支付；服务器未开通在线支付时按展示的收款信息线下转账。
                </div>
              </>
            )}
        </Modal>
      )}

      {/* 待支付订单的付款方式弹窗 */}
      {paymentOrder && (
        <Modal
          onClose={() => setPaymentOrder(null)}
          backdropClassName="bg-black/60"
          className="w-full max-w-md bg-surface border border-surface-hover rounded-xl p-4 space-y-3"
        >
            <div className="flex items-center justify-between">
              <div className="text-sm font-medium text-text-primary">付款方式</div>
              <button
                onClick={() => setPaymentOrder(null)}
                className="text-text-secondary hover:text-text-primary transition-colors"
              >
                <X size={14} />
              </button>
            </div>
            <div className="px-3 py-2 border border-surface-hover rounded-lg space-y-1.5">
              <div className="text-xs text-text-secondary">
                订单号：<span className="font-mono text-text-primary break-all select-all">{paymentOrder.id}</span>
              </div>
              <div className="text-xs text-text-secondary">
                金额：<span className="text-text-primary">¥{paymentOrder.amount_cny}</span>
              </div>
              <div className="text-xs text-text-primary whitespace-pre-wrap">
                {paymentOrder.payment_info || '（收款信息未配置，请联系管理员）'}
              </div>
            </div>
            {paymentOrder.pay_url && (
              <button
                onClick={() => openInBrowser(paymentOrder.pay_url!)}
                className="w-full flex items-center justify-center gap-2 px-4 py-2 bg-primary text-primary-foreground text-sm rounded-lg hover:bg-primary-hover transition-opacity"
              >
                <Zap size={14} /> 在线支付（支付宝）
              </button>
            )}
            <div className="text-[11px] text-amber-400">
              {paymentOrder.pay_url
                ? '也可线下转账，备注订单号；支付成功后扩容自动生效。'
                : '转账时请备注订单号，管理员确认收款后将自动开通对应套餐。'}
            </div>
            <button
              onClick={() => setPaymentOrder(null)}
              className="w-full px-4 py-2 bg-primary text-primary-foreground text-sm rounded-lg hover:bg-primary-hover transition-opacity"
            >
              完成
            </button>
        </Modal>
      )}
    </div>
  );
}
