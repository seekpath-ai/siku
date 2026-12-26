import { useEffect } from 'react';
import { useNavigate } from '@tanstack/react-router';
import { CheckCircle2, Loader2, XCircle } from 'lucide-react';
import { ensureE2eeRestoreListeners, useE2eeRestoreStore } from '@/stores/e2eeRestoreStore';
import { useSettingsSectionStore } from '@/stores/settingsSectionStore';

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB'];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 100 || unit === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[unit]}`;
}

/** App-global indicator so a snapshot restore survives page navigation. */
export function GlobalE2eeRestoreTask() {
  const navigate = useNavigate();
  const progress = useE2eeRestoreStore((state) => state.progress);

  useEffect(() => {
    ensureE2eeRestoreListeners();
  }, []);

  if (!progress) return null;

  const total = Math.max(0, progress.objects_total);
  const done = Math.min(Math.max(0, progress.objects_done), total || progress.objects_done);
  const percent = total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 0;
  const detail =
    progress.phase === 'error'
      ? '云端数据下载失败；点击查看同步设置'
      : progress.phase === 'done'
        ? `云端数据下载完成：${done}/${total} 个加密块，已下载 ${formatBytes(progress.bytes_done)}`
        : `正在下载云端数据：${done}/${total} 个加密块，已下载 ${formatBytes(progress.bytes_done)}`;
  const label =
    progress.phase === 'preparing'
      ? '准备下载云端数据'
      : progress.phase === 'applying'
        ? '正在写入本地数据'
        : progress.phase === 'done'
          ? '云端数据下载完成'
          : progress.phase === 'error'
            ? '云端数据下载失败'
            : total > 0
              ? `云端数据 ${percent}%`
              : '正在下载云端数据';

  const openSyncSettings = () => {
    useSettingsSectionStore.getState().select('sync');
    void navigate({ to: '/settings' });
  };

  const tone =
    progress.phase === 'error'
      ? 'border-red-500/40 bg-red-500/10 text-red-400 hover:bg-red-500/20'
      : progress.phase === 'done'
        ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-400 hover:bg-emerald-500/20'
        : 'border-primary/40 bg-primary/10 text-primary hover:bg-primary/20';

  return (
    <button
      type="button"
      data-no-drag
      data-tauri-drag-region="false"
      data-testid="global-e2ee-restore-chip"
      onClick={openSyncSettings}
      title={`${detail}（点击查看同步设置）`}
      aria-label={detail}
      className={`flex items-center gap-1 px-2 h-[22px] shrink-0 rounded-full border text-[11px] whitespace-nowrap transition-colors ${tone}`}
    >
      {progress.phase === 'done' ? (
        <CheckCircle2 size={10} />
      ) : progress.phase === 'error' ? (
        <XCircle size={10} />
      ) : (
        <Loader2 size={10} className="animate-spin" />
      )}
      {label}
    </button>
  );
}
