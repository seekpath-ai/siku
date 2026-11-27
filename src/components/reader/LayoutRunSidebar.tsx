import { X } from 'lucide-react';
import type { PaperLayout, PaperLayoutResultPage } from '@/lib/tauri';

export interface LayoutRunSidebarProps {
  layout: PaperLayout | null;
  run: { model: string; total: number; startedAt: number } | null;
  streams?: Record<number, { reasoning: string; content: string; kind: string; elapsedMs: number }>;
  progress: { done: number; total: number } | null;
  generating: boolean;
  cancelling?: boolean;
  error: string | null;
  onClose: () => void;
}

function statusLabel(kind: string | undefined): string {
  if (!kind) return '排队中';
  if (kind === 'page-start') return '请求中';
  if (kind === 'reasoning-delta') return '推理流式输出';
  if (kind === 'content-delta') return '最终回复流式输出';
  if (kind === 'heartbeat') return '等待模型响应';
  return kind;
}

function pageNumbers(layout: PaperLayout | null, run: LayoutRunSidebarProps['run'], streams: LayoutRunSidebarProps['streams']): number[] {
  const max = Math.max(
    run?.total ?? 0,
    ...(layout?.pages.map((p) => p.page) ?? [0]),
    ...Object.keys(streams ?? {}).map(Number),
    1,
  );
  return Array.from({ length: max }, (_, i) => i + 1);
}

/**
 * Dedicated, independently scrollable diagnostics sidebar. It deliberately
 * sits outside the Markdown flow so long reasoning/JSON never widens or
 * overlaps the reading pane.
 */
export function LayoutRunSidebar({
  layout,
  run,
  streams,
  progress,
  generating,
  cancelling,
  error,
  onClose,
}: LayoutRunSidebarProps) {
  const pages = pageNumbers(layout, run, streams);
  const byPage = new Map<number, PaperLayoutResultPage>();
  layout?.pages.forEach((p) => byPage.set(p.page, p));
  return (
    <aside className="absolute inset-y-0 right-0 z-30 flex w-[min(380px,100%)] flex-col border-l border-surface-hover bg-background shadow-2xl">
      <div className="flex shrink-0 items-center justify-between border-b border-surface-hover px-3 py-2.5">
        <div>
          <div className="text-xs font-medium text-text-primary">运行详情</div>
          <div className="mt-0.5 font-mono text-[10px] text-text-secondary/50">
            {run?.model ?? '等待模型信息'} · {progress ? `${progress.done}/${progress.total || run?.total || '?'}` : '尚未开始'}
          </div>
        </div>
        <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary" title="收起运行详情">
          <X size={15} />
        </button>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3 text-[11px]">
        {error && <pre className="mb-3 whitespace-pre-wrap break-words rounded border border-red-500/25 bg-red-500/5 p-2 text-red-400/90">{error}</pre>}
        <div className="space-y-3">
          {pages.map((page) => {
            const s = streams?.[page];
            const done = byPage.get(page);
            const status = done?.error
              ? `失败 · ${done.error.stage}`
              : done
                ? '已完成'
                : statusLabel(s?.kind);
            return (
              <section key={page} className="rounded-lg border border-surface-hover/70 bg-surface/40 p-2.5">
                <div className="flex items-center justify-between gap-2">
                  <span className="font-medium text-text-secondary">第 {page} 页</span>
                  <span className={`font-mono text-[10px] ${done?.error ? 'text-red-400' : s?.kind === 'heartbeat' ? 'text-amber-400/80' : 'text-text-secondary/50'}`}>
                    {status}{s ? ` · ${(s.elapsedMs / 1000).toFixed(1)}s` : ''}
                  </span>
                </div>

                {done?.error && (
                  <pre className="mt-2 max-h-32 overflow-y-auto whitespace-pre-wrap break-words rounded bg-red-500/5 p-2 text-[10px] text-red-400/80">
                    {done.error.message}
                  </pre>
                )}

                {s?.reasoning && (
                  <div className="mt-2">
                    <div className="mb-1 text-[10px] text-text-secondary/50">推理</div>
                    <pre className="max-h-56 overflow-y-auto whitespace-pre-wrap break-words rounded bg-background/70 p-2 text-[10px] leading-4 text-text-secondary/80">{s.reasoning}</pre>
                  </div>
                )}
                {s?.content && (
                  <div className="mt-2">
                    <div className="mb-1 text-[10px] text-text-secondary/50">最终回复（原始流）</div>
                    <pre className="max-h-40 overflow-y-auto whitespace-pre-wrap break-words rounded bg-background/70 p-2 text-[10px] leading-4 text-text-secondary/80">{s.content}</pre>
                  </div>
                )}
                {!s?.reasoning && !s?.content && !done?.error && (
                  <div className="mt-1.5 text-[10px] text-text-secondary/40">
                    {done ? '已完成，选择 Markdown 段落可查看锚点' : generating ? '等待模型返回第一个 token…' : '尚未生成'}
                  </div>
                )}

                {done?.diagnostics && (
                  <details className="mt-2 border-t border-surface-hover/60 pt-1.5">
                    <summary className="cursor-pointer text-[10px] text-text-secondary/60">请求详情</summary>
                    <div className="mt-1 grid grid-cols-2 gap-x-2 gap-y-0.5 font-mono text-[10px] text-text-secondary/70">
                      <div>http: {done.diagnostics.http_status ?? '—'}</div>
                      <div>elapsed: {done.diagnostics.elapsed_ms}ms</div>
                      <div>finish: {done.diagnostics.finish_reason ?? '—'}</div>
                      <div>prompt: {done.diagnostics.prompt_tokens ?? '—'}</div>
                      <div>completion: {done.diagnostics.completion_tokens ?? '—'}</div>
                      <div>total: {done.diagnostics.total_tokens ?? '—'}</div>
                    </div>
                    {done.diagnostics.reasoning && (
                      <details className="mt-1">
                        <summary className="cursor-pointer text-[10px] text-text-secondary/60">模型推理</summary>
                        <pre className="mt-1 max-h-48 overflow-y-auto whitespace-pre-wrap break-words text-[10px] text-text-secondary/70">{done.diagnostics.reasoning}</pre>
                      </details>
                    )}
                  </details>
                )}
              </section>
            );
          })}
        </div>
        {cancelling && <div className="mt-3 text-center text-[10px] text-amber-400/80">正在中止…</div>}
      </div>
    </aside>
  );
}
