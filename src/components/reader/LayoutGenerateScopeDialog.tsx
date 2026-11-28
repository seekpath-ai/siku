import { useState } from 'react';
import { X, Sparkles, Loader2 } from 'lucide-react';
import { Modal } from '@/components/ui/Modal';

interface Props {
  isOpen: boolean;
  onClose: () => void;
  totalPages: number;
  currentPage: number;
  force?: boolean;
  detectBodyEnd: () => Promise<number | null>;
  onStart: (pages: number[]) => void;
}

type Scope = 'all' | 'body' | 'current' | 'custom';

export function LayoutGenerateScopeDialog({ isOpen, onClose, totalPages, currentPage, force, detectBodyEnd, onStart }: Props) {
  const [scope, setScope] = useState<Scope>('all');
  const [start, setStart] = useState(1);
  const [end, setEnd] = useState(totalPages || currentPage);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  if (!isOpen) return null;
  const clamp = (v: number) => Math.max(1, Math.min(totalPages || 1, v));

  const run = async () => {
    setBusy(true);
    setNote(null);
    try {
      if (scope === 'body') {
        const bodyEnd = await detectBodyEnd();
        if (bodyEnd == null) {
          setNote('未检测到参考文献/附录起始页，将生成全部页面。');
          onStart(Array.from({ length: totalPages }, (_, i) => i + 1));
        } else {
          const endPage = Math.max(1, Math.min(totalPages, bodyEnd));
          setNote(`检测到正文到第 ${endPage} 页，跳过后续参考文献/附录。`);
          onStart(Array.from({ length: endPage }, (_, i) => i + 1));
        }
      } else if (scope === 'current') {
        onStart([currentPage]);
      } else if (scope === 'custom') {
        const s = Math.min(start, end);
        const e = Math.max(start, end);
        onStart(Array.from({ length: e - s + 1 }, (_, i) => s + i));
      } else {
        onStart(Array.from({ length: totalPages }, (_, i) => i + 1));
      }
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
        <p className="mb-3 text-[11px] text-text-secondary/60">选择生成范围。参考文献和附录通常只需阅读，不必翻译或完整识别。</p>
        <div className="space-y-1.5">
          {option('all', '全部页面', `共 ${totalPages} 页，完整归档`)}
          {option('body', '正文优先', '检测参考文献/附录起始页，跳过后续页面')}
          {option('current', '当前页', `只生成第 ${currentPage} 页`)}
          {option('custom', '自定义范围', '指定起止页')}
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
          <button onClick={() => void run()} disabled={busy} className="inline-flex items-center gap-1.5 rounded bg-primary px-3 py-1.5 text-xs text-white disabled:opacity-40">
            {busy ? <Loader2 size={12} className="animate-spin" /> : <Sparkles size={12} />}
            {busy ? '检测中…' : '开始生成'}
          </button>
        </div>
      </div>
    </Modal>
  );
}
