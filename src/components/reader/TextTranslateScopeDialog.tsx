import { useState } from 'react';
import { X, Languages } from 'lucide-react';
import { Modal } from '@/components/ui/Modal';

interface Props {
  isOpen: boolean;
  onClose: () => void;
  currentPage: number;
  totalPages: number;
  countFor: (startPage: number, endPage: number) => number;
  onStart: (startPage: number, endPage: number) => void;
}

type Scope = 'current' | 'all' | 'custom';

export function TextTranslateScopeDialog({ isOpen, onClose, currentPage, totalPages, countFor, onStart }: Props) {
  const [scope, setScope] = useState<Scope>('current');
  const [start, setStart] = useState(currentPage);
  const [end, setEnd] = useState(currentPage);
  if (!isOpen) return null;
  const clamp = (v: number) => Math.max(1, Math.min(totalPages || 1, v));
  const range = scope === 'current'
    ? [currentPage, currentPage]
    : scope === 'all'
      ? [1, totalPages]
      : [Math.min(start, end), Math.max(start, end)];
  const count = countFor(range[0], range[1]);

  const option = (id: Scope, title: string, detail: string) => (
    <label className={`flex cursor-pointer items-center gap-2 rounded border px-2.5 py-2 text-xs ${scope === id ? 'border-primary/40 bg-primary/5 text-text-primary' : 'border-surface-hover text-text-secondary hover:bg-surface-hover'}`}>
      <input type="radio" checked={scope === id} onChange={() => setScope(id)} />
      <span className="flex-1">
        <span className="block">{title}</span>
        <span className="block text-[10px] text-text-secondary/60">{detail}</span>
      </span>
    </label>
  );

  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="w-full max-w-sm rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 flex items-center justify-between">
          <div className="flex items-center gap-1.5 text-sm font-medium text-text-primary"><Languages size={14} />翻译范围</div>
          <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary"><X size={15} /></button>
        </div>
        <div className="space-y-1.5">
          {option('current', '当前页', `第 ${currentPage} 页`)}
          {option('all', '全部', `共 ${totalPages} 页`)}
          {option('custom', '自定义页码', '指定起始页和终止页')}
        </div>
        {scope === 'custom' && (
          <div className="mt-3 flex items-center gap-2 text-xs">
            <label>起始</label>
            <input type="number" min={1} max={totalPages} value={start} onChange={(e) => setStart(clamp(Number(e.target.value) || 1))} className="w-16 rounded border border-surface-hover bg-surface px-2 py-1 text-center" />
            <span>—</span>
            <label>终止</label>
            <input type="number" min={1} max={totalPages} value={end} onChange={(e) => setEnd(clamp(Number(e.target.value) || 1))} className="w-16 rounded border border-surface-hover bg-surface px-2 py-1 text-center" />
          </div>
        )}
        <p className="mt-3 text-[11px] text-text-secondary/60">本次将翻译 {count} 个段落。</p>
        <div className="mt-4 flex justify-end gap-2">
          <button onClick={onClose} className="rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover">取消</button>
          <button
            onClick={() => { onStart(range[0], range[1]); onClose(); }}
            disabled={count === 0}
            className="rounded bg-primary px-3 py-1.5 text-xs text-white disabled:opacity-40"
          >
            开始翻译
          </button>
        </div>
      </div>
    </Modal>
  );
}
