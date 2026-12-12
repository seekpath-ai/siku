import { useState } from 'react';
import { AlertCircle, Check, ChevronDown, ChevronUp, Copy, RefreshCw, WifiOff, X } from 'lucide-react';
import {
  describeApiError,
  diagnosticText,
  type ApiErrorInfo,
} from '@/lib/syncErrors';

interface Props {
  error: ApiErrorInfo;
  /** Override the kind-based title (e.g. "无法获取设备列表"). */
  title?: string;
  /** Extra context, e.g. "下面显示的是上次成功获取的列表". */
  hint?: string;
  onRetry?: () => void;
  retryLabel?: string;
  onDismiss?: () => void;
  className?: string;
}

const TONE_CLASSES = {
  offline: 'border-surface-hover bg-surface',
  warning: 'border-amber-400/30 bg-amber-400/10',
  error: 'border-red-400/30 bg-red-400/10',
} as const;

const ICON_CLASSES = {
  offline: 'text-text-secondary/70',
  warning: 'text-amber-400',
  error: 'text-red-400',
} as const;

/** Inline, actionable sync/account failure notice.
 *
 *  Primary text is friendly and action-oriented; the raw error (relay URL,
 *  response body, reqwest chain) lives behind "详情" and can be copied for
 *  support. Offline failures use a neutral tone by design — they are expected
 *  and self-healing, not something the user must fix. */
export function ErrorNotice({
  error,
  title,
  hint,
  onRetry,
  retryLabel = '重试',
  onDismiss,
  className = '',
}: Props) {
  const [open, setOpen] = useState(false);
  const [copied, setCopied] = useState(false);
  const copy = describeApiError(error);
  const Icon = copy.tone === 'offline' ? WifiOff : AlertCircle;

  const handleCopy = () => {
    if (!navigator.clipboard) return;
    navigator.clipboard
      .writeText(diagnosticText(error))
      .then(() => {
        setCopied(true);
        window.setTimeout(() => setCopied(false), 1500);
      })
      .catch(() => {});
  };

  return (
    <div
      role="alert"
      className={`flex items-start gap-2 rounded-lg border px-3 py-2 text-xs ${TONE_CLASSES[copy.tone]} ${className}`}
    >
      <Icon size={13} className={`mt-0.5 shrink-0 ${ICON_CLASSES[copy.tone]}`} />
      <div className="min-w-0 flex-1">
        <div className="font-medium text-text-primary">{title ?? copy.title}</div>
        <div className="mt-0.5 text-text-secondary/80">{copy.description}</div>
        {hint && <div className="mt-0.5 text-[11px] text-text-secondary/50">{hint}</div>}
        {open && (
          <div className="mt-1.5 space-y-1">
            <pre className="max-h-32 overflow-auto whitespace-pre-wrap break-all rounded bg-background/60 p-2 font-mono text-[10px] leading-relaxed text-text-secondary/80">
              {diagnosticText(error)}
            </pre>
            <button
              onClick={handleCopy}
              className="inline-flex items-center gap-1 text-[10px] text-text-secondary hover:text-primary transition-colors"
            >
              {copied ? <Check size={10} /> : <Copy size={10} />}
              {copied ? '已复制' : '复制诊断信息'}
            </button>
          </div>
        )}
      </div>
      <div className="flex shrink-0 items-center gap-1">
        {onRetry && (
          <button
            onClick={onRetry}
            className="inline-flex items-center gap-1 rounded border border-surface-hover px-1.5 py-0.5 text-[10px] text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
          >
            <RefreshCw size={10} />
            {retryLabel}
          </button>
        )}
        <button
          onClick={() => setOpen((v) => !v)}
          className="inline-flex items-center gap-0.5 rounded border border-surface-hover px-1.5 py-0.5 text-[10px] text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
        >
          {open ? <ChevronUp size={10} /> : <ChevronDown size={10} />}
          详情
        </button>
        {onDismiss && (
          <button
            onClick={onDismiss}
            title="关闭"
            className="rounded p-0.5 text-text-secondary/60 hover:bg-surface-hover hover:text-text-primary transition-colors"
          >
            <X size={11} />
          </button>
        )}
      </div>
    </div>
  );
}
