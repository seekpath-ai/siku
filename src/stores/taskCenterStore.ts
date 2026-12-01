import { create } from 'zustand';
import { listen } from '@/lib/events';
import {
  AI_CLASSIFY_PROGRESS_EVENT,
  type AiTableProgress,
  type ClassifyProgress,
  type ReviewProgress,
  type PaperLayoutStartEvent,
  type PaperLayoutPageEvent,
  type PaperLayoutEndEvent,
  type TranslationBatchEvent,
  translationJobsActive,
} from '@/lib/tauri';

/** 全局任务中心：汇总本次会话的长时间 AI 任务。 */

export type TaskKind = 'review' | 'table' | 'classify' | 'layout' | 'translation';
export type TaskStatus = 'running' | 'done' | 'partial' | 'cancelled' | 'error' | 'stopped' | 'interrupted';

export interface TaskCenterItem {
  /** 唯一任务 ID。layout 使用 layout:<paperId>，其它沿用 kind。 */
  id: string;
  kind: TaskKind;
  /** 任务名，如 "AI 综述"。 */
  title: string;
  /** 状态行，如 "综述 2/5" / "版式 3/20"。 */
  label: string;
  status: TaskStatus;
  startedAt: number;
  updatedAt: number;
  /** layout 任务用于恢复文献。 */
  paperId?: string;
  model?: string;
  done?: number;
  total?: number;
  translationKind?: 'text' | 'layout';
}

interface TaskCenterState {
  items: Record<string, TaskCenterItem>;
  dismiss: (id: string) => void;
  clearFinished: () => void;
}

export const useTaskCenterStore = create<TaskCenterState>((set) => ({
  items: {},
  dismiss: (id) =>
    set((s) => {
      const items = { ...s.items };
      delete items[id];
      return { items };
    }),
  clearFinished: () =>
    set((s) => {
      const items: Record<string, TaskCenterItem> = {};
      for (const [id, item] of Object.entries(s.items)) {
        if (item.status === 'running') items[id] = item;
      }
      return { items };
    }),
}));

/** 由任务中心点击 layout 条目时写入，Reader 挂载或收到后打开 Markdown 面板。 */
interface LayoutOpenState {
  paperId: string | null;
  running: boolean;
  request: (paperId: string, running?: boolean) => void;
  consume: (paperId: string) => void;
}

export const useLayoutOpenStore = create<LayoutOpenState>((set) => ({
  paperId: null,
  running: false,
  request: (paperId, running = false) => set({ paperId, running }),
  consume: (paperId) => set((s) => (s.paperId === paperId ? { paperId: null, running: false } : s)),
}));

interface TranslationResumeState {
  paperId: string | null;
  kind: 'text' | 'layout' | null;
  request: (paperId: string, kind: 'text' | 'layout') => void;
  consume: () => void;
}

/** Task-center "继续翻译": Reader consumes this after its data is ready. */
export const useTranslationResumeStore = create<TranslationResumeState>((set) => ({
  paperId: null,
  kind: null,
  request: (paperId, kind) => set({ paperId, kind }),
  consume: () => set({ paperId: null, kind: null }),
}));

function upsert(
  id: string,
  kind: TaskKind,
  title: string,
  label: string,
  status: TaskStatus,
  paperId?: string,
  meta?: { model?: string; done?: number; total?: number },
) {
  useTaskCenterStore.setState((s) => {
    const prev = s.items[id];
    const now = Date.now();
    const continuing = prev?.status === 'running' && status === 'running';
    return {
      items: {
        ...s.items,
        [id]: {
          id,
          kind,
          title,
          label,
          status,
          startedAt: continuing ? prev.startedAt : now,
          updatedAt: now,
          paperId: paperId ?? prev?.paperId,
          model: meta?.model ?? prev?.model,
          done: meta?.done ?? prev?.done,
          total: meta?.total ?? prev?.total,
          translationKind: prev?.translationKind,
        },
      },
    };
  });
}

/** Start/update a translation batch task. Events arrive with request_id. */
export function beginTranslationTask(
  requestId: string,
  paperId: string,
  title: string,
  total: number,
  kind: 'text' | 'layout' = 'text',
) {
  const id = `translation:${requestId}`;
  upsert(id, 'translation', title, `翻译 0/${total}`, 'running', paperId, {
    done: 0,
    total,
  });
  useTaskCenterStore.setState((state) => ({
    items: { ...state.items, [id]: { ...state.items[id], translationKind: kind } },
  }));
}

export function failTranslationTask(requestId: string, message: string) {
  const id = `translation:${requestId}`;
  const prev = useTaskCenterStore.getState().items[id];
  upsert(id, 'translation', prev?.title ?? '翻译', message, 'error', prev?.paperId, {
    done: prev?.done,
    total: prev?.total,
  });
}

const REVIEW_TERMINAL_STAGES = new Set(['done', 'partial', 'cancelled', 'error']);

let listenersReady = false;

