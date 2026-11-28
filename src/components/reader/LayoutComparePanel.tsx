import { useEffect, useMemo, useRef } from 'react';
import { Languages, Loader2, RefreshCw, Sparkles } from 'lucide-react';
import { convertFileSrc } from '@tauri-apps/api/core';
import { WikiMarkdown } from '@/components/notes/WikiMarkdown';
import type { PaperLayout, PaperLayoutBlock } from '@/lib/tauri';
import type { CompareDisplayMode } from '@/components/reader/ComparePanel';

interface Props {
  layout: PaperLayout | null;
  generating: boolean;
  loading?: boolean;
  error: string | null;
  onGenerate: () => void;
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
  blockTranslating?: Record<string, boolean>;
  onBlockClick: (block: PaperLayoutBlock, pageWidth: number, pageHeight: number) => void;
  onFieldClick?: (field: string, bbox: [number, number, number, number] | null, page: number, width: number, height: number) => void;
  immersive?: boolean;
}

function fmText(fm: PaperLayout['frontmatter'], key: string): string {
  return fm[key]?.raw ?? '';
}

const NO_TRANSLATE = new Set(['code', 'formula', 'figure', 'table', 'metadata', 'page-header', 'page-footer']);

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

export function LayoutComparePanel({
  layout,
  generating,
  loading,
  error,
  onGenerate,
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
  blockTranslating = {},
  onBlockClick,
  onFieldClick,
  immersive = false,
}: Props) {
  const containerRef = useRef<HTMLDivElement>(null);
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

  if (!layout) {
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
            className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg bg-primary text-white text-xs font-medium disabled:opacity-50"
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
    <div ref={containerRef} className="h-full min-w-0 overflow-y-auto overflow-x-hidden px-5 py-5 text-[13px] leading-7 text-text-primary" style={immersive ? { maxWidth: '72ch', margin: '0 auto' } : undefined}>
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
              className={`text-lg font-semibold leading-snug mb-2 ${layout.frontmatter.title?.bbox ? 'cursor-pointer hover:text-primary' : ''}`}
              onClick={() => {
                const b = layout.frontmatter.title?.bbox;
                if (b) onFieldClick?.('title', b, 1, pages.get(1)?.width ?? 0, pages.get(1)?.height ?? 0);
              }}
            >
              {titleText}
              {displayMode === 'bilingual' && translatedTitle && (
                <span className="mt-1 block text-[12px] font-normal text-text-secondary">{title}</span>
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

      <div className="space-y-3">
        {layout.pages.map((page) => (
          <div key={page.page}>
            {page.error ? (
              <div className="mb-3 rounded-lg border border-red-500/30 bg-red-500/5 px-3 py-2.5">
                <div className="text-[12px] font-medium text-red-400">
                  第 {page.page} 页生成失败
                  <span className="ml-2 font-mono text-[10px] opacity-70">
                    {page.error.stage}{page.error.http_status ? ` · HTTP ${page.error.http_status}` : ''}
                  </span>
                </div>
                <pre className="mt-1 max-h-28 overflow-y-auto whitespace-pre-wrap break-words text-[11px] text-red-400/80">{page.error.message}</pre>
                <button
                  onClick={onGenerate}
                  disabled={generating}
                  className="mt-2 rounded border border-surface-hover px-2 py-1 text-[11px] text-text-secondary hover:text-primary disabled:opacity-40"
                >
                  {generating ? '生成中…' : '重试失败页'}
                </button>
              </div>
            ) : page.blocks.filter((b) => b.visible && b.markdown.trim()).map((block) => {
              const markdown = block.asset
                ? block.markdown.split(block.asset).join(convertFileSrc(block.asset))
                : block.markdown;
              const active = block.id === activeBlockId;
              const canTranslate = !NO_TRANSLATE.has(block.type) && block.source_text.trim().length > 0;
              const translated = canTranslate ? translations[block.id] : undefined;
              const translatedMd = translated ? translatedMarkdown(block, translated) : null;
              const error = translationErrors[block.id];
              // Non-translatable blocks (tables, figures, code, formulas) must
              // stay visible in every mode. Only translatable blocks may be
              // replaced by their translation in "译文" mode.
              const showOriginal = !canTranslate || displayMode !== 'trans' || !translatedMd;
              const showTranslated = canTranslate && displayMode !== 'orig' && !!translatedMd;
              return (
                <section
                  key={block.id}
                  data-layout-block={block.id}
                  className={`group relative min-w-0 max-w-full rounded-md px-2 py-1 -mx-2 cursor-pointer transition-colors ${
                    active ? 'bg-primary/15 ring-1 ring-primary/50' : 'hover:bg-surface-hover/30'
                  }`}
                  onClick={() => onBlockClick(block, page.width, page.height)}
                  title={`${block.type} · page ${page.page}`}
                >
                  {canTranslate && onTranslateBlock && (
                    <div className="absolute right-1 top-1 z-10 opacity-0 transition-opacity group-hover:opacity-100 focus-within:opacity-100">
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          onTranslateBlock(block, !!translations[block.id]);
                        }}
                        disabled={!!blockTranslating[block.id]}
                        className="inline-flex items-center gap-1 rounded border border-surface-hover bg-surface/95 px-1.5 py-0.5 text-[10px] text-text-secondary shadow-sm hover:text-primary disabled:opacity-50"
                      >
                        {blockTranslating[block.id] ? <Loader2 size={10} className="animate-spin" /> : <Languages size={10} />}
                        {blockTranslating[block.id] ? '翻译中' : translations[block.id] ? '重新翻译' : '翻译'}
                      </button>
                    </div>
                  )}
                  {showOriginal && (
                    <div className="max-w-full overflow-x-auto">
                      <WikiMarkdown
                        content={markdown}
                        notes={[]}
                        onNavigate={() => {}}
                        className="prose prose-invert max-w-none prose-p:my-1 prose-headings:my-2"
                      />
                    </div>
                  )}
                  {showTranslated && translatedMd && (
                    <div className={displayMode === 'bilingual' ? 'mt-1.5 border-t border-surface-hover/40 pt-1.5' : ''}>
                      <div className="max-w-full overflow-x-auto">
                        <WikiMarkdown
                          content={translatedMd}
                          notes={[]}
                          onNavigate={() => {}}
                          className="prose prose-invert max-w-none prose-p:my-1 prose-headings:my-2 text-text-secondary"
                        />
                      </div>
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
          </div>
        ))}
      </div>

      {generating && (
        <div className="sticky bottom-0 mt-4 flex items-center gap-2 rounded-lg bg-surface/95 border border-surface-hover px-3 py-2 text-[11px] text-text-secondary">
          <Loader2 size={13} className="animate-spin" /> 正在生成 AI 版式…
        </div>
      )}
      {error && <div className="mt-3 text-[11px] text-red-400">{error}</div>}
    </div>
  );
}
