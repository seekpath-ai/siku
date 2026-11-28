import { useState } from 'react';
import { Loader2, RefreshCw, X } from 'lucide-react';
import { convertFileSrc } from '@tauri-apps/api/core';
import { paperLayoutExport, paperLayoutExportBundle, paperLayoutExportText, paperLayoutRequest, type PaperLayout, type PaperLayoutRequest, type PaperLayoutResultPage } from '@/lib/tauri';

async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    try {
      const ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand('copy');
      ta.remove();
      return ok;
    } catch {
      return false;
    }
  }
}

function TextActions({ text, onDownload }: { text: string; onDownload?: () => void | Promise<void> }) {
  const [copied, setCopied] = useState(false);
  return (
    <span className="ml-2 inline-flex items-center gap-1.5">
      <button
        onClick={(e) => {
          e.stopPropagation();
          void copyText(text).then((ok) => {
            if (!ok) return;
            setCopied(true);
            window.setTimeout(() => setCopied(false), 1500);
          });
        }}
        className={`${copied ? 'text-emerald-400' : 'text-text-secondary/60 hover:text-primary'}`}
        title="复制"
      >
        {copied ? '已复制' : '复制'}
      </button>
      {onDownload && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            void onDownload();
          }}
          className="text-text-secondary/60 hover:text-primary"
          title="下载"
        >
          下载
        </button>
      )}
    </span>
  );
}