/** 幂等安装 AI 进度事件监听；GlobalAiTasks 与任务面板挂载时各调一次。 */
export function ensureTaskCenterListeners() {
  if (listenersReady) return;
  listenersReady = true;

  listen<ReviewProgress>('library:review-progress', (e) => {
    const p = e.payload;
    if (REVIEW_TERMINAL_STAGES.has(p.stage)) {
      const status: TaskStatus =
        p.stage === 'done' ? 'done' : p.stage === 'partial' ? 'partial' : p.stage === 'cancelled' ? 'cancelled' : 'error';
      upsert(
        'review',
        'review',
        'AI 综述',
        status === 'done'
          ? '综述 已完成'
          : status === 'partial'
            ? '综述 部分完成'
            : status === 'cancelled'
              ? '综述 已取消'
              : '综述 失败',
        status
      );
      return;
    }
    if (p.delta || p.reasoning) return;
    const done = p.donePapers ?? p.doneSections ?? null;
    const total = p.totalPapers ?? (p.totalSections || null);
    upsert('review', 'review', 'AI 综述', done != null && total ? `综述 ${done}/${total}` : '综述 进行中', 'running');
  }).catch(() => {});

  listen<AiTableProgress>('library:ai-table-progress', (e) => {
    const p = e.payload;
    if (p.reasoning) return;
    if (p.finished) {
      const status: TaskStatus = p.finished === 'done' ? 'done' : p.finished === 'cancelled' ? 'cancelled' : 'stopped';
      upsert('table', 'table', 'AI 表格列', status === 'done' ? '表格 已完成' : status === 'cancelled' ? '表格 已取消' : '表格 已停止', status);
      return;
    }
    upsert('table', 'table', 'AI 表格列', `表格 ${p.done + p.failed}/${p.total}`, 'running');
  }).catch(() => {});

  listen<ClassifyProgress>(AI_CLASSIFY_PROGRESS_EVENT, (e) => {
    const p = e.payload;
    if (p.finished) {
      const status: TaskStatus = p.finished === 'done' ? 'done' : p.finished === 'cancelled' ? 'cancelled' : 'error';
      upsert('classify', 'classify', 'AI 文献分类', status === 'done' ? '分类 已完成 · 待审阅' : status === 'cancelled' ? '分类 已取消' : '分类 失败', status);
      return;
    }
    const label =
      p.stage === 'assign'
        ? `分类判定 ${p.done}/${p.total}`
        : p.stage === 'merge'
          ? '分类合并类目中'
          : p.stage === 'hierarchize'
            ? '分类归纳层级中'
            : `分类起草 ${p.done}/${p.total}`;
    upsert('classify', 'classify', 'AI 文献分类', label, 'running');
  }).catch(() => {});

  listen<TranslationBatchEvent>('translation:batch-event', (e) => {
    const p = e.payload;
    const id = `translation:${p.request_id}`;
    const prev = useTaskCenterStore.getState().items[id];
    if (!prev) return;
    if (p.type === 'done') {
      const status: TaskStatus = p.cancelled ? 'cancelled' : (p.failed ?? 0) > 0 ? 'partial' : 'done';
      const label = status === 'done' ? '翻译 已完成' : status === 'cancelled' ? '翻译 已取消' : `翻译 部分完成 · ${p.failed} 失败`;
      upsert(id, 'translation', prev.title, label, status, prev.paperId, {
        done: p.translated,
        total: prev.total,
      });
      return;
    }
    if (p.type === 'item' || p.type === 'item-error') {
      const done = (prev.done ?? 0) + 1;
      upsert(id, 'translation', prev.title, `翻译 ${done}/${prev.total ?? '?'}`, 'running', prev.paperId, {
        done,
        total: prev.total,
      });
    }
  }).catch(() => {});

  listen<PaperLayoutStartEvent>('paper:layout-start', (e) => {
    const p = e.payload;
    const id = `layout:${p.paper_id}`;
    upsert(id, 'layout', p.title ? `AI 版式 · ${p.title}` : 'AI 版式', `版式 ${p.done}/${p.total || '?'}`, 'running', p.paper_id, { model: p.model, done: p.done, total: p.total });
  }).catch(() => {});

  listen<PaperLayoutPageEvent>('paper:layout-page', (e) => {
    const p = e.payload;
    const id = `layout:${p.paper_id}`;
    const prev = useTaskCenterStore.getState().items[id];
    upsert(id, 'layout', prev?.title ?? 'AI 版式', `版式 ${p.done}/${p.total || '?'}`, 'running', p.paper_id, { model: p.model, done: p.done, total: p.total });
  }).catch(() => {});

  listen<PaperLayoutEndEvent>('paper:layout-end', (e) => {
    const p = e.payload;
    const id = `layout:${p.paper_id}`;
    const prev = useTaskCenterStore.getState().items[id];
    const status: TaskStatus = p.status === 'done' ? 'done' : p.status === 'partial' ? 'partial' : p.status === 'cancelled' ? 'cancelled' : 'error';
    upsert(
      id,
      'layout',
      prev?.title ?? 'AI 版式',
      status === 'done' ? '版式 已完成' : status === 'partial' ? '版式 部分完成' : status === 'cancelled' ? '版式 已停止' : '版式 失败',
      status,
      p.paper_id,
      { done: p.done, total: p.total, model: p.model },
    );
  }).catch(() => {});

  // Restore recent jobs from SQLite after app restart. Live progress still
  // comes from translation:batch-event; this only repopulates the task list.
  void translationJobsActive().then((jobs) => {
    for (const job of jobs) {
      const id = `translation:${job.request_id}`;
      const status: TaskStatus = job.status === 'done' ? 'done'
        : job.status === 'partial' ? 'partial'
        : job.status === 'cancelled' ? 'cancelled'
        : job.status === 'error' ? 'error'
        : job.status === 'interrupted' ? 'interrupted' : 'running';
      const label = status === 'done' ? '翻译 已完成'
        : status === 'partial' ? `翻译 部分完成 · ${job.failed} 失败`
        : status === 'cancelled' ? '翻译 已取消'
        : status === 'error' ? '翻译 失败'
        : status === 'interrupted' ? '翻译 已中断'
        : `翻译 ${job.done}/${job.total || '?'}`;
      upsert(id, 'translation', job.title || '翻译', label, status, job.paper_id, {
        done: job.done, total: job.total,
      });
      useTaskCenterStore.setState((state) => ({
        items: { ...state.items, [id]: { ...state.items[id], translationKind: job.kind } },
      }));
    }
  }).catch(() => {});
}
