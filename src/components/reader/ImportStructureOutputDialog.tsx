import { useState } from 'react';
import { X, Upload, Loader2 } from 'lucide-react';
import { paperLayoutImportOutput, paperLayoutSummary } from '@/lib/tauri';
import { useDialog } from '@/hooks/useDialog';
import { Modal } from '@/components/ui/Modal';

interface Props {
  isOpen: boolean;
  onClose: () => void;
  paperId: string;
  onImported: () => void;
}

export function ImportStructureOutputDialog({ isOpen, onClose, paperId, onImported }: Props) {
  const { confirm } = useDialog();
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  if (!isOpen) return null;

  const run = async () => {
    setError(null); setMessage(null);
    let payload: unknown;
    const cleaned = text.trim().replace(/^```(?:json)?\s*/i, '').replace(/\s*```$/, '');
    try { payload = JSON.parse(cleaned); } catch { setError('JSON 格式无效'); return; }
    const summary = await paperLayoutSummary(paperId).catch(() => null);
    const existing = new Set(summary?.pages.map((p) => p.page) ?? []);
    const inputPages = new Set<number>();
    const collect = (v: unknown) => {
      if (Array.isArray(v)) { v.forEach(collect); return; }
      if (v && typeof v === 'object') {
        const record = v as Record<string, unknown>;
        if (typeof record.page === 'number') inputPages.add(record.page);
        if (Array.isArray(record.pages)) record.pages.forEach(collect);
      }
    };
    collect(payload);
    const overlap = [...inputPages].filter((p) => existing.has(p));
    let overwrite = false;
    if (overlap.length > 0) {
      overwrite = await confirm(
        `第 ${overlap.join(', ')} 页已有 AI 版式结果，是否覆盖？取消将只导入缺失页。`,
        '导入识别结果',
      );
    }
    setBusy(true);
    try {
      const result = await paperLayoutImportOutput(paperId, payload, overwrite);
      setMessage(`已导入 ${result.imported.length} 页${result.skipped.length ? `，跳过 ${result.skipped.join(', ')} 页` : ''}`);
      if (result.errors.length) setError(result.errors.join('\n'));
      onImported();
    } catch (e) {
      setError(String(e).replace(/^Error:\s*/, ''));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal onClose={onClose} backdropClassName="bg-black/40">
      <div className="flex max-h-[80vh] w-full max-w-lg flex-col rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
        <div className="mb-3 flex items-center justify-between">
          <div className="text-sm font-medium text-text-primary">导入识别结果</div>
          <button onClick={onClose} className="p-1 text-text-secondary hover:text-text-primary"><X size={16} /></button>
        </div>
        <p className="mb-2 text-[11px] leading-relaxed text-text-secondary/60">
          粘贴外部模型返回的 AI 标注 JSON。支持单页、页面数组或完整 pages 结果；导入后会在本地用 source lines 重新 reconcile。
        </p>
        <textarea
          value={text}
          onChange={(e) => { setText(e.target.value); setError(null); setMessage(null); }}
          placeholder={'{"page":1,"frontmatter":{},"blocks":[]}'}
          className="min-h-[260px] flex-1 resize-none rounded border border-surface-hover bg-surface p-2 font-mono text-[10px] text-text-primary"
        />
        <button onClick={() => void run()} disabled={busy || !text.trim()} className="mt-3 inline-flex w-full items-center justify-center gap-1.5 rounded bg-emerald-500/15 px-3 py-2 text-xs font-medium text-emerald-400 disabled:opacity-50">
          {busy ? <Loader2 size={13} className="animate-spin" /> : <Upload size={13} />}
          {busy ? '导入中…' : '导入并刷新结构'}
        </button>
        {message && <div className="mt-2 text-[10px] text-emerald-400">{message}</div>}
        {error && <pre className="mt-2 max-h-32 overflow-y-auto whitespace-pre-wrap text-[10px] text-red-400">{error}</pre>}
      </div>
    </Modal>
  );
}
