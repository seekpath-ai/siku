import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Languages, Loader2, RefreshCw, Sparkles, ListTree, X, Layers } from 'lucide-react';
import { convertFileSrc } from '@tauri-apps/api/core';
import { WikiMarkdown } from '@/components/notes/WikiMarkdown';
import type { PaperLayout, PaperLayoutBlock } from '@/lib/tauri';
import type { CompareDisplayMode } from '@/components/reader/ComparePanel';
import { paperGetLayoutSource } from '@/lib/tauri';

interface Props {
  paperId?: string;
  layout: PaperLayout | null;
  generating: boolean;
  loading?: boolean;
  error: string | null;
  onGenerate: () => void;
  onRetryPage?: (page: number) => void;
  onRetryAllFailed?: (pages: number[]) => void;
  pageGenerating?: Record<number, boolean>;
  queuedPages?: number[];
  onCancel?: () => void;
  cancelling?: boolean;
  progress?: { done: number; total: number } | null;
  onShowRun: () => void;
  activeBlockId: string | null;
  displayMode?: CompareDisplayMode;
  translations?: Record<string, string>;
  translationErrors?: Record<string, string>;
  onRetryBlock?: (block: PaperLayoutBlock) => void;
  onTranslateBlock?: (block: PaperLayoutBlock, force: boolean) => void;
  onTranslateTitle?: (force: boolean) => void;
  blockTranslating?: Record<string, boolean>;
  titleTranslating?: boolean;
  onBlockClick: (block: PaperLayoutBlock, pageWidth: number, pageHeight: number) => void;
  onFieldClick?: (field: string, bbox: [number, number, number, number] | null, page: number, width: number, height: number) => void;
  immersive?: boolean;
  readingWidth?: 'standard' | 'wide' | 'full';
  tocOpen?: boolean;
  tocPinned?: boolean;
  onCloseToc?: () => void;
  regionTargetId?: string | null;
  onUpdateBlock?: (page: number, block: PaperLayoutBlock, patch: { markdown?: string; source_text?: string; parts?: [number, number, number, number][]; bbox?: [number, number, number, number] }) => Promise<void>;
  onSaveBlockImage?: (page: number, block: PaperLayoutBlock, bytes: number[], ext: string) => Promise<void>;
  onStartRegion?: (page: number, block: PaperLayoutBlock, partIndex?: number) => void;
  selectedBlockIds?: string[];
  onToggleBlockSelection?: (blockId: string) => void;
  onMergeSelected?: () => void;
  onClearSelection?: () => void;
  onUnmergeBlock?: (block: PaperLayoutBlock) => void;
  onSplitFlow?: (block: PaperLayoutBlock) => void;
  onSplitBlock?: (page: number, block: PaperLayoutBlock, splitBeforeSourceId: string) => Promise<void> | void;
  onPreviewLine?: (page: number, bbox: [number, number, number, number] | null) => void;
  onUndoSplit?: (page: number, block: PaperLayoutBlock) => Promise<void> | void;
  onReprocessIndex?: () => void;
}

function fmText(fm: PaperLayout['frontmatter'], key: string): string {
  return fm[key]?.raw ?? '';
}

const NO_TRANSLATE = new Set(['code', 'formula', 'metadata', 'page-header', 'page-footer']);

function listMarkdown(text: string): string {
  const items: string[] = [];
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    if (!line) continue;
    const marker = /^([-*•–]|\d+[.)])\s+/.test(line);
    const content = line.replace(/^([-*•–]|\d+[.)])\s+/, '').trim();
    if (marker || items.length === 0) items.push(content);
    else items[items.length - 1] += ` ${content}`;
  }
  return items.filter(Boolean).map((item) => `- ${item}`).join('\n');
}

function translatedMarkdown(block: PaperLayoutBlock, text: string): string {
  switch (block.type) {
    case 'heading':
      return `${'#'.repeat(block.level ?? 1)} ${text}`;
    case 'list':
      return listMarkdown(text);
    case 'abstract':
      // The Rust reconciler strips the auto heading when a separate Abstract
      // heading block exists; mirror that here so translation doesn't add it back.
      return block.markdown.startsWith('## Abstract') ? `## Abstract\n\n${text}` : text;
    case 'caption':
      return `*${text}*`;
    default:
      return text;
  }
}

/** Right-side position for the floating split dialog. Compute it before the
 * dialog mounts so the first paint is already in place (otherwise the dialog
 * paints at its 80,80 default for one frame, then jumps to the right). */
function splitDialogPosition() {
  return {
    x: Math.max(8, Math.min(window.innerWidth - 460, window.innerWidth - 440 - 16)),
    y: Math.max(8, Math.min(window.innerHeight - 420, 96)),
  };
}

