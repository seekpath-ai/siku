import { useEffect } from 'react';
import { Check, Loader2 } from 'lucide-react';
import { useNavigate } from '@tanstack/react-router';
import { useAiTableStore } from '@/stores/aiTableStore';
import { useReviewStore } from '@/stores/reviewStore';
import { useAiClassifyStore } from '@/stores/aiClassifyStore';
import { useTabStore } from '@/stores/tabStore';
import { ensureTaskCenterListeners, useLayoutOpenStore, useTaskCenterStore, type TaskKind } from '@/stores/taskCenterStore';

/** Global entry point for long-running AI tasks. */
export function GlobalAiTasks() {
  const items = useTaskCenterStore((s) => s.items);
  const navigate = useNavigate();

  const reviewOpen = useReviewStore((s) => s.open);
  const tableOpen = useAiTableStore((s) => s.open);
  const classifyOpen = useAiClassifyStore((s) => s.open);

  useEffect(() => {
    ensureTaskCenterListeners();
  }, []);

  const openLayout = (paperId: string) => {
    const tabId = `reader-${paperId}`;
    const tabs = useTabStore.getState();
    if (tabs.findById(tabId)) tabs.activate(tabId);
    else tabs.open({ id: tabId, title: '文献', route: '/reader/$paperId', params: { paperId } });
    useLayoutOpenStore.getState().request(paperId, useTaskCenterStore.getState().items[`layout:${paperId}`]?.status === 'running');
    navigate({ to: '/reader/$paperId', params: { paperId } });
  };

  const openTask = (id: string, kind: TaskKind) => {
    const item = useTaskCenterStore.getState().items[id];
    if (item && item.status !== 'running') useTaskCenterStore.getState().dismiss(id);
    if (kind === 'review') useReviewStore.getState().reopen();
    else if (kind === 'table') useAiTableStore.getState().reopen();
    else if (kind === 'classify') useAiClassifyStore.setState({ open: true });
    else if (kind === 'translation' && item?.paperId) {
      const tabId = `reader-${item.paperId}`;
      const tabs = useTabStore.getState();
      if (tabs.findById(tabId)) tabs.activate(tabId);
      else tabs.open({ id: tabId, title: '文献', route: '/reader/$paperId', params: { paperId: item.paperId } });
      navigate({ to: '/reader/$paperId', params: { paperId: item.paperId } });
    }
    else if (item?.paperId) openLayout(item.paperId);
  };

  const dialogOpen: Record<TaskKind, boolean> = {
    review: reviewOpen,
    table: tableOpen,
    classify: classifyOpen,
    layout: false,
    translation: false,
  };

  const chips = Object.values(items).filter((item) => item != null && !dialogOpen[item.kind]);
  if (chips.length === 0) return null;

  return (
    <div
      data-no-drag
      data-tauri-drag-region="false"
      className="flex items-center gap-1 px-1 shrink-0"
      aria-label="AI 任务"
    >
      {chips.map((item) => (
        <button
          key={item.id}
          data-testid={`ai-task-chip-${item.kind}`}
          onClick={() => openTask(item.id, item.kind)}
          title="点击打开对应任务窗口"
          className={`flex items-center gap-1 px-2 h-[22px] rounded-full border text-[11px] whitespace-nowrap transition-colors ${
            item.status === 'running'
              ? 'border-primary/40 bg-primary/10 text-primary hover:bg-primary/20'
              : 'border-emerald-500/40 bg-emerald-500/10 text-emerald-400 hover:bg-emerald-500/20'
          }`}
        >
          {item.status === 'running' ? <Loader2 size={10} /> : <Check size={10} />}
          {item.label}
        </button>
      ))}
    </div>
  );
}
