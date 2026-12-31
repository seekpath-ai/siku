import { useCallback, useEffect, useMemo, useState } from 'react';
import { Inbox, Loader2, RefreshCw, X } from 'lucide-react';
import { Modal } from '@/components/ui/Modal';
import { ErrorNotice } from '@/components/ui/ErrorNotice';
import { listSyncOutbox, type SyncOutboxEntry } from '@/lib/tauri';
import { describeApiError, parseApiError, type ApiErrorInfo } from '@/lib/syncErrors';

interface Props {
  onClose: () => void;
  /** Flush the outbox (same action as the parent's "立即重试"); resolves to
   *  the failure info so the dialog can show it in place. */
  onRetry: () => Promise<ApiErrorInfo | null>;
}

/** Friendly labels for the tables that commonly appear in a changeset. */
const TABLE_LABELS: Record<string, string> = {
  notes: '笔记',
  note_links: '笔记链接',
  note_versions: '笔记版本',
  vaults: '笔记库',
  papers: '文献',
  attachments: '附件',
  annotations: '标注',
  collections: '分类',
  tags: '标签',
  paper_tags: '文献标签',
  paper_collections: '文献分类',
  related_papers: '相关文献',
  bookmarks: '书签',
  file_bookmarks: '文件书签',
  files: '文件',
  imports: '导入记录',
  saved_searches: '保存的搜索',
  saved_items: '收藏条目',
  chat_sessions: '会话',
  chat_messages: '聊天记录',
  agent_steps: '推理步骤',
  session_artifacts: '会话产物',
  projects: '项目',
  llm_providers: '模型提供商',
  translation_cache: '译文缓存',
  agent_memories: '智能体记忆',
  research_topics: '研究主题',
  research_sources: '研究来源',
  knowledge_domains: '知识域',
  knowledge_items: '知识条目',
  review_runs: '综述任务',
  review_paper_cards: '综述卡片',
  review_sections: '综述章节',
  ai_table_cells: 'AI 表格单元格',
  ai_table_term_cache: 'AI 表格词条',
  ai_table_presets: 'AI 表格预设',
  ai_classify_runs: '分类任务',
  ai_classify_items: '分类条目',
  settings: '设置',
};

interface OutboxSummary {
  rows?: number;
  tables?: Record<string, number>;
}

function parseSummary(raw: string | null): OutboxSummary | null {
  if (!raw) return null;
  try {
    const value = JSON.parse(raw) as OutboxSummary;
    if (typeof value === 'object' && value !== null) return value;
  } catch {
    // Older/unknown metadata: show the generic "旧版本批次" copy.
  }
  return null;
}

function formatTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function targetLabel(entry: SyncOutboxEntry): string {
  return entry.to_device_id ? `设备 ${entry.to_device_id.slice(0, 8)}` : '云端存档';
}

function summaryText(summary: OutboxSummary | null): string {
  if (!summary) return '旧版本排队的变更（无明细记录）';
  const tables = Object.entries(summary.tables ?? {})
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([table, count]) => `${TABLE_LABELS[table] ?? table} ${count}`);
  const rows = summary.rows ?? Object.values(summary.tables ?? {}).reduce((sum, count) => sum + count, 0);
  if (tables.length === 0) return `${rows} 处更改`;
  const shown = tables.slice(0, 3).join('、');
  const extra = tables.length > 3 ? ` 等 ${tables.length} 类` : '';
  return `${rows} 处更改（${shown}${extra}）`;
}

/** "待投递" details: what is queued, why it failed, and a retry entry point.
 *  Only counts/table names are shown — the ciphertext never leaves the DB. */
