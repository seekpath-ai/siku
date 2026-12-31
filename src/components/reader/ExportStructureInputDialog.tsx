import { useEffect, useState } from 'react';
import { X, Download, Loader2 } from 'lucide-react';
import { paperLayoutExportInput, paperLayoutSummary, type PaperLayoutSummary } from '@/lib/tauri';
import { Modal } from '@/components/ui/Modal';

interface Props {
  isOpen: boolean;
  onClose: () => void;
  paperId: string;
  totalPages: number;
  currentPage: number;
}

export function ExportStructureInputDialog({ isOpen, onClose, paperId, totalPages, currentPage }: Props) {
  const [start, setStart] = useState(currentPage);
  const [end, setEnd] = useState(currentPage);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [strict, setStrict] = useState(false);
  const [summary, setSummary] = useState<PaperLayoutSummary | null>(null);

  useEffect(() => {
    if (!isOpen) return;
    let active = true;
    paperLayoutSummary(paperId).then((s) => { if (active) setSummary(s); }).catch(() => { if (active) setSummary(null); });
    return () => { active = false; };
  }, [isOpen, paperId]);

  if (!isOpen) return null;
  const clamp = (v: number) => Math.max(1, Math.min(totalPages, v));
  const count = Math.max(0, end - start + 1);
  const donePages = new Set(summary?.pages.filter((p) => p.status === 'done').map((p) => p.page) ?? []);
  const strictEligible = (page: number) => page === 1 || donePages.has(page - 1);
  const selectedPages = Array.from({ length: count }, (_, i) => start + i);
  const firstBlocked = strict ? selectedPages.find((p) => !strictEligible(p)) : undefined;

  const run = async () => {
    if (start > end) { setError('起始页不能大于结束页'); return; }
    if (strict && firstBlocked) {
      setError(`严格模式：第 ${firstBlocked} 页需要第 ${firstBlocked - 1} 页已有 AI 版式`);
      return;
    }
    setBusy(true); setError(null); setMessage(null);
    try {
      const { open } = await import('@tauri-apps/plugin-dialog');
      const dir = await open({ directory: true, multiple: false, title: '选择识别请求导出位置' });
      if (typeof dir !== 'string' || !dir) return;
      const pages = Array.from({ length: count }, (_, i) => start + i);
      const result = await paperLayoutExportInput(paperId, pages, dir, strict);
      setMessage(`已导出 ${result.pages.length} 页到 ${result.dir}`);
    } catch (e) {
      setError(String(e).replace(/^Error:\s*/, ''));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="w-full max-w-md rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 flex items-center justify-between">
          <div className="text-sm font-medium text-text-primary">导出识别请求</div>
          <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary"><X size={16} /></button>
        </div>
        <p className="mb-3 text-[11px] leading-relaxed text-text-secondary/60">
          生成一个独立导出文件夹。每页包含 page.png 和 prompt.txt，根目录 README.txt 说明外部模型使用步骤。
        </p>
        <div className="mb-3 rounded border border-surface-hover bg-surface/40 p-2 text-[11px]">
          <div className="mb-1 text-text-secondary">导出模式</div>
          <label className="mr-3 inline-flex items-center gap-1">
            <input type="radio" checked={!strict} onChange={() => setStrict(false)} /> 普通
          </label>
          <label className="inline-flex items-center gap-1">
            <input type="radio" checked={strict} onChange={() => setStrict(true)} /> 严格
          </label>
          <div className="mt-1 text-[10px] leading-relaxed text-text-secondary/60">
            {strict
              ? `严格模式：第 1 页可直接导出；第 N 页要求第 N-1 页已有 AI 版式。${firstBlocked ? `当前第 ${firstBlocked} 页不满足。` : ''}`
              : '普通模式：上一页上下文取原始文本行，由模型根据页面图片判断。'}
          </div>
        </div>
        <div className="mb-2 flex items-center gap-2 text-xs">
          <label>起始页</label>
          <input type="number" min={1} max={totalPages} value={start} onChange={(e) => setStart(clamp(Number(e.target.value) || 1))} className="w-16 rounded border border-surface-hover bg-surface px-2 py-1 text-center" />
          <span>—</span>
          <label>结束页</label>
          <input type="number" min={1} max={totalPages} value={end} onChange={(e) => setEnd(clamp(Number(e.target.value) || 1))} className="w-16 rounded border border-surface-hover bg-surface px-2 py-1 text-center" />
          <span className="text-text-secondary/50">/ {totalPages} 页</span>
        </div>
        <div className="mb-3 flex items-center justify-between text-[10px] text-text-secondary/60">
          <span>当前选择 {count} 页</span>
          {count > 5 && <span className="text-amber-400">页数较多，外部模型上下文可能不足，建议分批导出</span>}
        </div>
        <button onClick={() => void run()} disabled={busy} className="inline-flex w-full items-center justify-center gap-1.5 rounded bg-primary px-3 py-2 text-xs font-medium text-primary-foreground disabled:opacity-50">
          {busy ? <Loader2 size={13} className="animate-spin" /> : <Download size={13} />}
          {busy ? '导出中…' : '选择导出位置并导出'}
        </button>
        {message && <div className="mt-2 break-all text-[10px] text-emerald-400">{message}</div>}
        {error && <div className="mt-2 text-[10px] text-red-400">{error}</div>}
      </div>
    </Modal>
  );
}
