import type { ReactNode } from 'react';
import { X, Minus, Plus } from 'lucide-react';
import {
  useNotesSettingsStore,
  FONT_SIZE_MIN,
  FONT_SIZE_MAX,
  type NotesDefaultMode,
} from '@/stores/notesSettingsStore';
import { Modal } from '@/components/ui/Modal';

interface Props {
  onClose: () => void;
}

/** Small iOS-style toggle used by the editor settings rows. */
function Toggle({ checked, onChange }: { checked: boolean; onChange: (v: boolean) => void }) {
  return (
    <button
      role="switch"
      aria-checked={checked}
      onClick={() => onChange(!checked)}
      className={`relative w-8 h-[18px] rounded-full transition-colors shrink-0 ${
        checked ? 'bg-primary' : 'bg-surface-hover'
      }`}
    >
      <span
        className={`absolute top-[2px] w-[14px] h-[14px] rounded-full transition-all ${checked ? 'bg-primary-foreground' : 'bg-white'} ${
          checked ? 'left-[16px]' : 'left-[2px]'
        }`}
      />
    </button>
  );
}

function SettingRow({ label, desc, children }: { label: string; desc: string; children: ReactNode }) {
  return (
    <div className="flex items-center justify-between gap-6 py-3 border-b border-surface-hover/60 last:border-0">
      <div className="min-w-0">
        <div className="text-[13px] text-text-primary">{label}</div>
        <div className="text-[11px] text-text-secondary/70 mt-0.5 leading-relaxed">{desc}</div>
      </div>
      <div className="shrink-0 flex items-center">{children}</div>
    </div>
  );
}

const DEFAULT_MODE_OPTIONS: { value: NotesDefaultMode; label: string }[] = [
  { value: 'edit', label: '编辑' },
  { value: 'source', label: '源码' },
  { value: 'reading', label: '阅读' },
];

/** 「编辑器」分区：默认打开模式 / 代码块折行 / 严格换行 / 字号。 */
function EditorSettings() {
  const { defaultMode, codeBlockWrap, strictLineBreaks, editorFontSize, editorLineWrap, set } = useNotesSettingsStore();
  return (
    <div>
      <h2 className="text-sm font-semibold text-text-primary mb-1">编辑器</h2>
      <p className="text-xs text-text-secondary/70 mb-2">编辑与显示行为（仅本设备，不随同步）。</p>
      <SettingRow
        label="默认打开模式"
        desc="打开已有笔记时的默认视图；手动切换过的笔记仍记住自己的选择。新建笔记始终以编辑模式打开。"
      >
        <div className="flex rounded-md border border-surface-hover overflow-hidden">
          {DEFAULT_MODE_OPTIONS.map((o) => (
            <button
              key={o.value}
              onClick={() => set({ defaultMode: o.value })}
              className={`px-2.5 py-1 text-[12px] transition-colors ${
                defaultMode === o.value
                  ? 'bg-primary/15 text-primary'
                  : 'text-text-secondary hover:text-text-primary hover:bg-surface-hover'
              }`}
            >
              {o.label}
            </button>
          ))}
        </div>
      </SettingRow>
      <SettingRow
        label="代码块自动折行"
        desc="阅读视图与对话气泡中的代码块默认折行；每个代码块上的折行按钮仍可单独覆盖。"
      >
        <Toggle checked={codeBlockWrap} onChange={(v) => set({ codeBlockWrap: v })} />
      </SettingRow>
      <SettingRow
        label="严格换行"
        desc="开启后阅读视图中单个回车即换行；关闭后遵循标准 Markdown，单回车合并为空格。"
      >
        <Toggle checked={strictLineBreaks} onChange={(v) => set({ strictLineBreaks: v })} />
      </SettingRow>
      <SettingRow
        label="编辑器软换行"
        desc="开启后长行在编辑区内折行显示；关闭后横向滚动，视觉行与源文行一一对应——做列选择（Alt+拖选）时建议关闭。"
      >
        <Toggle checked={editorLineWrap} onChange={(v) => set({ editorLineWrap: v })} />
      </SettingRow>
      <SettingRow label="编辑器字号" desc="编辑视图与阅读视图正文的字号（12–24px）。">
        <div className="flex items-center gap-1.5">
          <button
            onClick={() => set({ editorFontSize: editorFontSize - 1 })}
            disabled={editorFontSize <= FONT_SIZE_MIN}
            className="p-1 rounded border border-surface-hover text-text-secondary hover:text-text-primary disabled:opacity-30"
            aria-label="减小字号"
          >
            <Minus size={12} />
          </button>
          <span className="w-10 text-center text-[12px] text-text-primary tabular-nums">{editorFontSize}px</span>
          <button
            onClick={() => set({ editorFontSize: editorFontSize + 1 })}
            disabled={editorFontSize >= FONT_SIZE_MAX}
            className="p-1 rounded border border-surface-hover text-text-secondary hover:text-text-primary disabled:opacity-30"
            aria-label="增大字号"
          >
            <Plus size={12} />
          </button>
        </div>
      </SettingRow>
    </div>
  );
}

/** 笔记设置：目前只提供编辑器相关选项。 */
export function NotesSettingsModal({ onClose }: Props) {
  return (
    <Modal
      onClose={onClose}
      backdropClassName="bg-black/50 backdrop-blur-sm"
      className="w-[560px] max-w-[92vw] max-h-[82vh] flex flex-col bg-surface border border-surface-hover rounded-xl shadow-2xl overflow-hidden"
    >
      <div className="flex items-center justify-between px-4 py-2.5 border-b border-surface-hover shrink-0">
        <span className="text-sm font-medium text-text-primary">笔记设置</span>
        <button
          onClick={onClose}
          className="p-1 rounded text-text-secondary/60 hover:text-text-primary hover:bg-surface-hover transition-colors"
          aria-label="关闭设置"
        >
          <X size={14} />
        </button>
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto p-5">
        <EditorSettings />
      </div>
    </Modal>
  );
}