export function SyncOutboxDialog({ onClose, onRetry }: Props) {
  const [entries, setEntries] = useState<SyncOutboxEntry[] | null>(null);
  const [loading, setLoading] = useState(true);
  const [retrying, setRetrying] = useState(false);
  const [error, setError] = useState<ApiErrorInfo | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      setEntries(await listSyncOutbox());
      setError(null);
    } catch (e) {
      setError(parseApiError(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const handleRetry = async () => {
    setRetrying(true);
    setError(null);
    try {
      const failure = await onRetry();
      await load();
      // `load` clears the banner on success — restore the flush failure so the
      // user still sees why the retry did not deliver.
      if (failure) setError(failure);
    } catch (e) {
      setError(parseApiError(e));
    } finally {
      setRetrying(false);
    }
  };

  const totalRows = useMemo(
    () => (entries ?? []).reduce((sum, entry) => sum + (parseSummary(entry.summary)?.rows ?? 0), 0),
    [entries]
  );

  return (
    <Modal
      onClose={onClose}
      backdropClassName="bg-black/60"
      className="w-full max-w-lg max-h-[85vh] flex flex-col bg-surface border border-surface-hover rounded-xl p-4 space-y-3"
    >
      <div className="flex items-center justify-between shrink-0">
        <div>
          <div className="text-sm font-medium text-text-primary">待同步内容</div>
          <div className="text-[11px] text-text-secondary/60">
            只显示变更统计（表名 + 条数），正文仍加密保存在本机。
          </div>
        </div>
        <button
          onClick={onClose}
          className="text-text-secondary hover:text-text-primary transition-colors"
        >
          <X size={14} />
        </button>
      </div>

      {error && (
        <ErrorNotice error={error} title="加载待投递批次失败" onRetry={() => void load()} />
      )}

      <div className="min-h-0 flex-1 space-y-2 overflow-y-auto">
        {loading && entries === null ? (
          <div className="flex items-center gap-2 text-xs text-text-secondary/60 py-6 justify-center">
            <Loader2 size={13} className="animate-spin" /> 正在读取本地队列…
          </div>
        ) : entries && entries.length > 0 ? (
          entries.map((entry) => {
            const summary = parseSummary(entry.summary);
            const failure = entry.last_error ? describeApiError(parseApiError(entry.last_error)) : null;
            const failureText = entry.last_error?.includes('存储已满')
              ? '云端存储已满，等待扩容'
              : failure?.title;
            return (
              <div
                key={entry.id}
                className="rounded-lg border border-surface-hover bg-surface/60 px-3 py-2 space-y-1"
              >
                <div className="flex items-center justify-between gap-2 text-xs">
                  <span className="font-medium text-text-primary">{targetLabel(entry)}</span>
                  <span className="text-[10px] text-text-secondary/50">
                    {formatTime(entry.created_at)}
                  </span>
                </div>
                <div className="text-xs text-text-secondary">{summaryText(summary)}</div>
                <div className="flex items-center gap-2 text-[10px] text-text-secondary/60">
                  <span>{entry.retry_count > 0 ? `已尝试 ${entry.retry_count} 次` : '等待投递'}</span>
                  {entry.last_attempt_at && <span>· 上次尝试 {formatTime(entry.last_attempt_at)}</span>}
                  {failureText && <span className="text-amber-400/80">· {failureText}</span>}
                </div>
              </div>
            );
          })
        ) : (
          <div className="flex flex-col items-center gap-1 py-8 text-xs text-text-secondary/60">
            <Inbox size={18} />
            没有待投递批次
          </div>
        )}
      </div>

      <div className="flex items-center justify-between gap-2 shrink-0 pt-1">
        <span className="text-[11px] text-text-secondary/50">
          {entries && entries.length > 0
            ? `${entries.length} 个批次 · 共 ${totalRows} 处更改`
            : ''}
        </span>
        <div className="flex items-center gap-2">
          <button
            onClick={() => void load()}
            disabled={loading}
            className="flex items-center gap-1 px-2.5 py-1.5 bg-surface border border-surface-hover text-text-secondary text-xs rounded-lg hover:bg-surface-hover disabled:opacity-50 transition-colors"
          >
            {loading ? <Loader2 size={12} className="animate-spin" /> : <RefreshCw size={12} />}
            刷新
          </button>
          <button
            onClick={handleRetry}
            disabled={retrying || loading || (entries?.length ?? 0) === 0}
            className="flex items-center gap-1 px-3 py-1.5 bg-primary text-primary-foreground text-xs rounded-lg hover:bg-primary-hover disabled:opacity-50 transition-opacity"
          >
            {retrying ? <Loader2 size={12} className="animate-spin" /> : <RefreshCw size={12} />}
            立即重试
          </button>
        </div>
      </div>
    </Modal>
  );
}
