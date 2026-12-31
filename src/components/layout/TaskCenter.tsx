import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { CheckCircle2, ListChecks, Loader2, MinusCircle, XCircle, Square } from 'lucide-react';
import { useNavigate } from '@tanstack/react-router';
import {
  ensureTaskCenterListeners,
  useTaskCenterStore,
  type TaskStatus,
} from '@/stores/taskCenterStore';
import { useBatchImportStore } from '@/stores/batchImportStore';
import { useAiTableStore } from '@/stores/aiTableStore';
import { useReviewStore } from '@/stores/reviewStore';
import { useAiClassifyStore } from '@/stores/aiClassifyStore';
import { useTabStore } from '@/stores/tabStore';
import { useLayoutOpenStore, useTranslationResumeStore } from '@/stores/taskCenterStore';
import { paperLayoutCancel, translationCancelBatch } from '@/lib/tauri';

type PanelKind = 'review' | 'table' | 'classify' | 'layout' | 'translation' | 'batchImport';

interface PanelEntry {
  id: string;
  kind: PanelKind;
  title: string;
  label: string;
  status: TaskStatus;
  updatedAt: number;
  disabled?: boolean;
  paperId?: string;
  translationKind?: 'text' | 'layout';
}

function StatusIcon({ status }: { status: TaskStatus }) {
  if (status === 'running') return <Loader2 size={14} className="animate-spin text-primary shrink-0" />;
  if (status === 'done' || status === 'partial') return <CheckCircle2 size={14} className="text-emerald-400 shrink-0" />;
  if (status === 'cancelled') return <MinusCircle size={14} className="text-text-secondary shrink-0" />;
  return <XCircle size={14} className="text-red-400 shrink-0" />;
}

/** 侧栏底部的任务中心入口 + 面板。面板列出本次会话的长时间任务
 *  （AI 任务来自 taskCenterStore，批量导入直接订阅其 store 合并进来），
 *  点击条目恢复对应窗口；已结束的记录保留至手动清除。 */
