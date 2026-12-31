import { useEffect, useState } from 'react';
import { Modal } from '@/components/ui/Modal';

export type PaperExportMode = 'original' | 'bilingual' | 'translated';

interface Props {
  isOpen: boolean;
  format: 'md' | 'zip' | 'html' | null;
  hasTranslations: boolean;
  initialMode: PaperExportMode;
  onClose: () => void;
  onConfirm: (mode: PaperExportMode) => void;
}

const FORMAT_LABEL = { md: 'Markdown', zip: 'ZIP', html: 'HTML' } as const;

export function PaperExportModeDialog({ isOpen, format, hasTranslations, initialMode, onClose, onConfirm }: Props) {
  const [selectedMode, setSelectedMode] = useState<PaperExportMode>(initialMode);

  useEffect(() => {
    if (isOpen) setSelectedMode(initialMode);
  }, [isOpen, initialMode]);

  if (!isOpen || !format) return null;
  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="w-full max-w-md rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 text-sm font-medium text-text-primary">导出 {FORMAT_LABEL[format]}</div>
        <p className="mb-3 text-[11px] leading-relaxed text-text-secondary/70">
          选择导出内容版本。未翻译的块会自动回退到原文；图片、表格和公式不会替换成纯文本译文。
        </p>
        <div className="space-y-2">
          {([
            ['original', '原文', '导出 AI 版式识别出的 Markdown 原文'],
            ['bilingual', '双语', '每个块先原文，再附译文'],
            ['translated', '译文', '有译文时替换正文，未翻译块保留原文'],
          ] as const).map(([mode, label, desc]) => (
            <button
              key={mode}
              onClick={() => setSelectedMode(mode)}
              className={`w-full rounded border px-3 py-2 text-left transition-colors ${
                selectedMode === mode ? 'border-primary/50 bg-primary/5' : 'border-surface-hover hover:bg-surface-hover/40'
              }`}
            >
              <div className="text-xs text-text-primary">{label}</div>
              <div className="mt-0.5 text-[10px] text-text-secondary/60">{desc}</div>
            </button>
          ))}
        </div>
        {!hasTranslations && (
          <div className="mt-3 rounded bg-amber-400/10 px-2 py-1.5 text-[10px] text-amber-400/90">
            当前没有已生成的 Markdown 译文；双语/译文模式会全部回退为原文。
          </div>
        )}
        <div className="mt-4 flex justify-end gap-2">
          <button onClick={onClose} className="rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover">
            取消
          </button>
          <button
            onClick={() => onConfirm(selectedMode)}
            className="rounded bg-primary px-3 py-1.5 text-xs text-primary-foreground hover:bg-primary-hover"
          >
            开始导出
          </button>
        </div>
      </div>
    </Modal>
  );
}
