import { useEffect, useState } from 'react';
import { X, Sparkles, Loader2 } from 'lucide-react';
import { Modal } from '@/components/ui/Modal';
import { paperLayoutSummary, type PaperLayoutSummary } from '@/lib/tauri';

interface Props {
  isOpen: boolean;
  onClose: () => void;
  paperId: string;
  totalPages: number;
  currentPage: number;
  force?: boolean;
  detectBodyEnd: () => Promise<number | null>;
  onStart: (pages: number[], mode: 'normal' | 'strict', concurrency: number) => void;
}

type Scope = 'all' | 'body' | 'current' | 'custom';

export function LayoutGenerateScopeDialog({ isOpen, onClose, paperId, totalPages, currentPage, force, detectBodyEnd, onStart }: Props) {
  const [scope, setScope] = useState<Scope>('all');
  const [start, setStart] = useState(1);
  const [end, setEnd] = useState(totalPages || currentPage);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  const [mode, setMode] = useState<'normal' | 'strict'>('normal');
  const [concurrency, setConcurrency] = useState(2);
  const [summary, setSummary] = useState<PaperLayoutSummary | null>(null);

  useEffect(() => {
    if (!isOpen) return;
    let active = true;
    paperLayoutSummary(paperId).then((s) => { if (active) setSummary(s); }).catch(() => { if (active) setSummary(null); });
    return () => { active = false; };
  }, [isOpen, paperId]);
  if (!isOpen) return null;
  const clamp = (v: number) => Math.max(1, Math.min(totalPages || 1, v));

  const donePages = new Set(summary?.pages.filter((p) => p.status === 'done').map((p) => p.page) ?? []);
  const strictEligible = (page: number, selected: Set<number>) => {
    if (page === 1) return true;
    return selected.has(page - 1) || donePages.has(page - 1);
  };

  const run = async () => {
    setBusy(true);
    setNote(null);
    try {
      let pages: number[] = [];
      if (scope === 'body') {
        const bodyEnd = await detectBodyEnd();
        if (bodyEnd == null) {
          setNote('未检测到参考文献/附录起始页，将生成全部页面。');
          pages = Array.from({ length: totalPages }, (_, i) => i + 1);
        } else {
          const endPage = Math.max(1, Math.min(totalPages, bodyEnd));
          setNote(`检测到正文到第 ${endPage} 页，跳过后续参考文献/附录。`);
          pages = Array.from({ length: endPage }, (_, i) => i + 1);
        }
      } else if (scope === 'current') {
        pages = [currentPage];
      } else if (scope === 'custom') {
        const s = Math.min(start, end);
        const e = Math.max(start, end);
        pages = Array.from({ length: e - s + 1 }, (_, i) => s + i);
      } else {
        pages = Array.from({ length: totalPages }, (_, i) => i + 1);
      }
      if (mode === 'strict') {
        const selected = new Set(pages);
        const blocked = pages.find((page) => !strictEligible(page, selected));
        if (blocked) {
          setNote(`严格模式：第 ${blocked} 页需要第 ${blocked - 1} 页已有 AI 版式，或在本批次中先生成`);
          return;
        }
      }
      onStart(pages, mode, mode === 'strict' ? 1 : concurrency);
      onClose();
    } finally {
      setBusy(false);
    }
  };

  const option = (id: Scope, title: string, detail: string) => (
    <label className={`flex cursor-pointer items-start gap-2 rounded border px-2.5 py-2 text-xs ${scope === id ? 'border-primary/40 bg-primary/5 text-text-primary' : 'border-surface-hover text-text-secondary hover:bg-surface-hover'}`}>
      <input type="radio" checked={scope === id} onChange={() => setScope(id)} className="mt-0.5" />
      <span>
        <span className="block">{title}</span>
        <span className="block text-[10px] text-text-secondary/60">{detail}</span>
      </span>
    </label>
  );

  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="w-full max-w-md rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 flex items-center justify-between">
          <div className="flex items-center gap-1.5 text-sm font-medium text-text-primary"><Sparkles size={14} />{force ? '重新生成 AI 版式' : '生成 AI 版式'}</div>
          <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary"><X size={15} /></button>
        </div>
        <p className="mb-2 text-[11px] text-text-secondary/60">选择生成范围。参考文献和附录通常只需阅读，不必翻译或完整识别。</p>
        <p className="mb-3 text-[10px] leading-relaxed text-amber-400/80">生成会调用多模态大模型并产生词元消费，请注意账号余额。</p>
        <div className="space-y-1.5">
          {option('all', '全部页面', `共 ${totalPages} 页，完整归档`)}
          {option('body', '正文优先', '检测参考文献/附录起始页，跳过后续页面')}
          {option('current', '当前页', `只生成第 ${currentPage} 页`)}
          {option('custom', '自定义范围', '指定起止页')}
        </div>
        <div className="mt-3 rounded border border-surface-hover bg-surface/40 p-2 text-[11px]">
          <div className="mb-1 text-text-secondary">生成模式</div>
          <label className="mr-3 inline-flex items-center gap-1"><input type="radio" checked={mode === 'normal'} onChange={() => setMode('normal')} /> 普通</label>
          <label className="inline-flex items-center gap-1"><input type="radio" checked={mode === 'strict'} onChange={() => setMode('strict')} /> 严格</label>
          <div className="mt-1 text-[10px] leading-relaxed text-text-secondary/60">
            {mode === 'normal'
              ? '普通模式：前页 tail 使用原始文本行，可并发调用模型。'
              : '严格模式：第 N 页要求第 N-1 页已有 AI 版式，按页串行执行。'}
          </div>
          {mode === 'normal' && (
            <div className="mt-1 flex items-center gap-2">
              <label htmlFor="layout-concurrency">并发数</label>
              <input id="layout-concurrency" type="number" min={1} max={50} value={concurrency} onChange={(e) => setConcurrency(Math.max(1, Math.min(50, Number(e.target.value) || 1)))} className="w-14 rounded border border-surface-hover bg-background px-1 py-0.5 text-center" />
              <span className="text-text-secondary/50">1–50</span>
            </div>
          )}
        </div>
        {scope === 'custom' && (
          <div className="mt-3 flex items-center gap-2 text-xs">
            <label>起始</label>
            <input type="number" min={1} max={totalPages} value={start} onChange={(e) => setStart(clamp(Number(e.target.value) || 1))} className="w-16 rounded border border-surface-hover bg-surface px-2 py-1 text-center" />
            <span>—</span>
            <label>结束</label>
            <input type="number" min={1} max={totalPages} value={end} onChange={(e) => setEnd(clamp(Number(e.target.value) || 1))} className="w-16 rounded border border-surface-hover bg-surface px-2 py-1 text-center" />
          </div>
        )}
        {note && <div className="mt-2 text-[10px] text-amber-400">{note}</div>}
        <div className="mt-4 flex justify-end gap-2">
          <button onClick={onClose} className="rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover">取消</button>
          <button onClick={() => void run()} disabled={busy} className="inline-flex items-center gap-1.5 rounded bg-primary px-3 py-1.5 text-xs text-primary-foreground disabled:opacity-40">
            {busy ? <Loader2 size={12} className="animate-spin" /> : <Sparkles size={12} />}
            {busy ? '检测中…' : '开始生成'}
          </button>
        </div>
      </div>
    </Modal>
  );
}