export interface LayoutRunSidebarProps {
  paperId: string;
  layout: PaperLayout | null;
  run: { model: string; total: number; startedAt: number } | null;
  streams?: Record<number, { reasoning: string; content: string; kind: string; elapsedMs: number }>;
  progress: { done: number; total: number } | null;
  generating: boolean;
  cancelling?: boolean;
  error: string | null;
  onClose: () => void;
  onRegenerateAll: () => void;
  onRegeneratePage: (page: number) => void;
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

export function LayoutRunSidebar({
  paperId,
  layout,
  run,
  streams,
  progress,
  generating,
  cancelling,
  error,
  onClose,
  onRegenerateAll,
  onRegeneratePage,
}: LayoutRunSidebarProps) {
  const [requestPage, setRequestPage] = useState<number | null>(null);
  const [request, setRequest] = useState<PaperLayoutRequest | null>(null);
  const [requestLoading, setRequestLoading] = useState(false);
  const [toast, setToast] = useState<string | null>(null);
  const notify = (message: string) => {
    setToast(message);
    window.setTimeout(() => setToast(null), 1800);
  };
  const saveArtifact = async (page: number, kind: string, label: string, ext: string) => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const dest = await save({
        defaultPath: `page-${String(page).padStart(3, '0')}-${label}.${ext}`,
        filters: [{ name: label, extensions: [ext] }],
      });
      if (!dest) return;
      await paperLayoutExport(paperId, page, kind as 'request' | 'response' | 'reasoning' | 'image' | 'diagnostics', dest);
      notify('已保存');
    } catch (e) {
      notify(`保存失败：${String(e).replace(/^Error:\s*/, '')}`);
    }
  };
  const saveText = async (label: string, ext: string, text: string) => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const dest = await save({
        defaultPath: `${label}.${ext}`,
        filters: [{ name: label, extensions: [ext] }],
      });
      if (!dest) return;
      await paperLayoutExportText(dest, text);
      notify('已保存');
    } catch (e) {
      notify(`保存失败：${String(e).replace(/^Error:\s*/, '')}`);
    }
  };
  const saveBundle = async (page: number) => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const dest = await save({
        defaultPath: `page-${String(page).padStart(3, '0')}-diagnostics.zip`,
        filters: [{ name: '诊断包', extensions: ['zip'] }],
      });
      if (!dest) return;
      await paperLayoutExportBundle(paperId, page, dest);
      notify('诊断包已保存');
    } catch (e) {
      notify(`保存失败：${String(e).replace(/^Error:\s*/, '')}`);
    }
  };
  const pages = pageNumbers(layout, run, streams);
  const byPage = new Map<number, PaperLayoutResultPage>();
  layout?.pages.forEach((p) => byPage.set(p.page, p));

  const openRequest = async (page: number) => {
    setRequestPage(page);
    setRequest(null);
    setRequestLoading(true);
    try {
      setRequest(await paperLayoutRequest(paperId, page));
    } finally {
      setRequestLoading(false);
    }
  };

  return (
    <aside className="relative flex h-full min-h-0 w-full flex-col bg-background">
      <div className="flex shrink-0 items-start justify-between gap-2 border-b border-surface-hover px-3 py-2.5">
        <div className="min-w-0">
          <div className="text-xs font-medium text-text-primary">运行详情</div>
          <div className="mt-0.5 truncate font-mono text-[10px] text-text-secondary/50">
            {run?.model ?? '等待模型信息'} · {progress ? `${progress.done}/${progress.total || run?.total || '?'}` : '尚未开始'}
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          <button
            onClick={onRegenerateAll}
            disabled={generating}
            className="inline-flex items-center gap-1 rounded border border-surface-hover px-1.5 py-1 text-[10px] text-text-secondary hover:text-primary disabled:opacity-40"
            title="重新生成全部页面"
          >
            <RefreshCw size={11} /> 全部
          </button>
          <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary" title="收起运行详情">
            <X size={15} />
          </button>
        </div>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3 text-[11px]">
        {error && <pre className="mb-3 whitespace-pre-wrap break-words rounded border border-red-500/25 bg-red-500/5 p-2 text-red-400/90">{error}</pre>}
        <div className="space-y-3">
          {pages.map((page) => {
            const s = streams?.[page];
            const done = byPage.get(page);
            const status = done?.error ? `失败 · ${done.error.stage}` : done ? '已完成' : statusLabel(s?.kind);
            return (
              <section key={page} className="rounded-lg border border-surface-hover/70 bg-surface/40 p-2.5">
                <div className="flex items-center justify-between gap-2">
                  <span className="font-medium text-text-secondary">第 {page} 页</span>
                  <div className="flex items-center gap-1.5">
                    <span className={`font-mono text-[10px] ${done?.error ? 'text-red-400' : s?.kind === 'heartbeat' ? 'text-amber-400/80' : 'text-text-secondary/50'}`}>
                      {status}{s ? ` · ${(s.elapsedMs / 1000).toFixed(1)}s` : ''}
                    </span>
                    <button
                      onClick={() => onRegeneratePage(page)}
                      disabled={generating}
                      className="text-text-secondary/60 hover:text-primary disabled:opacity-30"
                      title="只重新生成这一页"
                    >
                      <RefreshCw size={11} />
                    </button>
                    <button
                      onClick={() => void openRequest(page)}
                      className="text-text-secondary/60 hover:text-primary"
                      title="查看发给模型的 prompt 和截图"
                    >
                      请求
                    </button>
                    <button
                      onClick={() => void saveBundle(page)}
                      className="text-text-secondary/60 hover:text-primary"
                      title="导出这一页的诊断包"
                    >
                      诊断包
                    </button>
                  </div>
                </div>

                {done?.error && (
                  <pre className="mt-2 max-h-32 overflow-y-auto whitespace-pre-wrap break-words rounded bg-red-500/5 p-2 text-[10px] text-red-400/80">
                    {done.error.message}
                  </pre>
                )}

                {s?.reasoning && (
                  <div className="mt-2">
                    <div className="mb-1 flex items-center text-[10px] text-text-secondary/50">
                      推理
                      <TextActions text={s.reasoning} onDownload={() => saveArtifact(page, 'reasoning', 'reasoning', 'txt')} />
                    </div>
                    <pre className="max-h-56 overflow-y-auto whitespace-pre-wrap break-words rounded bg-background/70 p-2 text-[10px] leading-4 text-text-secondary/80">{s.reasoning}</pre>
                  </div>
                )}
                {s?.content && (
                  <div className="mt-2">
                    <div className="mb-1 flex items-center text-[10px] text-text-secondary/50">
                      最终回复（原始流）
                      <TextActions text={s.content} onDownload={generating ? undefined : () => saveArtifact(page, 'response', 'response', 'txt')} />
                    </div>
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
                        <div className="mt-1 flex justify-end">
                          <TextActions text={done.diagnostics.reasoning} onDownload={() => saveArtifact(page, 'reasoning', 'reasoning', 'txt')} />
                        </div>
                        <pre className="mt-1 max-h-48 overflow-y-auto whitespace-pre-wrap break-words text-[10px] text-text-secondary/70">{done.diagnostics.reasoning}</pre>
                      </details>
                    )}
                  </details>
                )}
                {done?.diagnostics?.response_text && (
                  <details className="mt-1 border-t border-surface-hover/60 pt-1.5">
                    <summary className="cursor-pointer text-[10px] text-text-secondary/60">最终回复原文</summary>
                    <div className="mt-1 flex justify-end">
                      <TextActions text={done.diagnostics.response_text} onDownload={() => saveArtifact(page, 'response', 'response', 'txt')} />
                    </div>
                    <pre className="mt-1 max-h-48 overflow-y-auto whitespace-pre-wrap break-words text-[10px] text-text-secondary/70">{done.diagnostics.response_text}</pre>
                  </details>
                )}
              </section>
            );
          })}
        </div>
        {cancelling && <div className="mt-3 text-center text-[10px] text-amber-400/80">正在中止…</div>}
      </div>

      {requestPage != null && (
        <div className="absolute inset-0 z-50 flex flex-col bg-background/95 p-3">
          <div className="mb-2 flex items-center justify-between">
            <div className="text-xs font-medium text-text-primary">第 {requestPage} 页请求</div>
            <button onClick={() => setRequestPage(null)} className="p-1 text-text-secondary hover:text-text-primary"><X size={14} /></button>
          </div>
          {requestLoading ? (
            <div className="flex items-center gap-2 text-xs text-text-secondary"><Loader2 size={13} className="animate-spin" /> 读取请求…</div>
          ) : !request ? (
            <div className="text-xs text-text-secondary/60">没有保存的请求记录。</div>
          ) : (
            <div className="min-h-0 flex-1 overflow-y-auto space-y-3">
              <div className="font-mono text-[10px] text-text-secondary/60">
                {request.model} · {request.dpi} DPI · {request.image_width}×{request.image_height}px
              </div>
              <div className="relative">
                <img src={convertFileSrc(request.image_path)} alt="page" className="w-full rounded border border-surface-hover" />
                <button
                  onClick={() => void saveArtifact(requestPage, 'image', 'page', 'png')}
                  className="absolute right-2 top-2 rounded bg-background/90 px-2 py-1 text-[10px] text-text-secondary hover:text-primary"
                >
                  下载截图
                </button>
              </div>
              <details open>
                <summary className="flex cursor-pointer items-center text-[11px] text-text-secondary">
                  System prompt
                  <TextActions text={request.system_prompt} onDownload={() => saveText(`system-prompt-${requestPage}`, 'txt', request.system_prompt)} />
                </summary>
                <pre className="mt-1 max-h-48 overflow-y-auto whitespace-pre-wrap break-words rounded bg-surface p-2 text-[10px] text-text-secondary/80">{request.system_prompt}</pre>
              </details>
              <details open>
                <summary className="flex cursor-pointer items-center text-[11px] text-text-secondary">
                  User prompt
                  <TextActions text={request.user_prompt} onDownload={() => saveText(`user-prompt-${requestPage}`, 'txt', request.user_prompt)} />
                </summary>
                <pre className="mt-1 max-h-72 overflow-y-auto whitespace-pre-wrap break-words rounded bg-surface p-2 text-[10px] text-text-secondary/80">{request.user_prompt}</pre>
              </details>
              <div className="flex justify-end">
                <button
                  onClick={() => void saveArtifact(requestPage, 'request', 'request', 'json')}
                  className="rounded border border-surface-hover px-2 py-1 text-[10px] text-text-secondary hover:text-primary"
                >
                  下载请求 JSON
                </button>
              </div>
            </div>
          )}
        </div>
      )}
      {toast && (
        <div className="absolute bottom-3 left-1/2 z-[60] -translate-x-1/2 rounded bg-surface px-3 py-1.5 text-[11px] text-text-primary shadow-lg border border-surface-hover">
          {toast}
        </div>
      )}
    </aside>
  );
}