export function LayoutComparePanel({
  paperId,
  layout,
  generating,
  loading,
  error,
  onGenerate,
  onRetryPage,
  onRetryAllFailed,
  pageGenerating = {},
  queuedPages = [],
  onCancel,
  cancelling,
  progress,
  onShowRun,
  activeBlockId,
  displayMode = 'orig',
  translations = {},
  translationErrors = {},
  onRetryBlock,
  onTranslateBlock,
  onTranslateTitle,
  blockTranslating = {},
  titleTranslating = false,
  onBlockClick,
  onFieldClick,
  immersive = false,
  readingWidth = 'standard',
  tocOpen = false,
  tocPinned = false,
  onCloseToc,
  regionTargetId,
  onUpdateBlock,
  onSaveBlockImage,
  onStartRegion,
  selectedBlockIds = [],
  onToggleBlockSelection,
  onMergeSelected,
  onClearSelection,
  onUnmergeBlock,
  onSplitFlow,
  onSplitBlock,
  onPreviewLine,
  onUndoSplit,
  onReprocessIndex,
}: Props) {
  const containerRef = useRef<HTMLDivElement>(null);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draft, setDraft] = useState('');
  const [savingEdit, setSavingEdit] = useState(false);
  const [activeHeading, setActiveHeading] = useState<string | null>(null);
  const [splitTarget, setSplitTarget] = useState<{ page: number; block: PaperLayoutBlock } | null>(null);
  const [splitSourceId, setSplitSourceId] = useState('');
  const [lineText, setLineText] = useState<Map<string, string>>(new Map());
  const [lineBox, setLineBox] = useState<Map<string, [number, number, number, number]>>(new Map());
  const [splitPos, setSplitPos] = useState(splitDialogPosition);
  const splitDrag = useRef<{ dx: number; dy: number } | null>(null);

  useEffect(() => {
    if (!splitTarget || !paperId) { setLineText(new Map()); return; }
    let cancelled = false;
    void paperGetLayoutSource(paperId).then((pages) => {
      if (cancelled) return;
      const pg = pages.find((p) => p.page === splitTarget.page);
      const map = new Map<string, string>();
      const boxes = new Map<string, [number, number, number, number]>();
      pg?.lines.forEach((line, index) => {
        const id = `p${splitTarget.page}-l${index + 1}`;
        map.set(id, line.text);
        boxes.set(id, line.bbox);
      });
      setLineText(map);
      setLineBox(boxes);
    }).catch(() => { if (!cancelled) setLineText(new Map()); });
    return () => { cancelled = true; };
  }, [paperId, splitTarget]);

  useEffect(() => {
    if (!splitTarget || !splitSourceId || !onPreviewLine) return;
    onPreviewLine(splitTarget.page, lineBox.get(splitSourceId) ?? null);
  }, [lineBox, onPreviewLine, splitSourceId, splitTarget]);

  const closeSplit = useCallback(() => {
    setSplitTarget(null);
    onPreviewLine?.(0, null);
  }, [onPreviewLine]);

  useEffect(() => {
    if (!splitTarget) return;
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') closeSplit(); };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [closeSplit, splitTarget]);

  const headings = useMemo(() => {
    if (!layout) return [] as { id: string; label: string; level: number; page: number }[];
    return layout.pages.flatMap((page) =>
      page.blocks
        .filter((b) => b.type === 'heading' && b.visible && (b.source_text || b.markdown))
        .map((b) => ({
          id: b.id,
          label: (b.source_text || b.markdown.replace(/^#+\s*/, '')).trim(),
          level: Math.max(1, Math.min(3, b.level ?? 1)),
          page: page.page,
        })),
    );
  }, [layout]);

  useEffect(() => {
    const container = containerRef.current;
    if (!container || !tocOpen || headings.length === 0) return;
    const onScroll = () => {
      const top = container.getBoundingClientRect().top;
      let current = headings[0]?.id ?? null;
      for (const h of headings) {
        const el = container.querySelector<HTMLElement>(`[data-layout-block="${CSS.escape(h.id)}"]`);
        if (el && el.getBoundingClientRect().top - top <= 96) current = h.id;
      }
      setActiveHeading((prev) => (prev === current ? prev : current));
    };
    onScroll();
    container.addEventListener('scroll', onScroll, { passive: true });
    return () => container.removeEventListener('scroll', onScroll);
  }, [tocOpen, headings]);

  const scrollToHeading = (id: string) => {
    const container = containerRef.current;
    if (!container) return;
    const el = container.querySelector<HTMLElement>(`[data-layout-block="${CSS.escape(id)}"]`);
    if (!el) return;
    const cr = container.getBoundingClientRect();
    const er = el.getBoundingClientRect();
    container.scrollTo({ top: container.scrollTop + er.top - cr.top - 20, behavior: 'smooth' });
    setActiveHeading(id);
  };
  const pages = useMemo(() => {
    const m = new Map<number, { width: number; height: number }>();
    layout?.pages.forEach((p) => m.set(p.page, { width: p.width, height: p.height }));
    return m;
  }, [layout]);

  useEffect(() => {
    if (!activeBlockId || !containerRef.current) return;
    const container = containerRef.current;
    const el = container.querySelector<HTMLElement>(
      `[data-layout-block="${CSS.escape(activeBlockId)}"]`,
    );
    if (!el) return;
    const cr = container.getBoundingClientRect();
    const er = el.getBoundingClientRect();
    // Scroll only this pane. scrollIntoView can walk up to the window and
    // hide the app title bar when generation re-activates a block.
    container.scrollTo({
      top: container.scrollTop + (er.top - cr.top) - (container.clientHeight - er.height) / 2,
      behavior: 'smooth',
    });
  }, [activeBlockId]);

  const failedPages = useMemo(
    () => (layout ? layout.pages.filter((p) => p.error).map((p) => p.page) : []),
    [layout],
  );

  if (!layout) {
    if (generating) {
      return (
        <div className="h-full flex flex-col items-center justify-center px-6 text-center gap-3">
          <Loader2 size={22} className="animate-spin text-primary/70" />
          <div className="text-sm font-medium text-text-primary">AI 版式正在后台生成</div>
          <p className="text-xs leading-relaxed text-text-secondary/70">
            {progress ? `已完成 ${progress.done}/${progress.total || '?'} 页` : '等待模型返回第一页…'}
          </p>
          {onCancel && (
            <button onClick={onCancel} className="mt-1 rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:text-red-400">
              中止生成
            </button>
          )}
        </div>
      );
    }
    return (
      <div className="h-full flex flex-col items-center justify-center px-6 text-center gap-3">
        <Sparkles size={22} className="text-primary/70" />
        <div className="text-sm font-medium text-text-primary">AI 版式</div>
        <p className="text-xs text-text-secondary/70 leading-relaxed max-w-[300px]">
          用多模态模型识别 frontmatter、段落、标题和图表，生成 PDF | Markdown 对照。首次生成可能需要几分钟。
        </p>
        <div className="mt-1 flex items-center gap-2">
          <button
            onClick={onGenerate}
            disabled={generating || loading}
            className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg bg-primary text-primary-foreground text-xs font-medium disabled:opacity-50"
          >
            {generating || loading ? <Loader2 size={13} className="animate-spin" /> : <Sparkles size={13} />}
            {loading
              ? '读取缓存…'
              : generating
                ? (progress ? `生成中 ${progress.done}/${progress.total || '?'}` : '生成中…')
                : '开始生成 AI 版式'}
          </button>
          {generating && onCancel && (
            <button
              onClick={onCancel}
              disabled={cancelling}
              className="px-3 py-2 rounded-lg border border-surface-hover text-xs text-text-secondary disabled:opacity-50"
            >
              {cancelling ? '中止中…' : '中止'}
            </button>
          )}
          {(generating || error) && (
            <button
              onClick={onShowRun}
              className="px-3 py-2 rounded-lg border border-surface-hover text-xs text-text-secondary hover:text-primary"
            >
              运行详情
            </button>
          )}
        </div>
        {error && <div className="text-[11px] text-red-400 max-w-[320px]">{error}</div>}
        {loading && <div className="text-[11px] text-text-secondary/60">正在读取本地缓存，不会调用模型。</div>}
        {generating && <div className="text-[11px] text-text-secondary/60">逐页请求模型，页面多时需要等待。</div>}
      </div>
    );
  }

  const title = fmText(layout.frontmatter, 'title');
  const authors = layout.frontmatter.authors?.values?.length
    ? layout.frontmatter.authors.values.join(', ')
    : fmText(layout.frontmatter, 'authors');
  const venue = fmText(layout.frontmatter, 'venue');
  const doi = fmText(layout.frontmatter, 'doi');
  const keywords = layout.frontmatter.keywords?.values?.length
    ? layout.frontmatter.keywords.values.join(', ')
    : fmText(layout.frontmatter, 'keywords');
  const translatedTitle = translations['__title__'];
  const titleText = translatedTitle && displayMode !== 'orig' ? translatedTitle : title;

  return (
    <div className="relative flex h-full min-h-0">
      {immersive && tocOpen && tocPinned && headings.length > 0 && (
        <aside className="flex w-[220px] shrink-0 flex-col border-r border-surface-hover bg-sidebar/50">
          <div className="flex items-center justify-between border-b border-surface-hover/60 px-3 py-2">
            <span className="flex items-center gap-1.5 text-[11px] text-text-secondary"><ListTree size={12} />目录</span>
            {onCloseToc && <button onClick={onCloseToc} className="text-text-secondary/50 hover:text-text-primary" title="关闭目录"><X size={12} /></button>}
          </div>
          <div className="min-h-0 flex-1 overflow-y-auto px-2 py-2">
            {headings.map((h) => (
              <button
                key={h.id}
                onClick={() => scrollToHeading(h.id)}
                className={`block w-full truncate rounded px-2 py-1 text-left text-[11px] transition-colors ${
                  activeHeading === h.id ? 'bg-primary/10 text-primary' : 'text-text-secondary/70 hover:bg-surface-hover hover:text-text-primary'
                }`}
                style={{ paddingLeft: `${8 + (h.level - 1) * 12}px` }}
                title={`第 ${h.page} 页 · ${h.label}`}
              >
                {h.label}
              </button>
            ))}
          </div>
        </aside>
      )}
      <div ref={containerRef} onClick={(e) => { if (e.target === e.currentTarget) onClearSelection?.(); }} className={`h-full min-w-0 flex-1 overflow-y-auto overflow-x-hidden py-6 text-text-primary ${immersive ? 'text-[15px] leading-[1.95]' : 'px-5 text-[13px] leading-7'}`} style={immersive ? {
        maxWidth: readingWidth === 'standard' ? 'min(960px, 100%)' : readingWidth === 'wide' ? 'min(1200px, 100%)' : '100%',
        margin: '0 auto',
        paddingLeft: readingWidth === 'full' ? '64px' : '32px',
        paddingRight: readingWidth === 'full' ? '64px' : '32px',
      } : undefined}>
      <div className="mb-2 rounded border border-surface-hover bg-surface/40 px-2 py-1.5 text-[10px] leading-relaxed text-text-secondary/60">
        SemanticFlow 版式更新后，旧 RAG chunk 不会自动迁移；请点击上方“重建索引”应用新的分块。
      </div>
      <div className="flex items-center justify-between gap-2 mb-4">
        <div className="text-[11px] text-text-secondary/50">
          {layout.model} · {layout.prompt_version} · {layout.pages.length} 页
          {layout.complete === false ? ' · 部分缓存' : ''}
          {generating && progress && ` · ${progress.done}/${progress.total || '?'} 已生成`}
        </div>
        <div className="flex items-center gap-3">
          <button
            onClick={onShowRun}
            className="text-[11px] text-text-secondary hover:text-primary"
          >
            运行详情
          </button>
          {onReprocessIndex && (
            <button
              onClick={onReprocessIndex}
              className="inline-flex items-center gap-1 text-[11px] text-text-secondary hover:text-primary"
              title="按 SemanticFlow 重建 RAG chunk（版式更新后需要执行）"
            >
              <RefreshCw size={11} />重建索引
            </button>
          )}
          {generating ? (
            <button
              onClick={onCancel}
              disabled={cancelling || !onCancel}
              className="inline-flex items-center gap-1 text-[11px] text-text-secondary hover:text-red-400 disabled:opacity-40"
            >
              <Loader2 size={12} className={cancelling ? 'animate-spin' : ''} />
              {cancelling ? '中止中…' : '中止'}
            </button>
          ) : layout.complete === false ? (
            <button
              onClick={onGenerate}
              className="inline-flex items-center gap-1 text-[11px] text-text-secondary hover:text-primary"
              title="从已生成页面继续"
            >
              <RefreshCw size={12} />
              继续生成
            </button>
          ) : null}
        </div>
      </div>

      {(title || authors || venue || doi || keywords) && (
        <header className="border-b border-surface-hover pb-4 mb-4">
          {title && (
            <h1
              className={`group relative text-lg font-semibold leading-snug mb-2 pr-16 ${layout.frontmatter.title?.bbox ? 'cursor-pointer hover:text-primary' : ''}`}
              onClick={() => {
                const b = layout.frontmatter.title?.bbox;
                if (b) onFieldClick?.('title', b, 1, pages.get(1)?.width ?? 0, pages.get(1)?.height ?? 0);
              }}
            >
              {titleText}
              {displayMode === 'bilingual' && translatedTitle && (
                <span className="mt-1 block text-[12px] font-normal text-text-secondary">{title}</span>
              )}
              {onTranslateTitle && (
                <button
                  onClick={(e) => { e.stopPropagation(); onTranslateTitle(!!translatedTitle); }}
                  disabled={titleTranslating}
                  className="absolute right-0 top-0 inline-flex items-center gap-1 rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] font-normal text-text-secondary opacity-0 shadow-sm transition-opacity hover:text-primary group-hover:opacity-100 focus:opacity-100 disabled:opacity-40"
                  title={translatedTitle ? '重新翻译标题' : '翻译标题'}
                >
                  {titleTranslating ? <Loader2 size={10} className="animate-spin" /> : <Languages size={10} />}
                  {titleTranslating ? '翻译中' : translatedTitle ? '重新翻译' : '翻译'}
                </button>
              )}
              {translationErrors['__title__'] && (
                <span className="mt-1 block text-[10px] font-normal text-red-400">{translationErrors['__title__']}</span>
              )}
            </h1>
          )}
          {authors && (
            <div
              className={`text-[12px] text-text-secondary ${layout.frontmatter.authors?.bbox ? 'cursor-pointer hover:text-primary' : ''}`}
              onClick={() => {
                const b = layout.frontmatter.authors?.bbox;
                if (b) onFieldClick?.('authors', b, 1, pages.get(1)?.width ?? 0, pages.get(1)?.height ?? 0);
              }}
            >
              {authors}
            </div>
          )}
          <div className="text-[11px] text-text-secondary/70 mt-1">
            {venue && <span>{venue}</span>}{venue && doi ? ' · ' : ''}{doi && <span>DOI: {doi}</span>}
          </div>
          {keywords && <div className="text-[11px] text-text-secondary/60 mt-2"><strong>Keywords:</strong> {keywords}</div>}
          {(fmText(layout.frontmatter, 'affiliations') || fmText(layout.frontmatter, 'corresponding') ||
            fmText(layout.frontmatter, 'emails') || fmText(layout.frontmatter, 'dates') ||
            fmText(layout.frontmatter, 'license') || fmText(layout.frontmatter, 'page_metadata')) && (
            <details className="mt-2 text-[11px] text-text-secondary/70">
              <summary className="cursor-pointer select-none">作者与出版信息</summary>
              <div className="mt-1 space-y-1 border-t border-surface-hover/60 pt-1.5">
                {fmText(layout.frontmatter, 'affiliations') && <p>{fmText(layout.frontmatter, 'affiliations')}</p>}
                {fmText(layout.frontmatter, 'corresponding') && <p>通讯作者：{fmText(layout.frontmatter, 'corresponding')}</p>}
                {fmText(layout.frontmatter, 'emails') && <p className="break-all">邮箱：{fmText(layout.frontmatter, 'emails')}</p>}
                {fmText(layout.frontmatter, 'dates') && <p>{fmText(layout.frontmatter, 'dates')}</p>}
                {fmText(layout.frontmatter, 'license') && <p>{fmText(layout.frontmatter, 'license')}</p>}
                {fmText(layout.frontmatter, 'page_metadata') && (
                  <p className="whitespace-pre-wrap text-text-secondary/50">{fmText(layout.frontmatter, 'page_metadata')}</p>
                )}
              </div>
            </details>
          )}
        </header>
      )}

      {failedPages.length > 0 && (
        <div className="mb-3 flex items-center justify-between rounded-lg border border-red-500/25 bg-red-500/5 px-3 py-2 text-[11px] text-text-secondary">
          <span>失败 {failedPages.length} 页{queuedPages.length > 0 ? ` · 队列 ${queuedPages.length} 页` : ''}</span>
          <button
            onClick={() => onRetryAllFailed?.(failedPages)}
            className="rounded border border-red-400/30 px-2 py-1 text-[10px] text-red-300 hover:bg-red-500/10"
          >
            重试全部失败页
          </button>
        </div>
      )}

      <div className="space-y-3">
        {layout.pages.map((page) => (
          <div key={page.page}>
            {page.error && !queuedPages.includes(page.page) ? (
              <div className="mb-3 rounded-lg border border-red-500/30 bg-red-500/5 px-3 py-2.5">
                <div className="text-[12px] font-medium text-red-400">
                  第 {page.page} 页生成失败
                  <span className="ml-2 font-mono text-[10px] opacity-70">
                    {page.error.stage}{page.error.http_status ? ` · HTTP ${page.error.http_status}` : ''}
                  </span>
                </div>
                <pre className="mt-1 max-h-28 overflow-y-auto whitespace-pre-wrap break-words text-[11px] text-red-400/80">{page.error.message}</pre>
                <button
                  onClick={() => onRetryPage?.(page.page)}
                  disabled={!!pageGenerating[page.page]}
                  className="mt-2 rounded border border-surface-hover px-2 py-1 text-[11px] text-text-secondary hover:text-primary disabled:opacity-40"
                >
                  {pageGenerating[page.page]
                    ? `第 ${page.page} 页生成中…`
                    : queuedPages.includes(page.page)
                      ? '已加入重试队列'
                      : '重试失败页'}
                </button>
              </div>
            ) : pageGenerating[page.page] && page.blocks.length === 0 ? (
              <div className="mb-3 flex items-center gap-2 rounded-lg border border-primary/30 bg-primary/5 px-3 py-2.5 text-[11px] text-primary/90">
                <Loader2 size={13} className="animate-spin" />
                正在重新生成第 {page.page} 页…
              </div>
            ) : queuedPages.includes(page.page) ? (
              <div className="mb-3 flex items-center gap-2 rounded-lg border border-amber-400/25 bg-amber-400/5 px-3 py-2.5 text-[11px] text-amber-300/90">
                <Loader2 size={13} />
                第 {page.page} 页已加入重试队列，等待当前生成完成…
              </div>
            ) : page.blocks.filter((b) => b.visible && b.markdown.trim() && b.type !== 'footnote').map((block) => {
              const selectionIndex = selectedBlockIds.indexOf(block.id);
              const markdown = block.asset
                ? block.markdown.split(block.asset).join(convertFileSrc(block.asset))
                : block.markdown;
              const active = block.id === activeBlockId;
              const isVisual = block.type === 'figure' || block.type === 'table';
              const isNote = block.type === 'table-note' || block.type === 'figure-note';
              const canTranslate = !NO_TRANSLATE.has(block.type) && block.source_text.trim().length > 0;
              const translated = canTranslate ? translations[block.id] : undefined;
              const translatedMd = translated ? translatedMarkdown(block, translated) : null;
              const error = translationErrors[block.id];
              // Non-translatable blocks (tables, figures, code, formulas) must
              // stay visible in every mode. Only translatable blocks may be
              // replaced by their translation in "译文" mode.
              const isTable = block.type === 'table';
              // Tables keep their original structure; in translated mode only
              // the translated table is shown, otherwise the original table
              // stays above the translated one (bilingual).
              const showOriginal = isTable
                ? displayMode !== 'trans' || !translatedMd
                : (isVisual || !canTranslate || displayMode !== 'trans' || !translatedMd);
              const showTranslated = canTranslate && displayMode !== 'orig' && !!translatedMd;
              return (
                <section
                  key={block.id}
                  data-layout-block={block.id}
                  className={`group relative min-w-0 max-w-full rounded-md px-2 py-1 -mx-2 cursor-pointer transition-colors ${
                    active ? 'bg-primary/15 ring-1 ring-primary/50' : 'hover:bg-surface-hover/30'
                  } ${selectionIndex >= 0 ? 'ring-2 ring-amber-400/90 bg-amber-400/5' : ''} ${regionTargetId === block.id ? 'ring-2 ring-dashed ring-amber-400/80' : ''}`}
                  onMouseDown={(e) => {
                    if ((e.ctrlKey || e.metaKey) && block.type === 'paragraph' && onToggleBlockSelection) e.preventDefault();
                  }}
                  onClick={(e) => {
                    if ((e.ctrlKey || e.metaKey) && block.type === 'paragraph' && onToggleBlockSelection) {
                      e.preventDefault();
                      e.stopPropagation();
                      onToggleBlockSelection(block.id);
                      return;
                    }
                    onBlockClick(block, page.width, page.height);
                  }}
                  title={`${block.type} · page ${page.page}`}
                >
                  {selectionIndex >= 0 && (
                    <span className="absolute -left-1 -top-1 z-20 flex h-4 w-4 items-center justify-center rounded-full bg-amber-500 text-[9px] font-bold text-black shadow">
                      {selectionIndex + 1}
                    </span>
                  )}
                  {!!block.merged_from?.length && (
                    <span className="mb-1 inline-flex items-center gap-1 rounded bg-amber-400/10 px-1.5 py-0.5 text-[9px] text-amber-400/90">
                      <Layers size={9} /> 合并块
                    </span>
                  )}
                  <div className="absolute right-1 top-1 z-10 flex items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100 focus-within:opacity-100">
                    <button
                      onClick={(e) => {
                        e.stopPropagation();
                        if (canTranslate) onTranslateBlock?.(block, !!translations[block.id]);
                      }}
                      disabled={!canTranslate || !!blockTranslating[block.id]}
                      className="inline-flex items-center gap-1 rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-primary disabled:opacity-40"
                      title={canTranslate ? '翻译' : (block.type === 'formula' ? '公式不翻译' : '没有可翻译文本')}
                    >
                      {blockTranslating[block.id] ? <Loader2 size={10} className="animate-spin" /> : <Languages size={10} />}
                      {blockTranslating[block.id] ? '翻译中' : translations[block.id] ? '重新翻译' : '翻译'}
                    </button>
                    <button
                      onClick={(e) => { e.stopPropagation(); setEditingId(block.id); setDraft(block.markdown); }}
                      className="rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-primary"
                      title="编辑 Markdown 源码"
                    >
                      编辑
                    </button>
                    {!!block.merged_from?.length && onUnmergeBlock && (
                      <button
                        onClick={(e) => { e.stopPropagation(); onUnmergeBlock(block); }}
                        className="rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-amber-400"
                        title="恢复合并前的两个段落"
                      >
                        取消合并
                      </button>
                    )}
                    {!block.merged_from?.length
                      && (block.flow_id || block.continues_previous || block.continues_from)
                      && onSplitFlow && (
                      <button
                        onClick={(e) => { e.stopPropagation(); onSplitFlow(block); }}
                        className="rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-amber-400"
                        title="将当前块从自动语义段中拆出"
                      >
                        拆分语义段
                      </button>
                    )}
                    {!block.merged_from?.length && onSplitBlock && block.source_ids.length > 1
                      && !['figure', 'table', 'formula'].includes(block.type) && (
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          setSplitPos(splitDialogPosition());
                          setSplitTarget({ page: page.page, block });
                          setSplitSourceId(block.source_ids[1] ?? '');
                        }}
                        className="rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-amber-400"
                        title="在 source line 边界把该块拆成两个 block"
                      >
                        拆分块
                      </button>
                    )}
                    {block.split_group_id && onUndoSplit && (
                      <button
                        onClick={(e) => { e.stopPropagation(); void onUndoSplit(page.page, block); }}
                        className="rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-amber-400"
                        title="把同一 split_group 的两个块恢复为一个"
                      >
                        撤销拆分
                      </button>
                    )}
                    <button
                      onClick={(e) => { e.stopPropagation(); onStartRegion?.(page.page, block); }}
                      className="rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-primary"
                      title="在 PDF 中选择该块文字，按栏自动重算区域"
                    >
                      区域
                    </button>
                  </div>
                  {editingId === block.id ? (
                    <div className="rounded border border-primary/40 bg-surface p-2" onClick={(e) => e.stopPropagation()}>
                      <textarea
                        value={draft}
                        onChange={(e) => setDraft(e.target.value)}
                        onPaste={(e) => {
                          const file = Array.from(e.clipboardData.files).find((f) => f.type.startsWith('image/'));
                          if (!file || !onSaveBlockImage) return;
                          e.preventDefault();
                          const ext = file.type.split('/')[1] || 'png';
                          void file.arrayBuffer().then((buf) => onSaveBlockImage(page.page, block, Array.from(new Uint8Array(buf)), ext)).then(() => setEditingId(null));
                        }}
                        className="min-h-[120px] w-full resize-y rounded bg-background p-2 font-mono text-[11px] leading-5 text-text-primary outline-none"
                      />
                      <div className="mt-1 flex items-center justify-end gap-2">
                        <button onClick={() => setEditingId(null)} className="text-[10px] text-text-secondary hover:text-text-primary">取消</button>
                        <button
                          onClick={() => {
                            if (!onUpdateBlock || savingEdit) return;
                            setSavingEdit(true);
                            void onUpdateBlock(page.page, block, { markdown: draft }).then(() => setEditingId(null)).finally(() => setSavingEdit(false));
                          }}
                          className="rounded bg-primary px-2 py-0.5 text-[10px] text-primary-foreground disabled:opacity-50"
                          disabled={savingEdit}
                        >
                          {savingEdit ? '保存中…' : '保存'}
                        </button>
                      </div>
                    </div>
                  ) : showOriginal && (
                    <div className="max-w-full overflow-x-auto overflow-y-hidden">
                      <WikiMarkdown
                        content={markdown}
                        notes={[]}
                        onNavigate={() => {}}
                        className={isNote
                          ? "prose prose-invert max-w-none prose-p:my-0.5 prose-p:text-[10px] prose-p:leading-4 prose-p:text-text-secondary/55 prose-a:text-text-secondary/60"
                          : "prose prose-invert max-w-none prose-p:my-1 prose-headings:my-2"}
                      />
                    </div>
                  )}
                  {showTranslated && translatedMd && !(block.type === 'figure' || block.type === 'table') && (
                    <div className={displayMode === 'bilingual' ? 'mt-1.5 border-t border-surface-hover/40 pt-1.5' : ''}>
                      <div className="max-w-full overflow-x-auto overflow-y-hidden">
                        <WikiMarkdown
                          content={translatedMd}
                          notes={[]}
                          onNavigate={() => {}}
                          className="prose prose-invert max-w-none prose-p:my-1 prose-headings:my-2 text-text-secondary"
                        />
                      </div>
                    </div>
                  )}
                  {isVisual && translatedMd && displayMode !== 'orig' && (
                    <div className="mt-1.5 border-t border-surface-hover/40 pt-1.5 text-text-secondary">
                      <WikiMarkdown content={translatedMd} notes={[]} onNavigate={() => {}} className="prose prose-invert max-w-none prose-p:my-0.5" />
                    </div>
                  )}
                  {error && displayMode !== 'orig' && (
                    <button
                      onClick={(e) => { e.stopPropagation(); onRetryBlock?.(block); }}
                      className="mt-1 text-[10px] text-red-400/90 hover:text-red-300"
                      title={error}
                    >
                      翻译失败，点击重试
                    </button>
                  )}
                  {!translated && !error && displayMode === 'bilingual' && canTranslate && (
                    <div className="mt-1 border-t border-surface-hover/40 pt-1 text-[10px] text-text-secondary/40">未翻译</div>
                  )}
                </section>
              );
            })}
            {page.blocks.some((b) => b.visible && b.type === 'footnote' && b.markdown.trim()) && (
              <div className="mt-4 border-t border-surface-hover/40 pt-2">
                <div className="mb-1 text-[10px] font-medium tracking-wide text-text-secondary/45">脚注</div>
                {page.blocks
                  .filter((b) => b.visible && b.type === 'footnote' && b.markdown.trim())
                  .map((footnote) => {
                    const content = footnote.asset
                      ? footnote.markdown.split(footnote.asset).join(convertFileSrc(footnote.asset))
                      : footnote.markdown;
                    return (
                      <div key={footnote.id} className="min-w-0 max-w-full overflow-x-auto overflow-y-hidden text-[10px] leading-relaxed text-text-secondary/55">
                        <WikiMarkdown
                          content={content}
                          notes={[]}
                          onNavigate={() => {}}
                          className="prose prose-invert max-w-none prose-p:my-0.5 prose-p:text-[10px] prose-p:leading-4 prose-p:text-text-secondary/55 prose-a:text-text-secondary/60"
                        />
                      </div>
                    );
                  })}
              </div>
            )}
          </div>
        ))}
      </div>

      {selectedBlockIds.length > 0 && (
        <div className="sticky bottom-0 z-30 mt-4 flex items-center gap-2 rounded-lg border border-amber-400/30 bg-surface/95 px-3 py-2 text-[11px] text-text-secondary shadow-lg">
          <span className="flex-1">已选 {selectedBlockIds.length} 个段落</span>
          <button
            onClick={onMergeSelected}
            disabled={selectedBlockIds.length !== 2}
            className="inline-flex items-center gap-1 rounded bg-amber-500 px-2 py-1 text-[10px] font-medium text-black disabled:opacity-40"
          >
            <Layers size={11} /> 合并 Markdown 块
          </button>
          <button onClick={onClearSelection} className="rounded border border-surface-hover px-2 py-1 text-[10px]">取消</button>
        </div>
      )}
      {generating && (
        <div className="sticky bottom-0 mt-4 flex items-center gap-2 rounded-lg bg-surface/95 border border-surface-hover px-3 py-2 text-[11px] text-text-secondary">
          <Loader2 size={13} className="animate-spin" /> 正在生成 AI 版式…
        </div>
      )}
      {error && <div className="mt-3 text-[11px] text-red-400">{error}</div>}
      {splitTarget && (
        <div
          style={{ position: 'fixed', left: splitPos.x, top: splitPos.y, zIndex: 200 }}
          className="w-[440px] max-w-[calc(100vw-16px)] rounded-lg border border-surface-hover bg-background p-4 shadow-2xl"
        >
            <div
              className="mb-2 flex cursor-move items-center justify-between select-none"
              onPointerDown={(e) => {
                if ((e.target as HTMLElement).closest('button')) return;
                splitDrag.current = { dx: e.clientX - splitPos.x, dy: e.clientY - splitPos.y };
                (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
              }}
              onPointerMove={(e) => {
                if (!splitDrag.current) return;
                setSplitPos({
                  x: Math.max(8, Math.min(window.innerWidth - 440 - 8, e.clientX - splitDrag.current.dx)),
                  y: Math.max(8, Math.min(window.innerHeight - 120, e.clientY - splitDrag.current.dy)),
                });
              }}
              onPointerUp={() => { splitDrag.current = null; }}
            >
              <div className="text-sm font-medium text-text-primary">拆分块</div>
              <button
                type="button"
                onPointerDown={(e) => e.stopPropagation()}
                onClick={(e) => { e.stopPropagation(); closeSplit(); }}
                className="text-text-secondary hover:text-text-primary"
                title="关闭"
              ><X size={16} /></button>
            </div>
            <div className="mb-2 text-[10px] text-text-secondary/50">
              <div className="truncate">
                {splitTarget.block.type} · 第 {splitTarget.page} 页 · 第{' '}
                {Number(splitTarget.block.id.match(/-r(\d+)$/)?.[1] ?? splitTarget.block.order)} 个块
              </div>
              <div className="truncate font-mono text-[9px] text-text-secondary/35">ID: {splitTarget.block.id}</div>
            </div>
            <div className="mb-3 max-h-64 overflow-y-auto rounded border border-surface-hover">
              <div className="border-b border-surface-hover/40 bg-surface/60 px-2 py-1.5 text-[11px]">
                <div className="mb-0.5 font-mono text-[9px] text-text-secondary/40">
                  {splitTarget.block.source_ids[0]} · 块首行（不可拆分）
                </div>
                <div className="line-clamp-2 break-words text-text-secondary/70">
                  {lineText.get(splitTarget.block.source_ids[0]) ?? splitTarget.block.source_ids[0]}
                </div>
              </div>
              {splitTarget.block.source_ids.slice(1).map((id) => (
                <button key={id} onClick={() => setSplitSourceId(id)}
                  onMouseEnter={() => onPreviewLine?.(splitTarget.page, lineBox.get(id) ?? null)}
                  title={lineText.get(id) ?? id}
                  className={`block w-full border-b border-surface-hover/40 px-2 py-1.5 text-left text-[11px] last:border-0 ${splitSourceId === id ? 'bg-primary/15 text-primary' : 'text-text-secondary hover:bg-surface-hover'}`}>
                  <span className="mr-2 font-mono text-[9px] text-text-secondary/40">{id}</span>
                  <span className="line-clamp-2 break-words">{lineText.get(id) ?? id}</span>
                </button>
              ))}
            </div>
            {(() => {
              const ids = splitTarget.block.source_ids;
              const at = Math.max(1, ids.indexOf(splitSourceId));
              const leftIds = ids.slice(0, at);
              const rightIds = ids.slice(at);
              const textOf = (list: string[]) => list.map((id) => lineText.get(id) ?? id).join(' ');
              const boxOf = (list: string[]) => {
                const boxes = list.map((id) => lineBox.get(id)).filter(Boolean) as [number, number, number, number][];
                if (!boxes.length) return null;
                return [Math.min(...boxes.map((b) => b[0])), Math.min(...boxes.map((b) => b[1])), Math.max(...boxes.map((b) => b[2])), Math.max(...boxes.map((b) => b[3]))] as [number, number, number, number];
              };
              if (!splitSourceId) return null;
              return (
                <div className="mb-3 grid auto-rows-fr grid-cols-2 items-stretch gap-2">
                  {[['前半', leftIds], ['后半', rightIds]].map(([label, list]) => {
                    const bbox = boxOf(list as string[]);
                    return (
                      <button key={label as string} onClick={() => onPreviewLine?.(splitTarget.page, bbox)}
                        className="flex h-40 flex-col rounded border border-surface-hover bg-surface/40 p-2 text-left text-[10px] text-text-secondary hover:border-primary/50">
                        <div className="mb-1 shrink-0 text-[9px] text-text-secondary/40">{label} · {list.length} 行 · 点击高亮</div>
                        <div className="min-h-0 flex-1 overflow-y-auto whitespace-pre-wrap break-words">{textOf(list as string[])}</div>
                      </button>
                    );
                  })}
                </div>
              );
            })()}
            <div className="mb-3 rounded border border-surface-hover bg-surface/40 p-2 text-[10px] text-text-secondary/70">
              选中行：{lineText.get(splitSourceId) ?? splitSourceId}
            </div>
            <div className="flex justify-end gap-2">
              <button onClick={() => setSplitTarget(null)} className="rounded border border-surface-hover px-2 py-1 text-[11px] text-text-secondary">取消</button>
              <button
                disabled={!splitSourceId || !onSplitBlock}
                onClick={() => {
                  const target = splitTarget;
                  setSplitTarget(null);
                  if (target) void onSplitBlock?.(target.page, target.block, splitSourceId);
                }}
                className="rounded bg-amber-500 px-2 py-1 text-[11px] font-medium text-black disabled:opacity-40"
              >确认拆分</button>
            </div>
        </div>
      )}
      </div>
      {immersive && tocOpen && !tocPinned && headings.length > 0 && (
        <aside className="absolute inset-y-0 left-0 z-30 flex w-[240px] flex-col border-r border-surface-hover bg-sidebar shadow-xl">
          <div className="flex items-center justify-between border-b border-surface-hover/60 px-3 py-2">
            <span className="flex items-center gap-1.5 text-[11px] text-text-secondary"><ListTree size={12} />目录</span>
            {onCloseToc && <button onClick={onCloseToc} className="text-text-secondary/50 hover:text-text-primary" title="关闭目录"><X size={12} /></button>}
          </div>
          <div className="min-h-0 flex-1 overflow-y-auto px-2 py-2">
            {headings.map((h) => (
              <button
                key={h.id}
                onClick={() => scrollToHeading(h.id)}
                className={`block w-full truncate rounded px-2 py-1 text-left text-[11px] transition-colors ${
                  activeHeading === h.id ? 'bg-primary/10 text-primary' : 'text-text-secondary/70 hover:bg-surface-hover hover:text-text-primary'
                }`}
                style={{ paddingLeft: `${8 + (h.level - 1) * 12}px` }}
              >
                {h.label}
              </button>
            ))}
          </div>
        </aside>
      )}
    </div>
  );
}
