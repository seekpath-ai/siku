import { useEffect, useState } from 'react';
import { X, Languages } from 'lucide-react';
import { Modal } from '@/components/ui/Modal';

export type TranslationScope = 'current' | 'body' | 'all' | 'sections';

interface Props {
  isOpen: boolean;
  onClose: () => void;
  currentPage: number;
  sections?: { id: string; label: string; level: number; page: number }[];
  countFor: (scope: TranslationScope, skipReferences: boolean, skipAppendix: boolean, selectedSections?: string[]) => number;
  initialScope?: TranslationScope;
  initialConcurrency?: number;
  onStart: (scope: TranslationScope, skipReferences: boolean, skipAppendix: boolean, selectedSections: string[], concurrency: number) => void;
}

export function TranslateScopeDialog({ isOpen, onClose, currentPage, sections = [], countFor, initialScope = 'body', initialConcurrency = 2, onStart }: Props) {
  const [scope, setScope] = useState<TranslationScope>(initialScope);
  const [concurrency, setConcurrency] = useState(initialConcurrency);
  const [skipReferences, setSkipReferences] = useState(true);
  const [skipAppendix, setSkipAppendix] = useState(true);
  const [selectedSections, setSelectedSections] = useState<string[]>([]);

  useEffect(() => {
    if (isOpen) setSelectedSections(sections.map((s) => s.id));
  }, [isOpen, sections]);

  if (!isOpen) return null;

  const count = countFor(scope, skipReferences, skipAppendix, selectedSections);
  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="w-full max-w-lg rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 flex items-center justify-between">
          <div className="flex items-center gap-1.5 text-sm font-medium text-text-primary"><Languages size={14} />翻译范围</div>
          <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary"><X size={15} /></button>
        </div>
        <div className="space-y-1.5">
          {([
            ['current', `当前页（第 ${currentPage} 页）`],
            ['body', '正文（跳过参考文献、附录）'],
            ['all', '全部可翻译内容'],
            ['sections', '按目录章节选择'],
          ] as const).map(([id, label]) => (
            <label key={id} className={`flex cursor-pointer items-center gap-2 rounded border px-2.5 py-2 text-xs ${scope === id ? 'border-primary/40 bg-primary/5 text-text-primary' : 'border-surface-hover text-text-secondary hover:bg-surface-hover'}`}>
              <input type="radio" checked={scope === id} onChange={() => setScope(id)} />
              <span className="flex-1">{label}</span>
              <span className="text-[10px] text-text-secondary/50">{countFor(id, skipReferences, skipAppendix, selectedSections)}</span>
            </label>
          ))}
        </div>
        {scope === 'sections' && (
          <div className="mt-3 rounded border border-surface-hover bg-surface/50">
            <div className="flex items-center justify-between border-b border-surface-hover/60 px-2 py-1 text-[10px] text-text-secondary/60">
              <span>{sections.length} 个章节</span>
              <span className="flex gap-2">
                <button onClick={() => setSelectedSections(sections.map((s) => s.id))} className="hover:text-primary">全选</button>
                <button onClick={() => setSelectedSections([])} className="hover:text-primary">清空</button>
              </span>
            </div>
            <div className="max-h-40 overflow-y-auto p-1.5">
              {sections.length === 0 && <div className="px-2 py-2 text-[10px] text-text-secondary/50">当前没有可用章节标题。</div>}
              {sections.map((section) => (
                <label key={section.id} className="flex items-center gap-2 rounded px-2 py-1 text-[11px] hover:bg-surface-hover" style={{ paddingLeft: `${8 + (section.level - 1) * 12}px` }}>
                  <input
                    type="checkbox"
                    checked={selectedSections.includes(section.id)}
                    onChange={(e) => setSelectedSections((prev) => e.target.checked ? [...prev, section.id] : prev.filter((id) => id !== section.id))}
                  />
                  <span className="truncate">{section.label}</span>
                  <span className="ml-auto text-[9px] text-text-secondary/40">p{section.page}</span>
                </label>
              ))}
            </div>
          </div>
        )}
        {scope !== 'body' && (
          <div className="mt-3 space-y-1.5 rounded bg-surface p-2 text-[11px] text-text-secondary">
            <label className="flex items-center gap-2"><input type="checkbox" checked={skipReferences} onChange={(e) => setSkipReferences(e.target.checked)} />跳过参考文献</label>
            <label className="flex items-center gap-2"><input type="checkbox" checked={skipAppendix} onChange={(e) => setSkipAppendix(e.target.checked)} />跳过附录</label>
          </div>
        )}
        <div className="mt-3 flex items-center gap-2 rounded bg-surface p-2 text-[11px] text-text-secondary">
          <label htmlFor="translation-concurrency">并发数</label>
          <input
            id="translation-concurrency"
            type="number"
            min={1}
            max={50}
            value={concurrency}
            onChange={(e) => setConcurrency(Math.max(1, Math.min(50, Number(e.target.value) || 1)))}
            className="w-14 rounded border border-surface-hover bg-background px-2 py-1 text-center text-text-primary"
          />
          <span className="text-text-secondary/50">1–50，越高越容易触发接口限流</span>
        </div>
        <p className="mt-3 text-[11px] text-text-secondary/60">
          本次将翻译 {count} 个条目。图表只翻译 caption，公式不翻译。
        </p>
        <div className="mt-4 flex justify-end gap-2">
          <button onClick={onClose} className="rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover">取消</button>
          <button
            onClick={() => { onStart(scope, skipReferences, skipAppendix, selectedSections, concurrency); onClose(); }}
            disabled={count === 0}
            className="rounded bg-primary px-3 py-1.5 text-xs text-primary-foreground disabled:opacity-40"
          >
            开始翻译
          </button>
        </div>
      </div>
    </Modal>
  );
}