export function TaskCenterButton() {
  const [open, setOpen] = useState(false);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);

  const items = useTaskCenterStore((s) => s.items);
  const navigate = useNavigate();
  const bi = useBatchImportStore();
  const tableRestorable = useAiTableStore((s) => s.paperIds.length > 0);

  useEffect(() => {
    ensureTaskCenterListeners();
  }, []);

  useEffect(() => {
    if (!open) return;
    const onClick = (e: MouseEvent) => {
      const t = e.target as Node;
      if (panelRef.current?.contains(t) || buttonRef.current?.contains(t)) return;
      setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false);
    };
    document.addEventListener('click', onClick, true);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('click', onClick, true);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [open]);

  const entries: PanelEntry[] = (
    Object.values(items).filter((it): it is NonNullable<typeof it> => it != null) as PanelEntry[]
  )
    .map((it) => (it.kind === 'table' && !tableRestorable ? { ...it, disabled: true } : it))
    .concat(
      bi.total > 0 || bi.running
        ? [
            {
              id: 'batchImport',
              kind: 'batchImport' as const,
              title: bi.label,
              label: bi.running
                ? `导入 ${bi.current}/${bi.total}`
                : bi.cancelled
                  ? '已取消'
                  : bi.failed > 0
                    ? `已完成 · ${bi.failed} 失败`
                    : '已完成',
              status: bi.running ? ('running' as const) : bi.cancelled ? ('cancelled' as const) : ('done' as const),
              updatedAt: bi.updatedAt,
            },
          ]
        : []
    )
    .sort((a, b) => b.updatedAt - a.updatedAt);

  const runningCount =
    Object.values(items).filter((it) => it?.status === 'running').length + (bi.running ? 1 : 0);
  const hasFinished = entries.some((e) => e.status !== 'running');

  const restore = (entry: PanelEntry) => {
    if (entry.disabled) return;
    setOpen(false);
    if (entry.kind === 'batchImport') {
      useBatchImportStore.getState().reopen();
      return;
    }
    if (entry.status !== 'running') useTaskCenterStore.getState().dismiss(entry.id);
    if (entry.kind === 'review') useReviewStore.getState().reopen();
    else if (entry.kind === 'table') useAiTableStore.getState().reopen();
    else if (entry.kind === 'classify') useAiClassifyStore.setState({ open: true });
    else if (entry.kind === 'translation' && entry.paperId) {
      const tabId = `reader-${entry.paperId}`;
      const tabs = useTabStore.getState();
      if (tabs.findById(tabId)) tabs.activate(tabId);
      else tabs.open({ id: tabId, title: '文献', route: '/reader/$paperId', params: { paperId: entry.paperId } });
      navigate({ to: '/reader/$paperId', params: { paperId: entry.paperId } });
    }
    else if (entry.kind === 'layout' && entry.paperId) {
      const tabId = `reader-${entry.paperId}`;
      const tabs = useTabStore.getState();
      if (tabs.findById(tabId)) tabs.activate(tabId);
      else tabs.open({ id: tabId, title: '文献', route: '/reader/$paperId', params: { paperId: entry.paperId } });
      useLayoutOpenStore.getState().request(entry.paperId, entry.status === 'running');
      navigate({ to: '/reader/$paperId', params: { paperId: entry.paperId } });
    }
  };

  const resumeTranslation = (entry: PanelEntry) => {
    if (!entry.paperId) return;
    setOpen(false);
    useTaskCenterStore.getState().dismiss(entry.id);
    useTranslationResumeStore.getState().request(entry.paperId, entry.translationKind ?? 'text');
    const tabId = `reader-${entry.paperId}`;
    const tabs = useTabStore.getState();
    if (tabs.findById(tabId)) tabs.activate(tabId);
    else tabs.open({ id: tabId, title: '文献', route: '/reader/$paperId', params: { paperId: entry.paperId } });
    navigate({ to: '/reader/$paperId', params: { paperId: entry.paperId } });
  };

  const clearFinished = () => {
    useTaskCenterStore.getState().clearFinished();
    const s = useBatchImportStore.getState();
    if (!s.running && !s.open) s.reset();
  };

  return (
    <>
      <button
        ref={buttonRef}
        data-testid="task-center-button"
        onClick={() => setOpen((o) => !o)}
        title="任务中心"
        className={`relative w-[34px] h-[34px] rounded flex items-center justify-center transition-colors mb-0.5 ${
          open
            ? 'bg-surface-hover text-primary'
            : 'text-text-secondary hover:text-text-primary hover:bg-surface-hover/60'
        }`}
      >
        <ListChecks size={18} />
        {runningCount > 0 && (
          <span
            data-testid="task-center-badge"
            className="absolute -top-1 -right-1 min-w-[14px] h-[14px] px-0.5 rounded-full bg-primary text-primary-foreground text-[9px] leading-[14px] text-center"
          >
            {runningCount}
          </span>
        )}
      </button>
      {open &&
        createPortal(
          <div
            ref={panelRef}
            data-testid="task-center-panel"
            className="fixed z-[250] w-[300px] max-h-[60dvh] flex flex-col rounded-xl border border-surface-hover bg-surface shadow-2xl overflow-hidden"
            style={{ left: 52, bottom: 12 }}
          >
            <div className="flex items-center px-3 py-2.5 border-b border-surface-hover">
              <span className="text-xs font-medium text-text-primary">任务中心</span>
              {hasFinished && (
                <button
                  data-testid="task-center-clear"
                  onClick={clearFinished}
                  className="ml-auto text-[11px] text-text-secondary hover:text-text-primary transition-colors"
                >
                  清除已结束任务
                </button>
              )}
            </div>
            <div className="overflow-y-auto py-1">
              {entries.length === 0 ? (
                <div className="px-3 py-6 text-center text-xs text-text-secondary/60">
                  暂无任务
                </div>
              ) : (
                entries.map((entry) => (
                  <div key={entry.id} className="flex items-center gap-1 pr-2 hover:bg-surface-hover">
                    <button
                      data-testid={`task-center-item-${entry.kind}`}
                      disabled={entry.disabled}
                      onClick={() => restore(entry)}
                      title={entry.disabled ? '该任务无法恢复（文献集已清空）' : '点击打开对应任务窗口'}
                      className="flex min-w-0 flex-1 items-center gap-2.5 px-3 py-2 text-left transition-colors disabled:opacity-40 disabled:cursor-not-allowed"
                    >
                      <StatusIcon status={entry.status} />
                      <span className="min-w-0 flex-1">
                        <span className="block text-xs text-text-primary truncate">{entry.title}</span>
                        <span className="block text-[11px] text-text-secondary truncate">{entry.label}</span>
                      </span>
                    </button>
                    {entry.kind === 'layout' && entry.status === 'running' && entry.paperId && (
                      <button
                        onClick={(e) => { e.stopPropagation(); void paperLayoutCancel(entry.paperId!); }}
                        className="p-1 text-text-secondary/50 hover:text-red-400"
                        title="停止任务"
                      >
                        <Square size={11} />
                      </button>
                    )}
                    {entry.kind === 'translation' && entry.status === 'running' && (
                      <button
                        onClick={(e) => { e.stopPropagation(); void translationCancelBatch(entry.id.replace(/^translation:/, '')); }}
                        className="p-1 text-text-secondary/50 hover:text-red-400"
                        title="停止翻译"
                      >
                        <Square size={11} />
                      </button>
                    )}
                    {entry.kind === 'translation' && entry.status === 'interrupted' && entry.paperId && (
                      <button
                        onClick={(e) => { e.stopPropagation(); resumeTranslation(entry); }}
                        className="rounded border border-surface-hover px-1.5 py-0.5 text-[10px] text-text-secondary hover:text-primary"
                        title="继续翻译"
                      >
                        继续翻译
                      </button>
                    )}
                  </div>
                ))
              )}
            </div>
          </div>,
          document.body
        )}
    </>
  );
}
