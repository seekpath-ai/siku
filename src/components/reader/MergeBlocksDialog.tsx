import { Loader2, Layers, X } from 'lucide-react';
import { Modal } from '@/components/ui/Modal';
import type { PaperLayoutBlock } from '@/lib/tauri';

interface Props {
  isOpen: boolean;
  blocks: PaperLayoutBlock[];
  busy?: boolean;
  error?: string | null;
  onClose: () => void;
  onConfirm: () => void;
}

export function MergeBlocksDialog({ isOpen, blocks, busy, error, onClose, onConfirm }: Props) {
  if (!isOpen) return null;
  const [a, b] = blocks;
  if (!a || !b) return null;
  const crossPage = a.page !== b.page;
  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="w-full max-w-lg rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 flex items-center justify-between">
          <div className="flex items-center gap-1.5 text-sm font-medium text-text-primary">
            <Layers size={14} />合并 Markdown 块
          </div>
          <button onClick={onClose} disabled={busy} className="p-1 text-text-secondary hover:text-text-primary disabled:opacity-40"><X size={15} /></button>
        </div>
        <p className="mb-3 text-[11px] leading-relaxed text-text-secondary/70">
          只合并两个 paragraph。后一个块 B 成为合并后的 Markdown 块；A 会隐藏，但可以“取消合并”恢复。
        </p>
        <div className="space-y-2">
          {blocks.map((block, i) => (
            <div key={block.id} className="rounded border border-surface-hover bg-surface/50 px-2.5 py-2">
              <div className="flex items-center justify-between gap-2 text-[10px] text-text-secondary/60">
                <span>{i === 0 ? 'A' : 'B'} · 第 {block.page} 页</span>
                <span className="font-mono">{block.id}</span>
              </div>
              <div className="mt-1 line-clamp-2 text-[11px] text-text-secondary/90">{block.source_text}</div>
            </div>
          ))}
        </div>
        <div className="mt-3 space-y-1 rounded bg-surface px-2.5 py-2 text-[10px] leading-relaxed text-text-secondary/65">
          <div>合并到后一个块 B。</div>
          <div>中间的 Figure/Table/Caption 保持原位，不会移动。</div>
          {crossPage && <div className="text-amber-400/90">跨页合并：合并块显示在 B 所在页；点击 A 的 PDF 区域会定位到 B。</div>}
        </div>
        {error && <div className="mt-2 text-[11px] text-red-400">{error}</div>}
        <div className="mt-4 flex justify-end gap-2">
          <button onClick={onClose} disabled={busy} className="rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover disabled:opacity-40">取消</button>
          <button onClick={onConfirm} disabled={busy} className="inline-flex items-center gap-1.5 rounded bg-primary px-3 py-1.5 text-xs text-primary-foreground disabled:opacity-40">
            {busy ? <Loader2 size={12} className="animate-spin" /> : <Layers size={12} />}
            {busy ? '合并中…' : '合并'}
          </button>
        </div>
      </div>
    </Modal>
  );
}
