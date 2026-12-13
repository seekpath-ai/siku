import { getRouteApi } from '@tanstack/react-router';
import 'pdfjs-dist/legacy/web/pdf_viewer.css';
import { usePaper } from '@/hooks/useLibrary';
import { useTabStore } from '@/stores/tabStore';
import { usePetContextStore } from '@/stores/petContextStore';
import { useDialog } from '@/hooks/useDialog';
import { useState, useEffect, useRef, useMemo, useCallback } from 'react';
import {
  Loader2, FileQuestion, ArrowLeft, ZoomIn, ZoomOut, StickyNote, FileText, Square,
  ScanSearch, Download, Upload, MoreVertical, Pencil, Highlighter, Eraser, FileDown,
  BookOpen, LayoutGrid, RotateCw, RotateCcw, Printer, Check, Columns2, ChevronDown, ListTree,
  Languages, PackageOpen, ArchiveRestore,
} from 'lucide-react';
import { PdfViewer } from '@/components/reader/PdfViewer';
import type { PdfViewerHandle, TextSelection, PdfViewerProps, SnippetRect } from '@/components/reader/PdfViewer';
import type { PDFDocumentProxy } from 'pdfjs-dist';
import { ComparePanel, type CompareDisplayMode } from '@/components/reader/ComparePanel';
import { LayoutComparePanel } from '@/components/reader/LayoutComparePanel';
import { LayoutRunSidebar } from '@/components/reader/LayoutRunSidebar';
import { TranslateScopeDialog, type TranslationScope } from '@/components/reader/TranslateScopeDialog';
import { LayoutGenerateScopeDialog } from '@/components/reader/LayoutGenerateScopeDialog';
import { MergeBlocksDialog } from '@/components/reader/MergeBlocksDialog';
import { PaperExportModeDialog, type PaperExportMode } from '@/components/reader/PaperExportModeDialog';
import { TextTranslateScopeDialog } from '@/components/reader/TextTranslateScopeDialog';
import type { StructureOverlayRegion } from '@/components/reader/StructureOverlay';
import { PdfOutline } from '@/components/reader/PdfOutline';
import { PdfThumbnails } from '@/components/reader/PdfThumbnails';
import { ExportStructureInputDialog } from '@/components/reader/ExportStructureInputDialog';
import { ImportStructureOutputDialog } from '@/components/reader/ImportStructureOutputDialog';
import { SelectionToolbar } from '@/components/reader/SelectionToolbar';
import { ThemePicker } from '@/components/reader/ThemePicker';
import {
  PRESET_THEMES, loadCustomThemes, saveCustomThemes,
  loadSelectedThemeId, saveSelectedThemeId, themeToPageColors,
  type ReaderTheme,
} from '@/components/reader/themes';
import { SnippetPanel } from '@/components/reader/SnippetPanel';
import { TranslatePopover } from '@/components/reader/TranslatePopover';
import { NotesTab } from '@/components/library/PaperDetailPanel';
import { useSnippetStore } from '@/stores/snippetStore';
import { useReaderStore } from '@/stores/readerStore';
import { useEvidenceStore } from '@/stores/evidenceStore';
import { useTranslationStore } from '@/stores/translationStore';
import { useLayoutOpenStore, useTaskCenterStore, beginTranslationTask, failTranslationTask, useTranslationResumeStore } from '@/stores/taskCenterStore';
import {
  readPdfBytes, annotationUpdateTranslation, paperRecordRead,
  exportPdf, openPaperInSystem, paperGetParagraphs, paperReprocessIndex, paperAssetBase,
  paperLayoutGet, paperLayoutSummary, paperLayoutGenerate, paperLayoutCancel,
  paperLayoutExportLayoutBundle, paperLayoutImportLayoutBundle,
  paperLayoutTranslationsGet, paperLayoutTranslationSet, paperLayoutTranslationsClear,
  paperLayoutMergeBlocks, paperLayoutUnmergeBlock, paperLayoutSplitFlow, paperLayoutSplitBlock, paperLayoutUndoSplit,
  paperLayoutUpdateBlock, paperLayoutRecropBlock, paperLayoutSaveBlockImage,
  translateText, translationTranslateMarked, translationLookupCached, translationTranslateBatch, translationCancelBatch, translationJobGet,
  noteExportBundle, noteExportImageDataUrl, saveTextFile, translationTranslateTableCells,
  type TranslationBatchEvent,
} from '@/lib/tauri';
import { listen } from '@/lib/events';
import type { PaperParagraph, PaperLayout, PaperLayoutBlock, PaperLayoutPageEvent, PaperLayoutStartEvent, PaperLayoutStreamEvent, PaperLayoutEndEvent, PaperLayoutSummary } from '@/lib/tauri';
import katexCss from 'katex/dist/katex.min.css?raw';
import { WikiMarkdown } from '@/components/notes/WikiMarkdown';
import { applyTableTranslations, collectTableCells, parseMarkdownTable, renderMarkdownTable, translateTableCells } from '@/lib/markdownTable';
import type { DrawingTool, Stroke } from '@/components/reader/drawing';
import { DRAWING_COLORS, DEFAULT_PEN_COLOR, DEFAULT_HIGHLIGHTER_COLOR } from '@/components/reader/drawing';

type ZoomMode = 'fit-width' | 'fit-page' | 'actual' | 'custom';
type LeftSidebarMode = 'outline' | 'thumbnails' | null;

function blockPartEntries(block: PaperLayoutBlock): { page: number; bbox: [number, number, number, number] }[] {
  const parts = block.parts.length ? block.parts : [block.bbox];
  const pages = block.part_pages && block.part_pages.length === parts.length
    ? block.part_pages
    : parts.map(() => block.page);
  return parts.map((bbox, i) => ({ page: pages[i], bbox }));
}

interface LayoutFlowView {
  id: string;
  blocks: PaperLayoutBlock[];
  sourceText: string;
}

interface LayoutTranslationItem {
  id: string;
  text: string;
  blocks?: PaperLayoutBlock[];
}

function translationRequestText(item: LayoutTranslationItem): string {
  if (!item.blocks || item.blocks.length <= 1) return item.text;
  return item.blocks.map((b) => `[[BLOCK:${b.id}]]\n${b.source_text.trim()}`).join('\n\n');
}

function splitFlowTranslation(content: string, blocks: PaperLayoutBlock[]): Record<string, string> {
  const segments: Record<string, string> = {};
  if (blocks.length <= 1) {
    if (blocks[0]) segments[blocks[0].id] = content.trim();
    return segments;
  }
  const ids = new Set(blocks.map((b) => b.id));
  const re = /\[\[BLOCK:([^\]]+)\]\]\s*([\s\S]*?)(?=\[\[BLOCK:|$)/g;
  let match: RegExpExecArray | null;
  while ((match = re.exec(content)) !== null) {
    if (ids.has(match[1])) segments[match[1]] = match[2].trim();
  }
  return segments;
}

function joinFlowText(parts: string[]): string {
  let out = '';
  for (const rawPart of parts) {
    const part = rawPart.trim();
    if (!part) continue;
    if (!out) { out = part; continue; }
    if (out.endsWith('-') && /^[a-z]/.test(part)) {
      out = out.slice(0, -1) + part;
    } else {
      out += `\n\n${part}`;
    }
  }
  return out;
}

function buildLayoutFlows(layout: PaperLayout | null): LayoutFlowView[] {
  if (!layout) return [];
  const blocks = layout.pages
    .flatMap((page) => page.blocks)
    .filter((b) => b.visible && b.source_text.trim() && (b.type === 'paragraph' || b.type === 'abstract'))
    .sort((a, b) => a.page - b.page || a.order - b.order);
  if (blocks.length === 0) return [];
  const parent = new Map<string, string>();
  const find = (id: string): string => {
    let p = parent.get(id) ?? id;
    if (p !== id) { p = find(p); parent.set(id, p); }
    return p;
  };
  const union = (a: string, b: string) => {
    const ra = find(a);
    const rb = find(b);
    if (ra !== rb) parent.set(rb, ra);
  };
  for (const b of blocks) parent.set(b.id, b.id);
  const byId = new Map(blocks.map((b) => [b.id, b]));
  const byPage = new Map<number, PaperLayoutBlock[]>();
  for (const b of blocks) {
    const list = byPage.get(b.page) ?? [];
    list.push(b);
    byPage.set(b.page, list);
  }
  for (const b of blocks) {
    if (b.flow_id?.trim()) {
      for (const other of blocks) if (other.flow_id === b.flow_id) union(b.id, other.id);
    }
    if (b.continues_from && byId.has(b.continues_from)) union(b.id, b.continues_from);
    if (b.continues_previous) {
      const prev = byPage.get(b.page - 1)?.at(-1);
      if (prev) union(b.id, prev.id);
    }
  }
  const grouped = new Map<string, PaperLayoutBlock[]>();
  for (const b of blocks) {
    const root = find(b.id);
    const list = grouped.get(root) ?? [];
    list.push(b);
    grouped.set(root, list);
  }
  return [...grouped.values()].map((list) => ({
    id: `flow:${list[0].id}`,
    blocks: list.sort((a, b) => a.page - b.page || a.order - b.order),
    sourceText: joinFlowText(list.map((b) => b.source_text)),
  }));
}
type ReadingWidth = 'standard' | 'wide' | 'full';

function loadReadingWidth(): ReadingWidth {
  const v = localStorage.getItem('siku_reading_width');
  return v === 'wide' || v === 'full' ? v : 'standard';
}

const ZOOM_MODE_LABELS: Record<ZoomMode, string> = {
  'fit-width': '适应宽度',
  'fit-page': '适应页面',
  'actual': '实际大小',
  'custom': '自定义',
};

const routeApi = getRouteApi('/reader/$paperId');

function layoutTranslationItemsFor(
  layout: PaperLayout | null,
  scope: TranslationScope,
  skipReferences: boolean,
  skipAppendix: boolean,
  currentPage: number,
  selectedSectionIds: string[] = [],
): LayoutTranslationItem[] {
  if (!layout) return [];
  const skipTypes = new Set(['code', 'formula', 'metadata', 'page-header', 'page-footer']);
  const refsRe = /^(references|bibliography|works cited|参考文献)(?:\s|$)/i;
  const appendixRe = /^(appendix|appendices|附录)(?:\s|$)/i;
  const ordered = layout.pages.flatMap((page) => page.blocks
    .filter((b) => b.visible && !skipTypes.has(b.type) && b.source_text.trim().length > 0)
    .map((b) => ({ ...b, page: page.page })))
    .sort((a, b) => a.page - b.page || a.order - b.order);
  const headingIndexes = ordered
    .map((b, i) => (b.type === 'heading' ? i : -1))
    .filter((i) => i >= 0);
  const sectionForIndex = new Map<number, string>();
  for (let h = 0; h < headingIndexes.length; h++) {
    const start = headingIndexes[h];
    const end = headingIndexes[h + 1] ?? ordered.length;
    const heading = ordered[start];
    for (let i = start; i < end; i++) sectionForIndex.set(i, heading.id);
  }
  const selectedSections = new Set(selectedSectionIds);
  let inReferences = false;
  let inAppendix = false;
  const included = new Set<string>();
  for (let index = 0; index < ordered.length; index++) {
    const b = ordered[index];
    if (b.type === 'heading' || b.type === 'abstract') {
      const label = (b.source_text || b.markdown).replace(/^#+\s*/, '').trim();
      if (refsRe.test(label)) { inReferences = true; inAppendix = false; }
      else if (appendixRe.test(label)) { inAppendix = true; inReferences = false; }
    }
    if (scope === 'current' && b.page !== currentPage) continue;
    if (scope === 'sections') {
      const sectionId = sectionForIndex.get(index);
      if (sectionId && !selectedSections.has(sectionId)) continue;
    }
    if (scope === 'body' && (inReferences || inAppendix || b.type === 'reference')) continue;
    if (scope !== 'body') {
      if (skipReferences && (inReferences || b.type === 'reference')) continue;
      if (skipAppendix && inAppendix) continue;
    }
    included.add(b.id);
  }

  const flows = buildLayoutFlows(layout);
  const flowForBlock = new Map<string, LayoutFlowView>();
  for (const flow of flows) for (const block of flow.blocks) flowForBlock.set(block.id, flow);
  const usedFlows = new Set<string>();
  const items: LayoutTranslationItem[] = [];
  for (const b of ordered) {
    if (!included.has(b.id)) continue;
    const flow = flowForBlock.get(b.id);
    if (flow) {
      if (usedFlows.has(flow.id)) continue;
      usedFlows.add(flow.id);
      // Scope inclusion is decided by the first included member; the item then
      // carries the whole semantic flow so a page/section boundary cannot
      // split a sentence into two translation requests.
      items.push({ id: `flow:${flow.id}`, text: flow.sourceText, blocks: flow.blocks });
    } else {
      items.push({ id: b.id, text: b.source_text, blocks: [b] });
    }
  }
  const title = layout.frontmatter.title?.raw?.trim();
  if (title && scope !== 'current') items.unshift({ id: '__title__', text: title });
  return items;
}

function getLayoutSections(layout: PaperLayout | null): { id: string; label: string; level: number; page: number }[] {
  if (!layout) return [];
  return layout.pages.flatMap((page) => page.blocks
    .filter((b) => b.type === 'heading' && b.visible)
    .map((b) => ({
      id: b.id,
      label: (b.source_text || b.markdown.replace(/^#+\s*/, '')).trim(),
      level: Math.max(1, Math.min(3, b.level ?? 1)),
      page: page.page,
    })))
    .filter((s) => s.label.length > 0);
}

function ReaderView({ paperId }: { paperId: string }) {
  const navigate = routeApi.useNavigate();
  const { data: paper, isLoading: paperLoading } = usePaper(paperId);

  // Expose the current paper to the global pet.
  useEffect(() => {
    if (paper) {
      usePetContextStore.getState().setContext({
        page: 'reader',
        objectId: paper.id,
        title: paper.title || '未命名文献',
      });
    } else {
      usePetContextStore.getState().setContext(null);
    }
    return () => usePetContextStore.getState().setContext(null);
  }, [paper]);

  // Record that this paper was opened for the "最近阅读" view.
  useEffect(() => {
    if (paper) {
      paperRecordRead(paper.id).catch(() => {});
    }
  }, [paper]);

  const [pdfUrl, setPdfUrl] = useState<string | null>(null);
  const [pdfError, setPdfError] = useState<string | null>(null);
  // Bump to re-run the PDF byte load after a failure (the "重试" button).
  const [pdfReloadKey, setPdfReloadKey] = useState(0);
  const savedReaderState = useReaderStore((s) => s.getState(paperId));
  const setReaderState = useReaderStore((s) => s.setState);
  const [currentPage, setCurrentPage] = useState(savedReaderState.page);
  const [pdfLoading, setPdfLoading] = useState(false);
  const [totalPages, setTotalPages] = useState(0);
  const [displayZoom, setDisplayZoom] = useState(savedReaderState.zoom);
  // Older persisted reader state may still say "gold"; the Gold panel is
  // gone, so treat that state as no panel instead of rendering a dead view.
  const savedPanel = (savedReaderState.panel as string | null | undefined) === 'gold'
    ? null
    : savedReaderState.panel;
  const [panel, setPanel] = useState<'zhisi' | 'notes' | 'compare' | null>(() => savedPanel ?? (savedReaderState.readingMode ? 'compare' : null));
  const [readingMode, setReadingMode] = useState(() => savedReaderState.readingMode ?? false);
  const [readingWidth, setReadingWidth] = useState<ReadingWidth>(loadReadingWidth);
  const [readingTocOpen, setReadingTocOpen] = useState(() => localStorage.getItem('siku_reading_toc') !== '0');
  /** Dual-pane sync: PDF and text follow each other while scrolling. */
  /** Which pane is driving the sync right now, and when — the follower's own
   *  scroll events must be ignored or the two panes push each other. */
  /** Clicked blocks win over scroll-derived activation for a moment: the reveal
   *  that follows a click re-derives "what is at the top of the viewport", which
   *  is how a click used to end up highlighting the first paragraph of the page
   *  instead of the clicked one. */
  /** True while the PDF is the driver: the text pane then aligns instantly to
   *  the top instead of smooth-centering (which lags behind a fast scroll). */
  /** Paragraph the two panes are aligned on (comparison is paragraph level). */
  const [panelWidth, setPanelWidth] = useState(savedReaderState.panelWidth ?? 300);
  // Dual-pane anchoring: paragraph hit by the last PDF-side click.
  const [activeParagraph, setActiveParagraph] = useState<number | null>(null);
  // Anchored paragraphs for the 对照 pane (lazy-loaded on first open).
  const [compareParagraphs, setCompareParagraphs] = useState<PaperParagraph[] | null>(null);
  const [compareError, setCompareError] = useState<string | null>(null);
  const [compareView, setCompareView] = useState<'text' | 'layout'>(() => savedReaderState.compareView ?? (savedReaderState.readingMode ? 'layout' : 'text'));
  const [layout, setLayout] = useState<PaperLayout | null>(null);
  const [layoutLoading, setLayoutLoading] = useState(false);
  const [layoutGenerating, setLayoutGenerating] = useState(false);
  const [layoutPageGenerating, setLayoutPageGenerating] = useState<Record<number, boolean>>({});
  const [layoutQueuedPages, setLayoutQueuedPages] = useState<number[]>([]);
  const [layoutError, setLayoutError] = useState<string | null>(null);
  const [layoutProgress, setLayoutProgress] = useState<{ done: number; total: number } | null>(null);
  const [layoutRun, setLayoutRun] = useState<{ model: string; total: number; startedAt: number } | null>(null);
  const [layoutStreams, setLayoutStreams] = useState<Record<number, { reasoning: string; content: string; kind: string; elapsedMs: number }>>({});
  const [layoutCancelling, setLayoutCancelling] = useState(false);
  const [layoutRunOpen, setLayoutRunOpen] = useState(false);
  const [activeLayoutBlockId, setActiveLayoutBlockId] = useState<string | null>(null);
  const [selectedBlockIds, setSelectedBlockIds] = useState<string[]>([]);
  const [mergeDialogOpen, setMergeDialogOpen] = useState(false);
  const [mergeBusy, setMergeBusy] = useState(false);
  const [mergeError, setMergeError] = useState<string | null>(null);
  const layoutCacheReq = useRef(0);
  const layoutGeneratingRef = useRef(false);
  const layoutRetryQueueRef = useRef<number[]>([]);
  const runLayoutPagesRef = useRef<(pages: number[]) => Promise<void>>(async () => {});
  const layoutHighlightTimer = useRef<number | undefined>(undefined);
  // ── 对照面板全文翻译 ──
  // 显示模式持久化在 localStorage（译文本体在后端 SQLite 缓存里）。
  const [transMode, setTransMode] = useState<CompareDisplayMode>(
    () => (localStorage.getItem('siku.reader.compareMode') as CompareDisplayMode) || 'orig',
  );
  const [showTranslateScope, setShowTranslateScope] = useState(false);
  const [showTextTranslateScope, setShowTextTranslateScope] = useState(false);
  const [showLayoutScope, setShowLayoutScope] = useState(false);
  const [layoutScopeForce, setLayoutScopeForce] = useState(false);
  const [layoutImmersivePending, setLayoutImmersivePending] = useState(false);
  const [translationScope, setTranslationScope] = useState<TranslationScope>(
    () => (localStorage.getItem('siku_translation_scope') as TranslationScope) || 'body',
  );
  const [translations, setTranslations] = useState<Record<number, string>>({});
  const [transErrors, setTransErrors] = useState<Record<number, string>>({});
  const [layoutTranslations, setLayoutTranslations] = useState<Record<string, string>>({});
  const [layoutTransErrors, setLayoutTransErrors] = useState<Record<string, string>>({});
  const [paragraphTranslating, setParagraphTranslating] = useState<Record<number, boolean>>({});
  const [layoutBlockTranslating, setLayoutBlockTranslating] = useState<Record<string, boolean>>({});
  const [layoutTitleTranslating, setLayoutTitleTranslating] = useState(false);
  const layoutTransUnlistenRef = useRef<(() => void) | null>(null);
  const layoutTransRequestId = `layout-${paperId}`;
  const [transRunning, setTransRunning] = useState(false);
  const [translationConcurrency, setTranslationConcurrency] = useState(() => {
    const n = Number(localStorage.getItem('siku.translation.concurrency') || 2);
    return Math.max(1, Math.min(50, Number.isFinite(n) ? n : 2));
  });
  const [, setTransProgress] = useState<{ done: number; total: number } | null>(null);
  const transUnlistenRef = useRef<(() => void) | null>(null);
  const transWarmedRef = useRef(false);
  const transRequestId = `compare-${paperId}`;
  const [toolbarSelection, setToolbarSelection] = useState<TextSelection | null>(null);
  /** Selection being translated in the anchored popover (nothing persisted). */
  const [translateSel, setTranslateSel] = useState<TextSelection | null>(null);
  const translateTargetLang = useTranslationStore((s) => s.targetLang);
  const [highlightTarget, setHighlightTarget] = useState<PdfViewerProps['highlightTarget']>(null);
  const [clearSelectionSignal, setClearSelectionSignal] = useState(0);
  const [showStructure, setShowStructure] = useState(() => savedReaderState.showStructure ?? false);
  useEffect(() => {
    if (!readingMode) return;
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') setReadingMode(false); };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [readingMode]);

  useEffect(() => {
    localStorage.setItem('siku_reading_width', readingWidth);
  }, [readingWidth]);

  useEffect(() => {
    localStorage.setItem('siku_translation_scope', translationScope);
  }, [translationScope]);

  useEffect(() => {
    localStorage.setItem('siku_reading_toc', readingTocOpen ? '1' : '0');
  }, [readingTocOpen]);

  const [structureOverlays, setStructureOverlays] = useState<StructureOverlayRegion[] | null>(null);
  const [textRegionTarget, setTextRegionTarget] = useState<{ page: number; block: PaperLayoutBlock } | null>(null);
  const [rectRegionTarget, setRectRegionTarget] = useState<{ page: number; block: PaperLayoutBlock } | null>(null);
  const pendingLayoutOpen = useLayoutOpenStore((s) => s.paperId);
  const pendingLayoutRunning = useLayoutOpenStore((s) => s.running);
  const layoutTask = useTaskCenterStore((s) => s.items[`layout:${paperId}`]);
  useEffect(() => {
    if (!textRegionTarget && !rectRegionTarget) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') { setTextRegionTarget(null); setRectRegionTarget(null); }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [textRegionTarget, rectRegionTarget]);
  const [showExportDialog, setShowExportDialog] = useState(false);
  const [showImportDialog, setShowImportDialog] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const moreRef = useRef<HTMLDivElement>(null);
  const [layoutSummary, setLayoutSummary] = useState<PaperLayoutSummary | null>(null);
  const [paperExportKind, setPaperExportKind] = useState<'md' | 'zip' | 'html' | null>(null);
  const [paperExportMode, setPaperExportMode] = useState<PaperExportMode>('original');
  const layoutReady = !!layoutSummary && layoutSummary.done_pages > 0;
  const [paperHtmlExport, setPaperHtmlExport] = useState<{ target: string; markdown: string } | null>(null);
  const [paperAssetDir, setPaperAssetDir] = useState<string | undefined>(undefined);
  const paperHtmlHostRef = useRef<HTMLDivElement | null>(null);
  // Left sidebar picker (目录/缩略图) kebab menu.
  const [sideMenuOpen, setSideMenuOpen] = useState(false);
  const sideMenuRef = useRef<HTMLDivElement>(null);
  const [drawingTool, setDrawingTool] = useState<DrawingTool | null>(null);
  const [drawingColor, setDrawingColor] = useState(DEFAULT_PEN_COLOR);
  const { confirm, alert } = useDialog();

  // Left sidebar state
  const [leftSidebar, setLeftSidebar] = useState<LeftSidebarMode>(() => savedReaderState.leftSidebar ?? null);
  const [leftSidebarWidth, setLeftSidebarWidth] = useState(savedReaderState.leftSidebarWidth ?? 240);

  // Zoom/rotate state
  const [zoomMode, setZoomMode] = useState<ZoomMode>(() => savedReaderState.zoomMode ?? 'fit-width');
  const [zoomMenuOpen, setZoomMenuOpen] = useState(false);
  const zoomMenuRef = useRef<HTMLDivElement>(null);
  // Rotation is only changed via the toolbar buttons below, so mirror the
  // viewer's internal rotation here to keep the thumbnails aligned.
  const [rotation, setRotation] = useState(0);

  useEffect(() => {
    let active = true;
    paperAssetBase().then((dir) => { if (active) setPaperAssetDir(dir); }).catch(() => {});
    return () => { active = false; };
  }, []);

  useEffect(() => {
    setReaderState(paperId, {
      readingMode,
      panel,
      compareView,
      leftSidebar,
      panelWidth,
      leftSidebarWidth,
      showStructure,
      zoomMode,
    });
  }, [
    paperId, readingMode, panel, compareView, leftSidebar, panelWidth,
    leftSidebarWidth, showStructure, zoomMode, setReaderState,
  ]);



  // Editable page number in the top bar. Null = not editing (shows
  // currentPage). The ref mirrors the state so Escape can cancel an edit
  // without the subsequent blur committing the stale value.
  const [pageInput, setPageInput] = useState<string | null>(null);
  const pageInputRef = useRef<string | null>(null);

  // Password state
  const [password, setPassword] = useState<string | undefined>(undefined);

  // Page theme state (app-wide, persisted to localStorage)
  const [themeId, setThemeId] = useState<string>(loadSelectedThemeId);
  const [customThemes, setCustomThemes] = useState<ReaderTheme[]>(loadCustomThemes);
  const activeTheme =
    [...PRESET_THEMES, ...customThemes].find((t) => t.id === themeId) ?? PRESET_THEMES[0];
  // Memoize so PdfViewer's pageTheme prop keeps a stable reference across
  // unrelated re-renders (e.g. text selection state changes).
  const pageTheme = useMemo(() => themeToPageColors(activeTheme), [activeTheme]);

  useEffect(() => { saveSelectedThemeId(themeId); }, [themeId]);
  useEffect(() => { saveCustomThemes(customThemes); }, [customThemes]);

  const handleAddCustomTheme = (draft: { name: string; background: string; foreground: string }) => {
    const theme: ReaderTheme = { id: `custom-${Date.now()}`, custom: true, ...draft };
    setCustomThemes((list) => [...list, theme]);
    setThemeId(theme.id);
  };

  const handleDeleteCustomTheme = (id: string) => {
    setCustomThemes((list) => list.filter((t) => t.id !== id));
    if (themeId === id) setThemeId(PRESET_THEMES[0].id);
  };

  // Loaded PDF document (for sidebars)
  const [pdfDoc, setPdfDoc] = useState<PDFDocumentProxy | null>(null);

  // Patch the pet context with the current page / selected text so the
  // literature agent can act on a specific paragraph.
  useEffect(() => {
    const cur = usePetContextStore.getState().context;
    if (cur && cur.page === 'reader' && cur.objectId === paperId) {
      usePetContextStore.getState().setContext({
        ...cur,
        pageNum: currentPage,
        selectedText: toolbarSelection?.text || cur.selectedText,
      });
    }
  }, [currentPage, toolbarSelection, paperId]);

  const drawingStorageKey = `siku.reader.strokes.${paperId}`;

  // Which paper the strokes state currently belongs to. ReaderView is keyed
  // by paperId (see ReaderPage below), so a paper switch remounts the whole
  // tree and this never triggers in practice — it stays as a defensive guard
  // against the strokes of one paper leaking into another.
  const strokesPaperRef = useRef(paperId);

  // Initialize strokes lazily from localStorage. Doing this in the useState
  // initializer (instead of a load effect) avoids a mount race where the
  // save effect below would overwrite the stored strokes with [] before the
  // loaded value is applied.
  const [strokes, setStrokes] = useState<Stroke[]>(() => {
    try {
      const raw = localStorage.getItem(drawingStorageKey);
      if (raw) return JSON.parse(raw) as Stroke[];
    } catch { /* ignore corrupt data */ }
    return [];
  });

  // Combined load/save: when the paper changes, load the new paper's strokes
  // (and skip saving the stale ones); otherwise persist on every change.
  useEffect(() => {
    if (strokesPaperRef.current !== paperId) {
      strokesPaperRef.current = paperId;
      try {
        const raw = localStorage.getItem(drawingStorageKey);
        setStrokes(raw ? (JSON.parse(raw) as Stroke[]) : []);
      } catch {
        setStrokes([]);
      }
      return; // do not write the previous paper's strokes into this key
    }
    try {
      localStorage.setItem(drawingStorageKey, JSON.stringify(strokes));
    } catch { /* ignore storage errors */ }
  }, [strokes, drawingStorageKey, paperId]);

  // Close the "more" dropdown when clicking outside.
  useEffect(() => {
    if (!moreOpen) return;
    const onClick = (e: MouseEvent) => {
      if (moreRef.current && !moreRef.current.contains(e.target as Node)) {
        setMoreOpen(false);
      }
    };
    document.addEventListener('click', onClick, true);
    return () => document.removeEventListener('click', onClick, true);
  }, [moreOpen]);

  useEffect(() => {
    if (!moreOpen) return;
    let active = true;
    paperLayoutSummary(paperId)
      .then((summary) => { if (active) setLayoutSummary(summary); })
      .catch(() => { if (active) setLayoutSummary(null); });
    return () => { active = false; };
  }, [moreOpen, paperId]);

  // Close the left-sidebar picker dropdown when clicking outside.
  useEffect(() => {
    if (!sideMenuOpen) return;
    const onClick = (e: MouseEvent) => {
      if (sideMenuRef.current && !sideMenuRef.current.contains(e.target as Node)) {
        setSideMenuOpen(false);
      }
    };
    document.addEventListener('click', onClick, true);
    return () => document.removeEventListener('click', onClick, true);
  }, [sideMenuOpen]);

  // Close zoom menu when clicking outside.
  useEffect(() => {
    if (!zoomMenuOpen) return;
    const onClick = (e: MouseEvent) => {
      if (zoomMenuRef.current && !zoomMenuRef.current.contains(e.target as Node)) {
        setZoomMenuOpen(false);
      }
    };
    document.addEventListener('click', onClick, true);
    return () => document.removeEventListener('click', onClick, true);
  }, [zoomMenuOpen]);

  const handleJumpToSnippet = (snippet: { pageIndex: number; yRatio: number; xRatio: number; heightRatio: number; widthRatio: number; rects?: SnippetRect[]; segments?: { pageIndex: number; rects: SnippetRect[] }[] }) => {
    // Multi-segment snippets highlight every segment on its own page.
    if (snippet.segments && snippet.segments.length > 0) {
      setHighlightTarget(snippet.segments.map((s) => ({ pageIndex: s.pageIndex, rects: s.rects })));
    } else {
      const rects = snippet.rects && snippet.rects.length > 0
        ? snippet.rects
        : [{ xRatio: snippet.xRatio, yRatio: snippet.yRatio, widthRatio: snippet.widthRatio, heightRatio: snippet.heightRatio }];
      setHighlightTarget([{ pageIndex: snippet.pageIndex, rects }]);
    }
    pdfViewerRef.current?.jumpToPage(snippet.pageIndex);
  };

  // ── Dual-pane (对照) anchoring ──
  // Lazy-load anchored paragraphs when the pane first opens.
  useEffect(() => {
    if (panel !== 'compare' || compareParagraphs || compareError) return;
    paperGetParagraphs(paperId)
      .then(setCompareParagraphs)
      .catch((e) => setCompareError(String(e)));
  }, [panel, paperId, compareParagraphs, compareError]);

  // Highlights are mode-specific. Switching views must clear the previous
  // mode's anchor/overlay so an orange HTML paragraph box cannot sit next to a
  // blue Markdown block box.
  useEffect(() => {
    setSelectedBlockIds([]);
    setMergeDialogOpen(false);
    setHighlightTarget(null);
    if (compareView === 'layout') {
      setActiveParagraph(null);
    } else {
      setActiveLayoutBlockId(null);
    }
  }, [compareView]);

  // Load the cached AI layout when the optional Markdown view is selected.
  // Dependencies intentionally exclude `layout`: setting the loaded layout must
  // not re-run this effect and cancel its own timeout.
  useEffect(() => {
    if (panel !== 'compare' || compareView !== 'layout') return;
    const request = ++layoutCacheReq.current;
    let timer: number | undefined;
    setLayoutLoading(true);
    setLayoutError(null);
    const timeout = new Promise<never>((_, reject) => {
      timer = window.setTimeout(() => reject(new Error('读取缓存超时（8 秒）')), 8000);
    });
    Promise.race([paperLayoutGet(paperId), timeout])
      .then((value) => {
        if (layoutCacheReq.current === request) setLayout(value);
      })
      .catch((e) => {
        if (layoutCacheReq.current === request) {
          setLayoutError(String(e).replace(/^Error:\s*/, ''));
        }
      })
      .finally(() => {
        if (timer !== undefined) window.clearTimeout(timer);
        if (layoutCacheReq.current === request) setLayoutLoading(false);
      });
    return () => {
      if (layoutCacheReq.current === request) layoutCacheReq.current += 1;
      if (timer !== undefined) window.clearTimeout(timer);
      setLayoutLoading(false);
    };
  }, [panel, compareView, paperId]);

  // The backend emits one event after each page; append it immediately so the
  // Markdown pane can render while later pages are still being generated.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let unlistenStart: (() => void) | undefined;
    void listen<PaperLayoutStartEvent>('paper:layout-start', (event) => {
      const e = event.payload;
      if (e.paper_id !== paperId) return;
      setLayoutRun({ model: e.model, total: e.total, startedAt: Date.now() });
      setLayoutProgress({ done: e.done, total: e.total });
    }).then((un) => {
      if (disposed) un();
      else unlistenStart = un;
    });
    let unlistenEnd: (() => void) | undefined;
    void listen<PaperLayoutEndEvent>('paper:layout-end', (event) => {
      const e = event.payload;
      if (e.paper_id !== paperId) return;
      setLayoutGenerating(false);
      setLayoutCancelling(false);
      setLayoutProgress({ done: e.done, total: e.total });
      // The end event is emitted just before the final DB metadata update;
      // refresh shortly after so a completed run replaces the partial cache.
      if (e.status === 'done' || e.status === 'partial') {
        window.setTimeout(() => {
          void paperLayoutGet(paperId).then(setLayout).catch(() => {});
        }, 300);
      }
    }).then((un) => {
      if (disposed) un();
      else unlistenEnd = un;
    });
    let unlistenStream: (() => void) | undefined;
    void listen<PaperLayoutStreamEvent>('paper:layout-stream', (event) => {
      const e = event.payload;
      if (e.paper_id !== paperId) return;
      setLayoutStreams((prev) => {
        const current = prev[e.page] ?? { reasoning: '', content: '', kind: '', elapsedMs: 0 };
        return {
          ...prev,
          [e.page]: {
            reasoning: e.kind === 'reasoning-delta' ? current.reasoning + e.delta : current.reasoning,
            content: e.kind === 'content-delta' ? current.content + e.delta : current.content,
            kind: e.kind,
            elapsedMs: e.elapsed_ms || current.elapsedMs,
          },
        };
      });
    }).then((un) => {
      if (disposed) un();
      else unlistenStream = un;
    });
    void listen<PaperLayoutPageEvent>('paper:layout-page', (event) => {
      const e = event.payload;
      if (e.paper_id !== paperId) return;
      setLayout((prev) => {
        const base: PaperLayout = prev ?? {
          paper_id: e.paper_id,
          model: e.model,
          prompt_version: e.prompt_version,
          frontmatter: {},
          pages: [],
        };
        const pages = [...base.pages.filter((p) => p.page !== e.layout.page), e.layout]
          .sort((a, b) => a.page - b.page);
        return {
          ...base,
          model: e.model || base.model,
          prompt_version: e.prompt_version || base.prompt_version,
          frontmatter: { ...base.frontmatter, ...e.frontmatter },
          pages,
          complete: false,
        };
      });
      setLayoutProgress({ done: e.done, total: e.total });
    }).then((un) => {
      if (disposed) un();
      else unlisten = un;
    });
    return () => {
      disposed = true;
      unlisten?.();
      unlistenStart?.();
      unlistenEnd?.();
      unlistenStream?.();
    };
  }, [paperId]);

  const detectLayoutBodyEnd = useCallback(async (): Promise<number | null> => {
    const total = totalPages > 0 ? totalPages : (paper?.page_count ?? 0);
    if (total <= 0) return null;
    const first = Math.max(1, Math.floor(total * 0.3));
    for (let page = first; page <= total; page++) {
      const content = await pdfViewerRef.current?.getPageTextContent(page);
      if (!content) continue;
      const text = content.items.map((item) => item.str).join(' ').toLowerCase();
      const head = text.slice(0, 900);
      if (/(^|\s)(references|bibliography|参考文献)(\s|$)/.test(head) || /(^|\s)(appendix|appendices|附录)(\s|$)/.test(head)) {
        return page - 1;
      }
    }
    return null;
  }, [totalPages, paper?.page_count]);

  const openLayoutScope = useCallback((force: boolean) => {
    setLayoutScopeForce(force);
    setShowLayoutScope(true);
  }, []);

  const handleGenerateLayout = useCallback(() => {
    openLayoutScope(false);
  }, [openLayoutScope]);

  const handleStartLayoutScope = useCallback(async (pages: number[], immersive = false, mode: 'normal' | 'strict' = 'normal', concurrency = 2) => {
    setShowLayoutScope(false);
    setLayoutGenerating(true);
    setLayoutCancelling(false);
    setLayoutError(null);
    setLayoutProgress({ done: 0, total: pages.length });
    setLayoutRun(null);
    setLayoutStreams({});
    setLayoutRunOpen(true);
    setActiveLayoutBlockId(null);
    try {
      const effectiveConcurrency = mode === 'strict' ? 1 : Math.max(1, Math.min(50, concurrency));
      const value = await paperLayoutGenerate(
        paperId,
        layoutScopeForce,
        pages,
        mode === 'strict',
        effectiveConcurrency,
      );
      setLayout(value);
      if (immersive && value) {
        setPanel('compare');
        setCompareView('layout');
        setReadingMode(true);
      }
    } catch (e) {
      const msg = String(e).replace(/^Error:\s*/, '');
      setLayoutError(msg.toLowerCase().includes('cancelled') ? '已中止，已生成页面已保留' : msg);
    } finally {
      setLayoutGenerating(false);
      setLayoutCancelling(false);
    }
  }, [paperId, layoutScopeForce]);

  const handleRegenerateAll = useCallback(async () => {
    if (layout?.pages.some((p) => p.blocks.some((b) => b.edited))) {
      const ok = await confirm('当前版式包含手动修改，重新生成会覆盖这些修改。是否继续？', '重新生成全部');
      if (!ok) return;
    }
    openLayoutScope(true);
  }, [layout, confirm, openLayoutScope]);

  const runLayoutPages = useCallback(async (pages: number[]) => {
    const unique = [...new Set(pages)];
    if (unique.length === 0) return;
    const edited = unique.filter((page) => layout?.pages.find((p) => p.page === page)?.blocks.some((b) => b.edited));
    if (edited.length > 0) {
      const ok = await confirm(
        `第 ${edited.join('、')} 页包含手动修改，重新生成会覆盖这些修改。是否继续？`,
        '重新生成页面',
      );
      if (!ok) return;
    }
    layoutGeneratingRef.current = true;
    setLayoutGenerating(true);
    setLayoutCancelling(false);
    setLayoutError(null);
    setLayoutRunOpen(true);
    setLayoutProgress({ done: 0, total: unique.length });
    setLayoutPageGenerating((prev) => {
      const next = { ...prev };
      for (const page of unique) next[page] = true;
      return next;
    });
    // Optimistically remove the red failure card while the page is being
    // retried. The result will restore it if the retry fails again.
    setLayout((prev) => prev ? {
      ...prev,
      pages: prev.pages.map((p) => unique.includes(p.page) ? { ...p, error: null } : p),
    } : prev);
    try {
      setLayout(await paperLayoutGenerate(paperId, true, unique));
    } catch (e) {
      setLayoutError(String(e).replace(/^Error:\s*/, ''));
      // The optimistic retry state cleared the red card; restore the
      // previous page errors if the command itself failed before returning a
      // page result.
      setLayout((prev) => prev ? {
        ...prev,
        pages: prev.pages.map((p) => {
          const before = layout?.pages.find((b) => b.page === p.page);
          return unique.includes(p.page) && !p.error && before?.error
            ? { ...p, error: before.error }
            : p;
        }),
      } : prev);
    } finally {
      layoutGeneratingRef.current = false;
      setLayoutGenerating(false);
      setLayoutPageGenerating((prev) => {
        const next = { ...prev };
        for (const page of unique) delete next[page];
        return next;
      });
      const next = layoutRetryQueueRef.current.splice(0);
      setLayoutQueuedPages([]);
      if (next.length > 0) void runLayoutPagesRef.current(next);
    }
  }, [paperId, layout, confirm]);

  useEffect(() => {
    runLayoutPagesRef.current = runLayoutPages;
  }, [runLayoutPages]);

  const requestLayoutRetry = useCallback((pages: number[]) => {
    const unique = [...new Set(pages)];
    if (unique.length === 0) return;
    if (layoutGeneratingRef.current) {
      const merged = [...new Set([...layoutRetryQueueRef.current, ...unique])];
      layoutRetryQueueRef.current = merged;
      setLayoutQueuedPages(merged);
      return;
    }
    void runLayoutPagesRef.current(unique);
  }, []);

  const handleRegeneratePage = useCallback((page: number) => {
    requestLayoutRetry([page]);
  }, [requestLayoutRetry]);

  const handleRetryAllFailed = useCallback((pages: number[]) => {
    requestLayoutRetry(pages);
  }, [requestLayoutRetry]);

  const handleCancelLayout = useCallback(async () => {
    setLayoutCancelling(true);
    setLayout((prev) => (prev ? { ...prev, complete: false } : prev));
    try {
      await paperLayoutCancel(paperId);
      // The command only enqueues the abort; do not leave the hint stuck if
      // the generate promise settles through a different path (or not at all).
      setLayoutCancelling(false);
    } catch (e) {
      setLayoutError(String(e).replace(/^Error:\s*/, ''));
      setLayoutCancelling(false);
    }
  }, [paperId]);

  const handleLayoutBlockClick = useCallback((block: PaperLayoutBlock, _width: number, _height: number) => {
    setActiveLayoutBlockId(block.id);
    const entries = new Map<number, { xRatio: number; yRatio: number; widthRatio: number; heightRatio: number }[]>();
    for (const part of blockPartEntries(block)) {
      const page = layout?.pages.find((p) => p.page === part.page);
      if (!page) continue;
      const [x0, y0, x1, y1] = part.bbox;
      const rects = entries.get(part.page) ?? [];
      rects.push({
        xRatio: (x0 + x1) / 2 / page.width,
        yRatio: 1 - (y0 + y1) / 2 / page.height,
        widthRatio: (x1 - x0) / page.width,
        heightRatio: (y1 - y0) / page.height,
      });
      entries.set(part.page, rects);
    }
    const target = [...entries.entries()]
      .sort(([a], [b]) => (a === block.page ? -1 : b === block.page ? 1 : 0))
      .map(([pageIndex, rects]) => ({ pageIndex, rects }));
    const paint = () => setHighlightTarget(target);
    paint();
    pdfViewerRef.current?.scrollToAnchor(block.page, Math.max(...block.bbox.slice(1)), { align: 'center' });
    if (layoutHighlightTimer.current !== undefined) window.clearTimeout(layoutHighlightTimer.current);
    // The target page may still be mounting/rendering when the first paint is
    // requested; re-apply once after the scroll settles.
    layoutHighlightTimer.current = window.setTimeout(paint, 220);
  }, [layout]);

  const layoutFlows = useMemo(() => buildLayoutFlows(layout), [layout]);

  const applyFlowTranslation = useCallback((item: LayoutTranslationItem, content: string) => {
    setLayoutTranslations((prev) => {
      const next = { ...prev };
      if (!item.blocks || item.blocks.length <= 1) {
        if (item.blocks?.[0]) next[item.blocks[0].id] = content;
        else next[item.id] = content;
        return next;
      }
      for (const block of item.blocks) delete next[block.id];
      const segments = splitFlowTranslation(content, item.blocks);
      if (item.blocks.every((b) => segments[b.id])) {
        for (const block of item.blocks) next[block.id] = segments[block.id];
      } else {
        next[item.blocks[0].id] = content;
      }
      return next;
    });
  }, []);

  const flowItemKnown = useCallback((item: LayoutTranslationItem, known: Record<string, string>) => {
    if (item.blocks && item.blocks.length > 0) return item.blocks.every((b) => known[b.id] != null);
    return known[item.id] != null;
  }, []);

  const selectedLayoutBlocks = useMemo(() => {
    if (!layout || selectedBlockIds.length === 0) return [];
    const all = layout.pages.flatMap((page) => page.blocks);
    return selectedBlockIds
      .map((id) => all.find((b) => b.id === id))
      .filter((b): b is PaperLayoutBlock => !!b)
      .sort((a, b) => a.page - b.page || a.order - b.order)
      .slice(0, 2);
  }, [layout, selectedBlockIds]);

  const toggleBlockSelection = useCallback((blockId: string) => {
    setMergeError(null);
    setSelectedBlockIds((prev) => {
      if (prev.includes(blockId)) return prev.filter((id) => id !== blockId);
      if (prev.length >= 2) return prev;
      return [...prev, blockId];
    });
  }, []);

  const clearBlockSelection = useCallback(() => {
    setSelectedBlockIds([]);
    setMergeDialogOpen(false);
    setMergeError(null);
  }, []);

  useEffect(() => {
    if (selectedBlockIds.length === 0) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') clearBlockSelection();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [selectedBlockIds.length, clearBlockSelection]);

  const handleConfirmMerge = useCallback(async () => {
    if (selectedLayoutBlocks.length !== 2) return;
    const survivor = selectedLayoutBlocks[1];
    setMergeBusy(true);
    setMergeError(null);
    try {
      await paperLayoutMergeBlocks(paperId, selectedLayoutBlocks.map((b) => b.id), survivor.id);
      const next = await paperLayoutGet(paperId);
      if (!next) throw new Error('合并后无法读取布局');
      setLayout(next);
      setLayoutTranslations((prev) => {
        const out = { ...prev };
        for (const block of selectedLayoutBlocks) delete out[block.id];
        return out;
      });
      void paperLayoutTranslationsClear(paperId, selectedLayoutBlocks.map((b) => b.id), translateTargetLang);
      setSelectedBlockIds([]);
      setMergeDialogOpen(false);
      setActiveLayoutBlockId(survivor.id);
    } catch (e) {
      setMergeError(String(e).replace(/^Error:\s*/, ''));
    } finally {
      setMergeBusy(false);
    }
  }, [paperId, selectedLayoutBlocks]);

  const handleUnmergeBlock = useCallback(async (block: PaperLayoutBlock) => {
    const ok = await confirm('取消合并后会恢复为两个独立段落。是否继续？', '取消合并');
    if (!ok) return;
    try {
      await paperLayoutUnmergeBlock(paperId, block.id);
      const next = await paperLayoutGet(paperId);
      if (!next) throw new Error('取消合并后无法读取布局');
      setLayout(next);
      setLayoutTranslations((prev) => {
        const out = { ...prev };
        delete out[block.id];
        return out;
      });
      void paperLayoutTranslationsClear(paperId, [block.id], translateTargetLang);
      setActiveLayoutBlockId(null);
    } catch (e) {
      await alert(String(e).replace(/^Error:\s*/, ''), { title: '取消合并', kind: 'error' });
    }
  }, [paperId, confirm]);

  const handlePreviewLine = useCallback(async (page: number, bbox: [number, number, number, number] | null) => {
    if (!bbox) { setHighlightTarget(null); return; }
    try {
      const pdfPage = await pdfDoc?.getPage(page);
      if (!pdfPage) return;
      const viewport = pdfPage.getViewport({ scale: 1 });
      const [x0, y0, x1, y1] = bbox;
      setHighlightTarget([{
        pageIndex: page,
        rects: [{
          xRatio: (x0 + x1) / 2 / viewport.width,
          yRatio: 1 - (y0 + y1) / 2 / viewport.height,
          widthRatio: (x1 - x0) / viewport.width,
          heightRatio: (y1 - y0) / viewport.height,
        }],
      }]);
    } catch {
      // preview is best-effort
    }
  }, [pdfDoc]);

  const handleSplitBlock = useCallback(async (page: number, block: PaperLayoutBlock, splitBeforeSourceId: string) => {
    try {
      await paperLayoutSplitBlock(paperId, page, block.id, splitBeforeSourceId);
      const data = await paperLayoutGet(paperId).catch(() => null);
      setLayout(data);
    } catch (e) {
      setLayoutError(String(e).replace(/^Error:\s*/, ''));
    }
  }, [paperId]);

  const handleUndoSplit = useCallback(async (page: number, block: PaperLayoutBlock) => {
    if (!block.split_group_id) return;
    try {
      await paperLayoutUndoSplit(paperId, page, block.split_group_id);
      const data = await paperLayoutGet(paperId).catch(() => null);
      setLayout(data);
    } catch (e) {
      setLayoutError(String(e).replace(/^Error:\s*/, ''));
    }
  }, [paperId]);

  const handleSplitFlow = useCallback(async (block: PaperLayoutBlock) => {
    const ok = await confirm('将当前块从自动语义段中拆出？译文的整段分组会随之失效。', '拆分语义段');
    if (!ok) return;
    const members = layoutFlows.find((f) => f.blocks.some((b) => b.id === block.id))?.blocks ?? [block];
    try {
      await paperLayoutSplitFlow(paperId, block.id);
      const next = await paperLayoutGet(paperId);
      if (next) setLayout(next);
      setLayoutTranslations((prev) => {
        const out = { ...prev };
        for (const b of members) delete out[b.id];
        return out;
      });
      void paperLayoutTranslationsClear(paperId, members.map((b) => b.id), translateTargetLang);
    } catch (e) {
      await alert(String(e).replace(/^Error:\s*/, ''), { title: '拆分语义段', kind: 'error' });
    }
  }, [paperId, confirm, layoutFlows]);

  const handleReprocessIndex = useCallback(async () => {
    try {
      const result = await paperReprocessIndex(paperId);
      await alert(`已重建索引：${result.chunks} 个 chunk，${result.figures} 个图表。`, { title: '重建索引', kind: 'success' });
    } catch (e) {
      await alert(String(e).replace(/^Error:\s*/, ''), { title: '重建索引', kind: 'error' });
    }
  }, [paperId]);

  const handleLayoutFieldClick = useCallback((
    _field: string,
    bbox: [number, number, number, number] | null,
    page: number,
    width: number,
    height: number,
  ) => {
    if (!bbox || !width || !height) return;
    const [x0, y0, x1, y1] = bbox;
    const rect = {
      xRatio: (x0 + x1) / 2 / width,
      yRatio: 1 - (y0 + y1) / 2 / height,
      widthRatio: (x1 - x0) / width,
      heightRatio: (y1 - y0) / height,
    };
    setHighlightTarget([{ pageIndex: page, rects: [rect] }]);
    pdfViewerRef.current?.scrollToAnchor(page, y1, { align: 'center' });
  }, []);

  // ── 对照面板全文翻译 ──
  useEffect(() => {
    localStorage.setItem('siku.translation.concurrency', String(translationConcurrency));
  }, [translationConcurrency]);

  useEffect(() => {
    localStorage.setItem('siku.reader.compareMode', transMode);
  }, [transMode]);

  // 目标语言变化：已加载的译文全部失效（缓存键含语言），下次按需重新预热。
  useEffect(() => {
    transWarmedRef.current = false;
    setTranslations({});
    setTransErrors({});
    setLayoutTranslations({});
    setLayoutTransErrors({});
    let cancelled = false;
    paperLayoutTranslationsGet(paperId, translateTargetLang)
      .then((stored) => {
        if (cancelled || Object.keys(stored).length === 0) return;
        setLayoutTranslations((prev) => ({ ...stored, ...prev }));
      })
      .catch(() => {});
    return () => { cancelled = true; };
  }, [paperId, translateTargetLang]);

  // 译文/双语模式下先从本地缓存预热，不触发任何模型调用。
  useEffect(() => {
    if (panel !== 'compare' || !compareParagraphs || transMode === 'orig') return;
    if (transWarmedRef.current) return;
    transWarmedRef.current = true;
    let stale = false;
    translationLookupCached(compareParagraphs.map((p) => p.text), translateTargetLang)
      .then((cached) => {
        if (stale) return;
        const map: Record<number, string> = {};
        cached.forEach((t, i) => {
          if (t != null) map[i] = t;
        });
        setTranslations(map);
      })
      .catch(() => {});
    return () => {
      stale = true;
    };
  }, [panel, compareParagraphs, transMode, translateTargetLang]);

  // 离开页面（含切换论文）时摘掉批次事件监听；后台批次继续跑完落缓存。
  useEffect(() => () => {
    transUnlistenRef.current?.();
    layoutTransUnlistenRef.current?.();
  }, []);

  const handleTranslateAll = async (indices?: number[], concurrency = translationConcurrency) => {
    if (!compareParagraphs) return;
    if (transRunning) {
      void translationCancelBatch(transRequestId);
      return;
    }
    const selected = indices ?? compareParagraphs.map((_, i) => i);
    const items = selected
      .filter((i) => compareParagraphs[i])
      .map((i) => ({ index: i, text: compareParagraphs[i].text }));
    if (items.length === 0) return;
    const missing = items.filter((item) => translations[item.index] == null).length;
    if (missing === 0) {
      if (transMode === 'orig') setTransMode('bilingual');
      return;
    }

    setTransRunning(true);
    setTransErrors({});
    setTransProgress({ done: items.length - missing, total: items.length });
    beginTranslationTask(transRequestId, paperId, `翻译 · ${paper?.title ?? '论文'}`, items.length, 'text');
    const unlisten = await listen<TranslationBatchEvent>('translation:batch-event', (event) => {
      const e = event.payload;
      if (e.request_id !== transRequestId) return;
      if ((e.type === 'item' || e.type === 'item-error') && e.index != null) {
        const globalIndex = items[e.index]?.index;
        if (globalIndex == null) return;
        if (e.type === 'item') {
          setTranslations((prev) => ({ ...prev, [globalIndex]: e.content ?? '' }));
        } else {
          setTransErrors((prev) => ({ ...prev, [globalIndex]: e.content ?? '翻译失败' }));
        }
        setTransProgress((p) => (p ? { ...p, done: p.done + 1 } : p));
      } else if (e.type === 'done') {
        setTransRunning(false);
        setTransProgress(null);
      }
    });
    transUnlistenRef.current = unlisten;
    if (transMode === 'orig') setTransMode('bilingual');
    try {
      await translationTranslateBatch(
        items.map((item) => item.text),
        translateTargetLang,
        transRequestId,
        paperId,
        paper?.title,
        items.map((item) => `text:${item.index}`),
        'text',
        concurrency,
      );
    } catch (err) {
      failTranslationTask(transRequestId, `翻译失败: ${err}`);
      await alert(`全文翻译失败: ${err}`, { title: '全文翻译', kind: 'error' });
    } finally {
      setTransRunning(false);
      setTransProgress(null);
      transUnlistenRef.current?.();
      transUnlistenRef.current = null;
    }
  };

  const textTranslateCountFor = useCallback((startPage: number, endPage: number) => (
    compareParagraphs?.filter((p) => p.page >= startPage && p.page <= endPage).length ?? 0
  ), [compareParagraphs]);

  const handleStartTextTranslation = useCallback((startPage: number, endPage: number, concurrency: number) => {
    const indices = (compareParagraphs ?? [])
      .map((p, i) => (p.page >= startPage && p.page <= endPage ? i : -1))
      .filter((i) => i >= 0);
    setTranslationConcurrency(concurrency);
    void handleTranslateAll(indices, concurrency);
  }, [compareParagraphs, handleTranslateAll]);

  const layoutTranslationItems = useMemo(() => {
    if (!layout) return [] as LayoutTranslationItem[];
    const skipped = new Set(['code', 'formula', 'metadata', 'page-header', 'page-footer']);
    const items: LayoutTranslationItem[] = layoutFlows
      .filter((flow) => flow.sourceText.trim().length > 0)
      .map((flow) => ({
        id: `flow:${flow.id}`,
        text: flow.sourceText,
        blocks: flow.blocks,
      }));
    const flowIds = new Set(layoutFlows.flatMap((flow) => flow.blocks.map((b) => b.id)));
    for (const page of layout.pages) {
      for (const block of page.blocks) {
        if (!block.visible || skipped.has(block.type) || !block.source_text.trim()) continue;
        if (flowIds.has(block.id)) continue;
        // Tables are translated cell-by-cell from their block action; sending
        // the flattened source through the generic batch would replace the
        // Markdown table with plain prose.
        if (block.type === 'table') continue;
        items.push({ id: block.id, text: block.source_text, blocks: [block] });
      }
    }
    const title = layout.frontmatter.title?.raw?.trim();
    if (title) items.unshift({ id: '__title__', text: title });
    return items;
  }, [layout, layoutFlows]);

  // Recover a persisted translation batch after the reader remounts. Live
  // progress still arrives via translation:batch-event; this snapshot fills
  // completed items and reattach progress for jobs that are still running.
  useEffect(() => {
    let cancelled = false;
    let timer: number | undefined;
    const load = async () => {
      try {
        const job = await translationJobGet(paperId);
        if (cancelled || !job) return;
        if (job.status === 'running') {
          setTransRunning(true);
          setTransProgress({ done: job.done, total: job.total });
        } else {
          setTransRunning(false);
          setTransProgress(null);
        }
        if (job.kind === 'text') {
          const next: Record<number, string> = {};
          for (const item of job.items) {
            if (item.status !== 'done' || !item.translated_text) continue;
            const m = /^text:(\d+)$/.exec(item.item_key);
            if (m) next[Number(m[1])] = item.translated_text;
          }
          if (Object.keys(next).length) setTranslations((prev) => ({ ...prev, ...next }));
        } else if (job.kind === 'layout') {
          for (const item of job.items) {
            if (item.status !== 'done' || !item.translated_text) continue;
            const target = layoutTranslationItems.find((i) => i.id === item.item_key);
            if (target) applyFlowTranslation(target, item.translated_text);
          }
        }
        if (job.status === 'running') timer = window.setTimeout(load, 1500);
      } catch {
        // Task-center status is still available if the snapshot read fails.
      }
    };
    void load();
    return () => { cancelled = true; if (timer !== undefined) window.clearTimeout(timer); };
  }, [paperId, layoutTranslationItems, applyFlowTranslation]);

  const translationSections = useMemo(() => getLayoutSections(layout), [layout]);
  const translationCountFor = useCallback((scope: TranslationScope, skipReferences: boolean, skipAppendix: boolean, selectedSections: string[] = []) => (
    layoutTranslationItemsFor(layout, scope, skipReferences, skipAppendix, currentPage, selectedSections).length
  ), [layout, currentPage]);

  // 译文/双语模式下预热 Markdown block 的本地缓存，不调用模型。
  useEffect(() => {
    if (panel !== 'compare' || compareView !== 'layout' || transMode === 'orig' || layoutTranslationItems.length === 0) return;
    let stale = false;
    translationLookupCached(
      layoutTranslationItems.map((item) => translationRequestText(item)),
      translateTargetLang,
    )
      .then((cached) => {
        if (stale) return;
        cached.forEach((t, i) => {
          if (t != null) applyFlowTranslation(layoutTranslationItems[i], t);
        });
      })
      .catch(() => {});
    return () => { stale = true; };
  }, [panel, compareView, transMode, translateTargetLang, layoutTranslationItems, applyFlowTranslation]);

  const translateTableBlock = async (block: PaperLayoutBlock, force: boolean, concurrency = translationConcurrency): Promise<string> => {
    const table = parseMarkdownTable(block.markdown);
    if (!table) throw new Error('表格 Markdown 解析失败');
    const cells = collectTableCells(table);
    const map: Record<string, string> = {};
    const batches: typeof cells[] = [];
    for (let i = 0; i < cells.length; i += 30) batches.push(cells.slice(i, i + 30));
    let cursor = 0;
    const workers = Array.from(
      { length: Math.min(Math.max(1, Math.min(50, concurrency)), batches.length) },
      async () => {
        while (true) {
          const index = cursor++;
          if (index >= batches.length) return;
          const output = await translationTranslateTableCells(batches[index], translateTargetLang, force);
          for (const item of output) map[item.key] = item.text;
        }
      },
    );
    await Promise.all(workers);
    let translated = applyTableTranslations(table, map);
    if (cells.some((c) => map[c.key] == null)) {
      translated = await translateTableCells(table, (text) =>
        translateText(text, null, translateTargetLang, force),
        concurrency,
      );
    }
    return renderMarkdownTable(translated);
  };

  const handleTranslateLayout = async (itemsArg?: LayoutTranslationItem[], concurrency = translationConcurrency) => {
    if (!layout) return;
    if (transRunning) {
      void translationCancelBatch(layoutTransRequestId);
      return;
    }
    const items = itemsArg ?? layoutTranslationItems;
    // "Translate all" must also cover tables, but tables go through the
    // cell-structured JSON path rather than the generic text batch.
    if (itemsArg === undefined && layout) {
      const tableBlocks = layout.pages
        .flatMap((p) => p.blocks)
        .filter((b) => b.visible && b.type === 'table' && !layoutTranslations[b.id]);
      let translatedAnyTable = false;
      for (const block of tableBlocks) {
        setLayoutBlockTranslating((prev) => ({ ...prev, [block.id]: true }));
        try {
          const translated = await translateTableBlock(block, false, translationConcurrency);
          setLayoutTranslations((prev) => ({ ...prev, [block.id]: translated }));
          void paperLayoutTranslationSet(paperId, block.id, translateTargetLang, translated);
          translatedAnyTable = true;
        } catch (err) {
          setLayoutTransErrors((prev) => ({ ...prev, [block.id]: String(err) }));
        } finally {
          setLayoutBlockTranslating((prev) => {
            const next = { ...prev };
            delete next[block.id];
            return next;
          });
        }
      }
      if (translatedAnyTable && transMode === 'orig') setTransMode('bilingual');
    }
    if (items.length === 0) return;
    const known = layoutTranslations;
    const missingNow = items.filter((item) => !flowItemKnown(item, known));
    if (missingNow.length === 0) {
      if (transMode === 'orig') setTransMode('bilingual');
      return;
    }
    const cached = await translationLookupCached(items.map((item) => translationRequestText(item)), translateTargetLang).catch(() => []);
    if (cached.some((v) => v != null)) {
      cached.forEach((t, i) => { if (t != null) applyFlowTranslation(items[i], t); });
      // Re-read state after the async cache write settles is not needed for
      // starting the batch; the event handler fills any still-missing items.
    }
    const missing = items.filter((item) => !flowItemKnown(item, known));
    if (missing.length === 0) {
      if (transMode === 'orig') setTransMode('bilingual');
      return;
    }
    const texts = items.map((item) => translationRequestText(item));
    setTransRunning(true);
    setLayoutTransErrors({});
    setTransProgress({ done: items.length - missing.length, total: items.length });
    beginTranslationTask(layoutTransRequestId, paperId, `翻译 · ${paper?.title ?? '论文'}`, items.length, 'layout');
    const unlisten = await listen<TranslationBatchEvent>('translation:batch-event', (event) => {
      const e = event.payload;
      if (e.request_id !== layoutTransRequestId) return;
      if ((e.type === 'item' || e.type === 'item-error') && e.index != null) {
        const item = items[e.index];
        if (!item) return;
        if (e.type === 'item') {
          applyFlowTranslation(item, e.content ?? '');
        } else {
          const errorId = item.blocks?.[0]?.id ?? item.id;
          setLayoutTransErrors((prev) => ({ ...prev, [errorId]: e.content ?? '翻译失败' }));
        }
        setTransProgress((p) => (p ? { ...p, done: p.done + 1 } : p));
      } else if (e.type === 'done') {
        setTransRunning(false);
        setTransProgress(null);
      }
    });
    layoutTransUnlistenRef.current = unlisten;
    if (transMode === 'orig') setTransMode('bilingual');
    try {
      await translationTranslateBatch(texts, translateTargetLang, layoutTransRequestId, paperId, paper?.title, items.map((item) => item.id), 'layout', concurrency);
    } catch (err) {
      failTranslationTask(layoutTransRequestId, `翻译失败: ${err}`);
      await alert(`Markdown 翻译失败: ${err}`, { title: 'Markdown 翻译', kind: 'error' });
    } finally {
      setTransRunning(false);
      setTransProgress(null);
      layoutTransUnlistenRef.current?.();
      layoutTransUnlistenRef.current = null;
    }
  };

  const handleStartScopeTranslation = (
    scope: TranslationScope,
    skipReferences: boolean,
    skipAppendix: boolean,
    selectedSections: string[],
    concurrency: number,
  ) => {
    setTranslationScope(scope);
    const items = layoutTranslationItemsFor(layout, scope, skipReferences, skipAppendix, currentPage, selectedSections);
    setTranslationConcurrency(concurrency);
    void handleTranslateLayout(items, concurrency);
  };

  const handleTranslateParagraph = async (index: number, force: boolean) => {
    const p = compareParagraphs?.[index];
    if (!p || paragraphTranslating[index]) return;
    setParagraphTranslating((prev) => ({ ...prev, [index]: true }));
    setTransErrors((prev) => {
      const next = { ...prev };
      delete next[index];
      return next;
    });
    try {
      const text = await translateText(p.text, null, translateTargetLang, force);
      setTranslations((prev) => ({ ...prev, [index]: text }));
      if (transMode === 'orig') setTransMode('bilingual');
    } catch (err) {
      setTransErrors((prev) => ({ ...prev, [index]: String(err) }));
    } finally {
      setParagraphTranslating((prev) => {
        const next = { ...prev };
        delete next[index];
        return next;
      });
    }
  };

  const handleTranslateLayoutBlock = async (block: PaperLayoutBlock, force: boolean) => {
    if (layoutBlockTranslating[block.id] || !block.source_text.trim()) return;
    const flow = layoutFlows.find((f) => f.blocks.some((b) => b.id === block.id));
    const members = flow?.blocks ?? [block];
    const ids = members.map((b) => b.id);
    setLayoutBlockTranslating((prev) => {
      const next = { ...prev };
      for (const id of ids) next[id] = true;
      return next;
    });
    setLayoutTransErrors((prev) => {
      const next = { ...prev };
      for (const id of ids) delete next[id];
      return next;
    });
    const table = block.type === 'table' ? parseMarkdownTable(block.markdown) : null;
    if (table) {
      try {
        const translated = await translateTableBlock(block, force, translationConcurrency);
        setLayoutTranslations((prev) => ({ ...prev, [block.id]: translated }));
        void paperLayoutTranslationSet(paperId, block.id, translateTargetLang, translated);
        if (transMode === 'orig') setTransMode('bilingual');
      } catch (err) {
        setLayoutTransErrors((prev) => ({ ...prev, [block.id]: String(err) }));
      } finally {
        setLayoutBlockTranslating((prev) => {
          const next = { ...prev };
          for (const id of ids) delete next[id];
          return next;
        });
      }
      return;
    }
    try {
      if (members.length === 1) {
        const text = await translateText(block.source_text, null, translateTargetLang, force);
        setLayoutTranslations((prev) => ({ ...prev, [block.id]: text }));
      } else {
        // One translation request for the full semantic flow. Markers let us
        // place each segment back under its physical Markdown block.
        const marked = members
          .map((b) => `[[BLOCK:${b.id}]]\n${b.source_text.trim()}`)
          .join('\n\n');
        const translated = await translationTranslateMarked(marked, translateTargetLang, force);
        const segments: Record<string, string> = {};
        const re = /\[\[BLOCK:([^\]]+)\]\]\s*([\s\S]*?)(?=\[\[BLOCK:|$)/g;
        let match: RegExpExecArray | null;
        while ((match = re.exec(translated)) !== null) {
          if (ids.includes(match[1])) segments[match[1]] = match[2].trim();
        }
        const complete = ids.every((id) => segments[id]);
        setLayoutTranslations((prev) => {
          const next = { ...prev };
          for (const id of ids) delete next[id];
          if (complete) {
            for (const id of ids) next[id] = segments[id];
          } else {
            // The model did not preserve markers. Do not guess a split; show
            // the complete translation once at the first physical block.
            next[members[0].id] = translated.trim();
          }
          return next;
        });
      }
      if (transMode === 'orig') setTransMode('bilingual');
    } catch (err) {
      setLayoutTransErrors((prev) => ({ ...prev, [block.id]: String(err) }));
    } finally {
      setLayoutBlockTranslating((prev) => {
        const next = { ...prev };
        for (const id of ids) delete next[id];
        return next;
      });
    }
  };

  const translationResumeKind = useTranslationResumeStore((s) => s.paperId === paperId ? s.kind : null);
  useEffect(() => {
    if (!translationResumeKind || transRunning) return;
    if (translationResumeKind === 'layout' && layout) {
      useTranslationResumeStore.getState().consume();
      void handleTranslateLayout();
    } else if (translationResumeKind === 'text' && compareParagraphs) {
      useTranslationResumeStore.getState().consume();
      void handleTranslateAll();
    }
  }, [translationResumeKind, transRunning, layout, compareParagraphs]);

  const handleTranslateLayoutTitle = async (force: boolean) => {
    const title = layout?.frontmatter.title?.raw?.trim();
    if (!title || layoutTitleTranslating) return;
    setLayoutTitleTranslating(true);
    setLayoutTransErrors((prev) => {
      const next = { ...prev };
      delete next.__title__;
      return next;
    });
    try {
      const text = await translateText(title, null, translateTargetLang, force);
      setLayoutTranslations((prev) => ({ ...prev, __title__: text }));
      if (transMode === 'orig') setTransMode('bilingual');
    } catch (err) {
      setLayoutTransErrors((prev) => ({ ...prev, __title__: String(err) }));
    } finally {
      setLayoutTitleTranslating(false);
    }
  };

  const handleRetryLayoutBlock = async (block: PaperLayoutBlock) => {
    setLayoutTransErrors((prev) => {
      const next = { ...prev };
      delete next[block.id];
      return next;
    });
    try {
      const text = await translateText(block.source_text, null, translateTargetLang);
      setLayoutTranslations((prev) => ({ ...prev, [block.id]: text }));
    } catch (err) {
      setLayoutTransErrors((prev) => ({ ...prev, [block.id]: String(err) }));
    }
  };

  // 单段重试：走非流式 translate_text（同样命中/写入后端缓存）。
  const handleRetryParagraph = async (index: number) => {
    const p = compareParagraphs?.[index];
    if (!p) return;
    setTransErrors((prev) => {
      const next = { ...prev };
      delete next[index];
      return next;
    });
    try {
      const text = await translateText(p.text, null, translateTargetLang);
      setTranslations((prev) => ({ ...prev, [index]: text }));
    } catch (err) {
      setTransErrors((prev) => ({ ...prev, [index]: String(err) }));
    }
  };

  // Markdown → PDF: land on the clicked paragraph (and line) and mark it as the
  // active block on both sides.
  const handleParagraphClick = async (index: number, p: PaperParagraph) => {
    setActiveParagraph(index);
    // The anchor highlight below marks exactly what was clicked; drop any older
    // snippet emphasis so two boxes never fight over the same area.
    setHighlightTarget(null);
    if (!p.bbox) {
      pdfViewerRef.current?.jumpToPage(p.page);
      return;
    }
    // Land on the clicked paragraph, not the top of its page.
    pdfViewerRef.current?.scrollToAnchor(p.page, Math.max(p.bbox[1], p.bbox[3]), {
      align: 'center',
    });
  };

  // PDF → Markdown: hit-test the clicked point against paragraph bboxes on
  // that page; fall back to the nearest paragraph above the point.
  /**
   * Paragraph at a display-frame PDF point (y-up). With `pdfX` the point must
   * fall inside the bbox; the scroll sync only knows the vertical position, so
   * it omits it. Falls back to the paragraph that ended closest above the point
   * — that is the one being read when the point is the viewport top.
   */
  /** Paragraphs with a bbox, indexed by page. The scroll sync hit-tests once per
   *  animation frame, so the full list must not be rescanned each time. */
  const anchoredByPage = useMemo(() => {
    const m = new Map<number, { i: number; bbox: [number, number, number, number] }[]>();
    compareParagraphs?.forEach((p, i) => {
      if (!p.bbox) return;
      const list = m.get(p.page);
      if (list) list.push({ i, bbox: p.bbox });
      else m.set(p.page, [{ i, bbox: p.bbox }]);
    });
    return m;
  }, [compareParagraphs]);

  const layoutBlocksByPage = useMemo(() => {
    const m = new Map<number, { id: string; parts: [number, number, number, number][] }[]>();
    layout?.pages.forEach((page) => {
      for (const block of page.blocks) {
        if (!block.visible) continue;
        for (const entry of blockPartEntries(block)) {
          const list = m.get(entry.page) ?? [];
          const existing = list.find((b) => b.id === block.id);
          if (existing) existing.parts.push(entry.bbox);
          else list.push({ id: block.id, parts: [entry.bbox] });
          m.set(entry.page, list);
        }
      }
    });
    return m;
  }, [layout]);

  const layoutBlockAtPoint = useCallback(
    (pageNum: number, pdfX: number, pdfY: number): string | null => {
      const blocks = layoutBlocksByPage.get(pageNum);
      if (!blocks) return null;
      let best: { id: string; dist: number } | null = null;
      for (const block of blocks) {
        for (const [x0, y0, x1, y1] of block.parts) {
          if (pdfX >= x0 - 4 && pdfX <= x1 + 4 && pdfY >= y0 - 4 && pdfY <= y1 + 4) {
            return block.id;
          }
          if (y0 <= pdfY) {
            const dist = pdfY - y0;
            if (!best || dist < best.dist) best = { id: block.id, dist };
          }
        }
      }
      return best?.id ?? null;
    },
    [layoutBlocksByPage],
  );

  const paragraphAtPoint = useCallback(
    (pageNum: number, pdfY: number, pdfX?: number): number | null => {
      const onPage = anchoredByPage.get(pageNum);
      if (!onPage) return null;
      const hit = onPage.find(({ bbox: [x0, y0, x1, y1] }) => {
        if (pdfX !== undefined && (pdfX < x0 - 4 || pdfX > x1 + 4)) return false;
        return pdfY >= y0 - 4 && pdfY <= y1 + 4;
      });
      if (hit) return hit.i;
      let best: { i: number; dist: number } | null = null;
      for (const { bbox: [, y0], i } of onPage) {
        if (y0 <= pdfY) {
          const dist = pdfY - y0;
          if (!best || dist < best.dist) best = { i, dist };
        }
      }
      return best ? best.i : null;
    },
    [anchoredByPage],
  );

  const handlePagePointClick = (pageNum: number, pdfX: number, pdfY: number) => {
    if (panel === 'compare' && compareView === 'layout' && layout) {
      const id = layoutBlockAtPoint(pageNum, pdfX, pdfY);
      if (!id) return;
      setActiveLayoutBlockId(id);
      const block = layout.pages.flatMap((p) => p.blocks).find((b) => b.id === id);
      if (block) {
        const entries = new Map<number, { xRatio: number; yRatio: number; widthRatio: number; heightRatio: number }[]>();
        for (const part of blockPartEntries(block)) {
          const page = layout.pages.find((p) => p.page === part.page);
          if (!page) continue;
          const [x0, y0, x1, y1] = part.bbox;
          const rects = entries.get(part.page) ?? [];
          rects.push({
            xRatio: (x0 + x1) / 2 / page.width,
            yRatio: 1 - (y0 + y1) / 2 / page.height,
            widthRatio: (x1 - x0) / page.width,
            heightRatio: (y1 - y0) / page.height,
          });
          entries.set(part.page, rects);
        }
        setHighlightTarget([...entries.entries()].map(([pageIndex, rects]) => ({ pageIndex, rects })));
      }
      return;
    }
    if (panel !== 'compare' || !compareParagraphs) return;
    const idx = paragraphAtPoint(pageNum, pdfY, pdfX);
    if (idx == null) return;
    setActiveParagraph(idx);
  };

  /** PDF scrolled: move the text pane to the line under the viewport top. */
  /** The paragraph the text pane is showing, marked on the PDF. */
  const anchorHighlight = useMemo(() => {
    if (panel !== 'compare' || compareView !== 'text' || activeParagraph == null || !compareParagraphs) return null;
    const p = compareParagraphs[activeParagraph];
    return p?.bbox ? { page: p.page, bbox: p.bbox } : null;
  }, [panel, compareView, activeParagraph, compareParagraphs]);

  const refreshLayoutAfterBundle = useCallback(async () => {
    const data = await paperLayoutGet(paperId).catch(() => null);
    setLayout(data);
  }, [paperId]);

  // AI 版式包（layout bundle）的导入/导出。原先是 Gold Review 面板里的
  // 两个按钮；面板移除后，这项通用版式能力留在阅读器的“更多”菜单里。
  const handleExportLayoutBundle = useCallback(async () => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const path = await save({
        defaultPath: `${paperId}-layout-bundle.zip`,
        filters: [{ name: 'AI Layout Bundle', extensions: ['zip'] }],
      });
      if (!path) return;
      const result = await paperLayoutExportLayoutBundle(paperId, path);
      const missing = result.missing.length
        ? `；缺失 ${result.missing.length} 个 assets`
        : '';
      await alert(`已导出 ${result.pages.length} 页、${result.assets} 个 assets${missing}`, {
        title: '导出 AI 版式包',
        kind: result.missing.length ? 'warning' : 'success',
      });
    } catch (e) {
      await alert(String(e).replace(/^Error:\s*/, ''), { title: '导出 AI 版式包', kind: 'error' });
    }
  }, [paperId, alert]);

  const handleImportLayoutBundle = useCallback(async () => {
    try {
      const { open } = await import('@tauri-apps/plugin-dialog');
      const path = await open({
        multiple: false,
        filters: [{ name: 'AI Layout Bundle', extensions: ['zip'] }],
      });
      if (!path || Array.isArray(path)) return;
      if (!(await confirm('导入 AI 版式包会覆盖已有页面版式，继续？', '导入 AI 版式包'))) return;
      const result = await paperLayoutImportLayoutBundle(paperId, path, true);
      await refreshLayoutAfterBundle();
      await alert(
        `已导入 ${result.imported.length} 页${result.errors.length ? `，${result.errors.length} 个错误` : ''}`,
        { title: '导入 AI 版式包', kind: result.errors.length ? 'warning' : 'success' },
      );
    } catch (e) {
      await alert(String(e).replace(/^Error:\s*/, ''), { title: '导入 AI 版式包', kind: 'error' });
    }
  }, [paperId, confirm, alert, refreshLayoutAfterBundle]);

  const pdfViewerRef = useRef<PdfViewerHandle>(null);
  const addSnippet = useSnippetStore((s) => s.addSnippet);

  // Evidence citation requests from the pet panel or from note deep links:
  // locate the quoted passage in the text layer and paint the highlight
  // overlay (falling back to a plain page jump when the quote cannot be
  // matched). Gated on pdfDoc: on a fresh navigation the PdfViewer (and its
  // ref) only mounts after the document loads.
  const evidenceReq = useEvidenceStore((s) => s.request);
  useEffect(() => {
    if (!evidenceReq || evidenceReq.paperId !== paperId || !pdfDoc) return;
    // The evidence reveal is deliberate: let the panes follow it.
    let cancelled = false;
    (async () => {
      const hit = await pdfViewerRef.current?.locateQuote(evidenceReq.page ?? 1, evidenceReq.exact);
      if (cancelled) return;
      if (hit) {
        setHighlightTarget([hit]);
      } else if (evidenceReq.page) {
        pdfViewerRef.current?.jumpToPage(evidenceReq.page);
      }
    })();
    return () => { cancelled = true; };
  }, [evidenceReq, paperId, pdfDoc]);

  const handleTextSelect = (sel: TextSelection) => {
    setToolbarSelection(sel);
  };

  const handleToolbarDismiss = () => {
    setToolbarSelection(null);
    window.getSelection()?.removeAllRanges();
    setClearSelectionSignal((v) => v + 1);
  };

  const handleCopy = async (text: string) => {
    setToolbarSelection(null);
    try { await navigator.clipboard.writeText(text); } catch { /* ignore */ }
  };

  const handleSnippet = (sel: TextSelection) => {
    addSnippet({
      paperId,
      pageIndex: sel.pageIndex,
      yRatio: sel.yRatio,
      xRatio: sel.xRatio,
      heightRatio: sel.heightRatio,
      widthRatio: sel.widthRatio,
      rects: sel.rects,
      segments: sel.segments.map((s) => ({
        pageIndex: s.pageIndex, rects: s.rects, text: s.text, quote: s.quote,
      })),
      text: sel.text,
    });
    setPanel('zhisi');
  };

  // Temporary translation: open the anchored popover, which streams the
  // translation next to the selection. Nothing is persisted unless the user
  // saves from the popover (handleSaveTranslationToZhisi).
  const handleTranslateSelection = (sel: TextSelection) => {
    setTranslateSel(sel);
  };

  // Popover "存入智思": persist the selection as a snippet together with its
  // already-completed translation — the popover did the streaming, so this
  // is a plain save with no re-translation.
  const handleSaveTranslationToZhisi = (translation: string) => {
    const sel = translateSel;
    setTranslateSel(null);
    if (!sel) return;
    const id = addSnippet({
      paperId,
      pageIndex: sel.pageIndex,
      yRatio: sel.yRatio,
      xRatio: sel.xRatio,
      heightRatio: sel.heightRatio,
      widthRatio: sel.widthRatio,
      rects: sel.rects,
      segments: sel.segments.map((s) => ({
        pageIndex: s.pageIndex, rects: s.rects, text: s.text, quote: s.quote,
      })),
      text: sel.text,
    });
    setPanel('zhisi');
    useSnippetStore.getState().updateTranslation(id, translation);
    // Scroll the new card into view once the panel has rendered it.
    requestAnimationFrame(() => {
      requestAnimationFrame(() => {
        document.querySelector(`[data-snippet-id="${id}"]`)?.scrollIntoView({ behavior: 'smooth', block: 'center' });
      });
    });
    // Persist to backend; retry briefly in case the snippet annotation is
    // still being created by the panel's persist effect.
    (async () => {
      for (let i = 0; i < 5; i++) {
        try { await annotationUpdateTranslation(id, translation); return; }
        catch { await new Promise((r) => setTimeout(r, 250)); }
      }
    })();
  };

  const applyUpdatedBlock = useCallback((pageNum: number, updated: PaperLayoutBlock) => {
    setLayout((prev) => prev ? ({
      ...prev,
      pages: prev.pages.map((p) => p.page === pageNum ? ({
        ...p,
        blocks: p.blocks.map((b) => b.id === updated.id ? updated : b),
      }) : p),
    }) : prev);
  }, []);

  const handleUpdateBlock = useCallback(async (
    pageNum: number,
    block: PaperLayoutBlock,
    patch: { markdown?: string; source_text?: string; parts?: [number, number, number, number][]; bbox?: [number, number, number, number] },
  ) => {
    const updated = await paperLayoutUpdateBlock(paperId, pageNum, block.id, patch);
    applyUpdatedBlock(pageNum, updated);
  }, [paperId, applyUpdatedBlock]);

  const handleSaveBlockImage = useCallback(async (
    pageNum: number,
    block: PaperLayoutBlock,
    bytes: number[],
    ext: string,
  ) => {
    const updated = await paperLayoutSaveBlockImage(paperId, pageNum, block.id, bytes, ext);
    applyUpdatedBlock(pageNum, updated);
  }, [paperId, applyUpdatedBlock]);

  const handleStartRegion = useCallback((pageNum: number, block: PaperLayoutBlock) => {
    setReadingMode(false);
    setPanel('compare');
    setCompareView('layout');
    setToolbarSelection(null);
    if (['figure', 'table', 'formula'].includes(block.type)) {
      setTextRegionTarget(null);
      setRectRegionTarget({ page: pageNum, block });
    } else {
      setRectRegionTarget(null);
      setTextRegionTarget({ page: pageNum, block });
    }
  }, []);

  const handleRectangleSelected = useCallback(async (pageNum: number, bbox: [number, number, number, number]) => {
    const target = rectRegionTarget;
    if (!target || target.page !== pageNum) return;
    setRectRegionTarget(null);
    try {
      if (target.block.type === 'figure' || target.block.type === 'table') {
        const updated = await paperLayoutRecropBlock(paperId, pageNum, target.block.id, bbox);
        applyUpdatedBlock(pageNum, updated);
      } else {
        await handleUpdateBlock(pageNum, target.block, { bbox, parts: [bbox] });
      }
    } catch (e) {
      setLayoutError(String(e).replace(/^Error:\s*/, ''));
    }
  }, [rectRegionTarget, paperId, applyUpdatedBlock, handleUpdateBlock]);

  const handleUpdateTextRegion = useCallback(async (sel: TextSelection) => {
    const target = textRegionTarget;
    if (!target || target.page !== sel.pageIndex || !layout) return;
    const page = layout.pages.find((p) => p.page === target.page);
    if (!page) return;
    const rects = sel.segments?.length
      ? sel.segments.filter((s) => s.pageIndex === target.page).flatMap((s) => s.rects)
      : sel.rects;
    if (!rects.length) return;
    const selected = rects.map((r) => {
      const x0 = (r.xRatio - r.widthRatio / 2) * page.width;
      const x1 = (r.xRatio + r.widthRatio / 2) * page.width;
      const y0 = (1 - (r.yRatio + r.heightRatio / 2)) * page.height;
      const y1 = (1 - (r.yRatio - r.heightRatio / 2)) * page.height;
      return [x0, y0, x1, y1] as [number, number, number, number];
    });
    const unionBox = (boxes: [number, number, number, number][]): [number, number, number, number] => [
      Math.min(...boxes.map((p) => p[0])),
      Math.min(...boxes.map((p) => p[1])),
      Math.max(...boxes.map((p) => p[2])),
      Math.max(...boxes.map((p) => p[3])),
    ];
    let parts: [number, number, number, number][] = [unionBox(selected)];
    if (target.block.column === 'spanning' || target.block.parts.length > 1) {
      // A text selection returns one rect per visual line. Collapse those
      // rects into at most one region per column instead of persisting a
      // separate part for every line.
      const left: [number, number, number, number][] = [];
      const right: [number, number, number, number][] = [];
      for (const box of selected) {
        const cx = (box[0] + box[2]) / 2 / page.width;
        (cx < 0.5 ? left : right).push(box);
      }
      const next: [number, number, number, number][] = [];
      if (left.length) next.push(unionBox(left));
      else {
        const existingLeft = target.block.parts.filter((box) => (box[0] + box[2]) / 2 / page.width < 0.5);
        if (existingLeft.length) next.push(unionBox(existingLeft as [number, number, number, number][]));
      }
      if (right.length) next.push(unionBox(right));
      else {
        const existingRight = target.block.parts.filter((box) => (box[0] + box[2]) / 2 / page.width >= 0.5);
        if (existingRight.length) next.push(unionBox(existingRight as [number, number, number, number][]));
      }
      parts = next;
    }
    const bbox: [number, number, number, number] = [
      Math.min(...parts.map((p) => p[0])),
      Math.min(...parts.map((p) => p[1])),
      Math.max(...parts.map((p) => p[2])),
      Math.max(...parts.map((p) => p[3])),
    ];
    setTextRegionTarget(null);
    setToolbarSelection(null);
    await handleUpdateBlock(target.page, target.block, { parts, bbox });
  }, [textRegionTarget, layout, handleUpdateBlock]);

  useEffect(() => {
    if (pendingLayoutOpen !== paperId) return;
    setPanel('compare');
    setCompareView('layout');
    setLayoutRunOpen(true);
    setLayoutGenerating(pendingLayoutRunning);
    useLayoutOpenStore.getState().consume(paperId);
  }, [pendingLayoutOpen, pendingLayoutRunning, paperId]);

  useEffect(() => {
    if (!layoutTask) return;
    if (layoutTask.status === 'running') {
      setLayoutGenerating(true);
      setLayoutRun((prev) => prev ?? {
        model: layoutTask.model ?? '',
        total: layoutTask.total ?? 0,
        startedAt: layoutTask.startedAt,
      });
      setLayoutProgress({ done: layoutTask.done ?? 0, total: layoutTask.total ?? 0 });
      if (!layout) {
        void paperLayoutGet(paperId).then((data) => { if (data) setLayout(data); }).catch(() => {});
      }
    } else {
      setLayoutGenerating(false);
      if (!layout) {
        void paperLayoutGet(paperId).then((data) => { if (data) setLayout(data); }).catch(() => {});
      }
    }
    // Progress metadata updates frequently; only layout existence matters here.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [layoutTask?.status, layoutTask?.done, layoutTask?.total, paperId]);

  // ── Structure overlay from AI layout pages ──
  const buildStructureOverlays = useCallback((data: PaperLayout | null) => {
    if (!data) { setStructureOverlays(null); return; }
    const out: StructureOverlayRegion[] = [];
    for (const page of data.pages) {
      for (const block of page.blocks) {
        const parts = block.parts.length ? block.parts : [block.bbox];
        for (const [x0, y0, x1, y1] of parts) {
          out.push({
            pageIndex: page.page,
            type: block.type,
            xRatio: (x0 + x1) / 2 / page.width,
            yRatio: 1 - (y0 + y1) / 2 / page.height,
            widthRatio: (x1 - x0) / page.width,
            heightRatio: (y1 - y0) / page.height,
            visible: block.visible,
            label: block.type,
          });
        }
      }
    }
    setStructureOverlays(out);
  }, []);

  const handleToggleStructure = async () => {
    if (showStructure) {
      setShowStructure(false);
      setStructureOverlays(null);
      return;
    }
    try {
      const data = await paperLayoutGet(paperId);
      buildStructureOverlays(data);
      setShowStructure(true);
    } catch {
      setStructureOverlays(null);
      setShowStructure(true);
    }
  };

  useEffect(() => {
    if (showStructure && layout) buildStructureOverlays(layout);
  }, [layout, showStructure, buildStructureOverlays]);

  // ── Resize handle ──
  const resizeStartXRef = useRef(0);
  const resizeStartWidthRef = useRef(0);
  const isResizingRef = useRef(false);
  const layoutRef = useRef<HTMLDivElement>(null);
  // Max panel width captured at drag start: half the app width, so the
  // snippet panel can grow to be as wide as the document (50/50 split).
  const maxPanelWidthRef = useRef(0);
  const compareSplitInitializedRef = useRef(false);

  // First time the comparison pane is opened, start at an equal split. The
  // user can still drag from there; reopening keeps their chosen width.
  useEffect(() => {
    if (panel !== 'compare' || compareSplitInitializedRef.current) return;
    compareSplitInitializedRef.current = true;
    const total = layoutRef.current?.clientWidth ?? window.innerWidth;
    setPanelWidth(Math.max(280, Math.floor(total / 2)));
  }, [panel]);

  const onResizeMouseDown = (e: React.MouseEvent) => {
    e.preventDefault();
    isResizingRef.current = true;
    resizeStartXRef.current = e.clientX;
    resizeStartWidthRef.current = panelWidth;
    maxPanelWidthRef.current = Math.floor((layoutRef.current?.clientWidth ?? window.innerWidth) / 2);
    document.body.style.userSelect = 'none';
    document.body.style.cursor = 'col-resize';
  };

  // Left sidebar resize
  const leftResizeStartXRef = useRef(0);
  const leftResizeStartWidthRef = useRef(0);
  const isLeftResizingRef = useRef(false);

  const onLeftResizeMouseDown = (e: React.MouseEvent) => {
    e.preventDefault();
    isLeftResizingRef.current = true;
    leftResizeStartXRef.current = e.clientX;
    leftResizeStartWidthRef.current = leftSidebarWidth;
    document.body.style.userSelect = 'none';
    document.body.style.cursor = 'col-resize';
  };

  useEffect(() => {
    const onMouseMove = (e: MouseEvent) => {
      if (isResizingRef.current) {
        const delta = resizeStartXRef.current - e.clientX;
        setPanelWidth(Math.max(200, Math.min(maxPanelWidthRef.current || 600, resizeStartWidthRef.current + delta)));
      }
      if (isLeftResizingRef.current) {
        const delta = e.clientX - leftResizeStartXRef.current;
        setLeftSidebarWidth(Math.max(180, Math.min(400, leftResizeStartWidthRef.current + delta)));
      }
    };
    const onMouseUp = () => {
      isResizingRef.current = false;
      isLeftResizingRef.current = false;
      document.body.style.userSelect = '';
      document.body.style.cursor = '';
    };
    window.addEventListener('mousemove', onMouseMove);
    window.addEventListener('mouseup', onMouseUp);
    return () => {
      window.removeEventListener('mousemove', onMouseMove);
      window.removeEventListener('mouseup', onMouseUp);
    };
  }, []);

  // Register tab on mount (once per paperId)
  useEffect(() => {
    useTabStore.getState().open({
      id: `reader-${paperId}`,
      title: '加载中...',
      icon: 'pdf',
      route: '/reader/$paperId',
      params: { paperId },
    });
  }, [paperId]);

  // Update tab title when paper loads (won't re-create if tab was closed)
  useEffect(() => {
    if (paper?.title) {
      const title = paper.title.length > 30 ? paper.title.slice(0, 30) + '...' : paper.title;
      useTabStore.getState().updateTab(`reader-${paperId}`, { title });
    }
  }, [paper?.title, paperId]);

  // Persist reader position/zoom so switching tabs doesn't reset to page 1.
  useEffect(() => {
    setReaderState(paperId, { page: currentPage });
  }, [currentPage, paperId, setReaderState]);

  useEffect(() => {
    setReaderState(paperId, { zoom: displayZoom });
  }, [displayZoom, paperId, setReaderState]);

  useEffect(() => {
    if (!paper?.id) return;
    let cancelled = false;
    setPdfLoading(true);
    setPdfError(null);
    setPassword(undefined);
    (async () => {
      try {
        const url = await readPdfBytes(paper.id);
        if (cancelled) return;
        setPdfUrl(url);
      } catch (e: unknown) {
        if (cancelled) return;
        console.error('Failed to read PDF:', e);
        setPdfUrl(null);
        setPdfError(e instanceof Error ? e.message : String(e));
      } finally {
        if (!cancelled) setPdfLoading(false);
      }
    })();
    return () => { cancelled = true; };
  }, [paper?.id, pdfReloadKey]);

  useEffect(() => {
    if (pdfDoc) pdfViewerRef.current?.setZoomMode(zoomMode);
    // Restore the saved zoom mode once the document is ready. Do not depend on
    // zoomMode: the toolbar already applies live changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pdfDoc]);

  const handleZoomModeChange = (mode: ZoomMode) => {
    setZoomMode(mode);
    setZoomMenuOpen(false);
    pdfViewerRef.current?.setZoomMode(mode);
  };

  const handleDownload = async () => {
    setMoreOpen(false);
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: `${paper?.title || paperId}.pdf`,
        filters: [{ name: 'PDF', extensions: ['pdf'] }],
      });
      if (!target) return;
      await exportPdf(paperId, target);
    } catch (err) {
      console.error('export pdf:', err);
    }
  };

  const handlePrint = async () => {
    setMoreOpen(false);
    try {
      await openPaperInSystem(paperId);
    } catch (err) {
      console.error('open paper in system:', err);
    }
  };

  const buildPaperMarkdown = (data: PaperLayout, mode: PaperExportMode): string => {
    const fm = data.frontmatter as Record<string, { raw?: string; values?: string[] }>;
    const title = fm.title?.raw?.trim() || paper?.title || '未命名论文';
    const titleTrans = layoutTranslations['__title__']?.trim();
    const authors = fm.authors?.values?.length ? fm.authors.values.join(', ') : fm.authors?.raw?.trim();
    let heading = `# ${title}`;
    if (mode === 'translated' && titleTrans) heading = `# ${titleTrans}`;
    else if (mode === 'bilingual' && titleTrans) heading += `\n\n> ${titleTrans}`;
    const lines = [heading];
    if (authors) lines.push('', authors);
    const skip = new Set(['figure', 'table', 'formula', 'code', 'metadata', 'page-header', 'page-footer']);
    for (const page of data.pages) {
      for (const block of page.blocks) {
        if (!block.visible) continue;
        const original = (block.markdown || block.source_text || '').trim();
        if (!original) continue;
        const trans = layoutTranslations[block.id]?.trim();
        let text = original;
        if (trans && block.type === 'table') {
          if (mode === 'translated') text = trans;
          else if (mode === 'bilingual') text = `${original}\n\n${trans}`;
        } else if (trans && !skip.has(block.type)) {
          if (mode === 'translated') text = trans;
          else if (mode === 'bilingual') text = `${original}\n\n> ${trans}`;
        }
        lines.push('', text);
      }
    }
    return lines.join('\n');
  };

  const openPaperExport = async (kind: 'md' | 'zip' | 'html') => {
    setMoreOpen(false);
    if (!layoutReady) {
      await alert('需要先完成 AI 版式识别，才能导出结构化 Markdown。', { title: '需要 AI 版式', kind: 'warning' });
      return;
    }
    setPaperExportMode(transMode === 'bilingual' ? 'bilingual' : transMode === 'trans' ? 'translated' : 'original');
    setPaperExportKind(kind);
  };

  const handlePaperExport = async (kind: 'md' | 'zip' | 'html', mode: PaperExportMode) => {
    if (!layoutReady) {
      await alert('需要先完成 AI 版式识别，才能导出结构化 Markdown。', {
        title: '需要 AI 版式',
        kind: 'warning',
      });
      return;
    }
    if (layoutSummary && !layoutSummary.complete) {
      const ok = await confirm(
        `当前 AI 版式仅完成 ${layoutSummary.done_pages}/${layoutSummary.total_pages} 页；导出将只包含已识别页面。是否继续？`,
        '导出部分版式',
      );
      if (!ok) return;
    }
    try {
      const data = layout ?? await paperLayoutGet(paperId);
      if (!data) {
        await alert('AI 版式尚未生成。', { title: '导出', kind: 'warning' });
        return;
      }
      const markdown = buildPaperMarkdown(data, mode);
      const base = (paper?.title || paperId).replace(/[\\/:*?"<>|]/g, '_');
      const { save } = await import('@tauri-apps/plugin-dialog');
      if (kind === 'html') {
        const target = await save({ defaultPath: `${base}.html`, filters: [{ name: 'HTML', extensions: ['html'] }] });
        if (target) setPaperHtmlExport({ target, markdown });
        return;
      }
      const isZip = kind === 'zip';
      const target = await save({
        defaultPath: `${base}.${isZip ? 'zip' : 'md'}`,
        filters: [{ name: isZip ? 'ZIP' : 'Markdown', extensions: [isZip ? 'zip' : 'md'] }],
      });
      if (!target) return;
      const result = await noteExportBundle(target, markdown, '', isZip);
      await alert(`已导出${isZip ? ' ZIP' : ' Markdown'}：${result.images} 张图片`, {
        title: '导出完成',
        kind: 'success',
      });
    } catch (err) {
      await alert(String(err), { title: '导出失败', kind: 'error' });
    }
  };

  useEffect(() => {
    if (!paperHtmlExport) return;
    let cancelled = false;
    const timer = window.setTimeout(async () => {
      try {
        const host = paperHtmlHostRef.current;
        if (!host) return;
        const imgs = [...host.querySelectorAll('img')];
        await Promise.all(imgs.map((img) => img.complete ? Promise.resolve() : new Promise<void>((resolve) => {
          img.addEventListener('load', () => resolve(), { once: true });
          img.addEventListener('error', () => resolve(), { once: true });
          window.setTimeout(resolve, 2500);
        })));
        for (const img of imgs) {
          const src = img.getAttribute('src');
          if (!src || src.startsWith('data:')) continue;
          try {
            const original = img.getAttribute('data-export-src') || '';
            if (original && !/^(https?:|data:|asset:)/i.test(original)) {
              img.setAttribute('src', await noteExportImageDataUrl(original, ''));
            } else if (src && !src.startsWith('data:')) {
              const resp = await fetch(src);
              const blob = await resp.blob();
              const bytes = new Uint8Array(await blob.arrayBuffer());
              let binary = '';
              for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
              img.setAttribute('src', `data:${blob.type || 'image/png'};base64,${btoa(binary)}`);
            }
          } catch {
            // data-export-src may still be a Windows URI (C:%5C...), but the
            // resolved asset URL can be fetched from the current webview.
            try {
              if (src && !src.startsWith('data:')) {
                const resp = await fetch(src);
                const blob = await resp.blob();
                const bytes = new Uint8Array(await blob.arrayBuffer());
                let binary = '';
                for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
                img.setAttribute('src', `data:${blob.type || 'image/png'};base64,${btoa(binary)}`);
              }
            } catch {
              // keep asset URL
            }
          }
        }
        if (cancelled) return;
        const clone = host.cloneNode(true) as HTMLElement;
        clone.querySelectorAll('button').forEach((b) => b.remove());
        const title = (paper?.title || '论文').replace(/[<>&"]/g, (c) => ({ '<': '&lt;', '>': '&gt;', '&': '&amp;', '"': '&quot;' }[c] ?? c));
        const html = `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>${title}</title><style>body{max-width:860px;margin:40px auto;padding:0 24px;color:#1f2937;background:#fff;font:16px/1.75 -apple-system,BlinkMacSystemFont,"Segoe UI","Noto Sans SC",sans-serif}h1,h2,h3{line-height:1.3;margin:1.4em 0 .6em}img{max-width:100%;height:auto;border-radius:4px}pre{background:#f3f4f6;padding:14px;border-radius:6px;overflow:auto}code{font-family:ui-monospace,Consolas,monospace}table{border-collapse:collapse;width:100%;margin:1em 0}th,td{border:1px solid #d1d5db;padding:6px 10px;text-align:left}blockquote{border-left:3px solid #d1d5db;margin:1em 0;padding-left:1em;color:#4b5563}${katexCss}</style></head><body>${clone.innerHTML}</body></html>`;
        await saveTextFile(paperHtmlExport.target, html);
        await alert('已导出 HTML', { title: '导出完成', kind: 'success' });
      } catch (err) {
        await alert(String(err), { title: '导出 HTML 失败', kind: 'error' });
      } finally {
        if (!cancelled) setPaperHtmlExport(null);
      }
    }, 350);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [paperHtmlExport, paper?.title]);

  const handlePasswordSubmit = (pw: string) => {
    setPassword(pw);
  };

  // Real page count reported by PdfViewer once the document loads; the
  // paper.page_count metadata is only a fallback (it may be missing/stale).
  const effectiveTotalPages = totalPages > 0 ? totalPages : (paper?.page_count ?? 0);
  const hasLayoutHeadings = !!layout?.pages.some((p) => p.blocks.some((b) => b.type === 'heading' && b.visible));
  const tocPinned = readingMode && readingWidth !== 'full' && readingTocOpen;
  const layoutTaskRunning = layoutTask?.status === 'running';
  const effectiveLayoutGenerating = layoutGenerating || layoutTaskRunning;
  // A cancel request can race a task that has just finished: the generate
  // promise may settle before the click's setLayoutCancelling(true), leaving
  // the “正在中止…” hint stuck forever. Clear it whenever generation stops.
  useEffect(() => {
    if (!effectiveLayoutGenerating) setLayoutCancelling(false);
  }, [effectiveLayoutGenerating]);
  const effectiveLayoutProgress = layoutTaskRunning && layoutTask
    ? { done: layoutTask.done ?? 0, total: layoutTask.total ?? 0 }
    : layoutProgress;
  const effectiveLayoutRun = layoutRun ?? (layoutTaskRunning && layoutTask
    ? { model: layoutTask.model ?? '', total: layoutTask.total ?? 0, startedAt: layoutTask.startedAt }
    : null);

  const updatePageInput = (v: string | null) => {
    pageInputRef.current = v;
    setPageInput(v);
  };

  const commitPageInput = () => {
    const raw = pageInputRef.current;
    updatePageInput(null);
    if (raw === null) return;
    const n = parseInt(raw, 10);
    if (Number.isNaN(n)) return;
    const clamped = effectiveTotalPages > 0
      ? Math.max(1, Math.min(effectiveTotalPages, n))
      : Math.max(1, n);
    pdfViewerRef.current?.jumpToPage(clamped);
  };

  // Not found
  if (!paperLoading && !paper) {
    return (
      <div className="flex flex-col items-center justify-center py-20 text-text-secondary">
        <FileQuestion size={64} className="mb-4 text-text-secondary/40" />
        <p className="text-lg mb-2">文献未找到</p>
        <button onClick={() => navigate({ to: '/library' })}
          className="flex items-center gap-2 px-4 py-2 bg-surface border border-surface-hover rounded-lg text-sm hover:bg-surface-hover">
          <ArrowLeft size={16} />返回图书馆
        </button>
      </div>
    );
  }

  return (
    <div className="flex flex-col h-full">
      {/* Top bar — page controls + zoom */}
      <div className="flex items-center gap-2 px-3 py-1 border-b border-surface-hover bg-surface/30 shrink-0">
        {/* Left sidebar picker: 目录/缩略图归一到竖三点菜单（标题左侧） */}
        <div ref={sideMenuRef} className="relative">
          <button
            onClick={() => setSideMenuOpen((v) => !v)}
            className={`p-0.5 rounded transition-colors ${
              leftSidebar ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
            }`}
            title="侧栏"
            aria-label="侧栏"
          >
            <MoreVertical size={14} />
          </button>
          {sideMenuOpen && (
            <div className="absolute left-0 top-full mt-1 z-40 bg-surface border border-surface-hover rounded-lg shadow-xl py-1 min-w-[120px]">
              <button
                onClick={() => {
                  setLeftSidebar((s) => (s === 'outline' ? null : 'outline'));
                  setSideMenuOpen(false);
                }}
                className={`w-full flex items-center gap-2 px-3 py-1.5 text-xs transition-colors ${
                  leftSidebar === 'outline' ? 'text-primary hover:bg-primary/5' : 'text-text-secondary hover:bg-surface-hover hover:text-text-primary'
                }`}
              >
                <BookOpen size={13} />
                <span className="flex-1 text-left">目录</span>
                {leftSidebar === 'outline' && <Check size={13} />}
              </button>
              <button
                onClick={() => {
                  setLeftSidebar((s) => (s === 'thumbnails' ? null : 'thumbnails'));
                  setSideMenuOpen(false);
                }}
                className={`w-full flex items-center gap-2 px-3 py-1.5 text-xs transition-colors ${
                  leftSidebar === 'thumbnails' ? 'text-primary hover:bg-primary/5' : 'text-text-secondary hover:bg-surface-hover hover:text-text-primary'
                }`}
              >
                <LayoutGrid size={13} />
                <span className="flex-1 text-left">缩略图</span>
                {leftSidebar === 'thumbnails' && <Check size={13} />}
              </button>
            </div>
          )}
        </div>
        <span className="min-w-0 flex-1 truncate text-xs font-medium text-text-primary">
          {paper?.title || '加载中...'}
        </span>
        <span className="flex shrink-0 items-center gap-1 text-xs tabular-nums text-text-secondary">
          <input
            value={pageInput ?? String(currentPage)}
            onChange={(e) => updatePageInput(e.target.value.replace(/[^0-9]/g, ''))}
            onFocus={(e) => {
              updatePageInput(String(currentPage));
              e.target.select();
            }}
            onBlur={commitPageInput}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                commitPageInput();
                e.currentTarget.blur();
              } else if (e.key === 'Escape') {
                updatePageInput(null);
                e.currentTarget.blur();
              }
            }}
            className="w-9 text-center bg-transparent border border-transparent rounded outline-none text-xs text-text-secondary tabular-nums hover:border-surface-hover focus:border-primary/50 focus:text-text-primary transition-colors"
            title="输入页码后回车跳转"
          />
          <span>/ {effectiveTotalPages > 0 ? effectiveTotalPages : '?'}</span>
        </span>

        <div className="flex shrink-0 items-center gap-0.5">
          <button
            onClick={() => pdfViewerRef.current?.zoomOut()}
            className="p-0.5 rounded text-text-secondary transition-colors hover:bg-surface-hover"
            aria-label="缩小"
          >
            <ZoomOut size={14} />
          </button>
          <span className="w-9 text-center text-[10px] tabular-nums text-text-secondary/60">{Math.round(displayZoom * 100)}%</span>
          <button
            onClick={() => pdfViewerRef.current?.zoomIn()}
            className="p-0.5 rounded text-text-secondary transition-colors hover:bg-surface-hover"
            aria-label="放大"
          >
            <ZoomIn size={14} />
          </button>

          {/* Zoom mode dropdown */}
          <div ref={zoomMenuRef} className="relative">
            <button
              onClick={() => setZoomMenuOpen((v) => !v)}
              className="flex items-center rounded px-1 py-0.5 text-text-secondary transition-colors hover:bg-surface-hover"
              title={`缩放模式：${ZOOM_MODE_LABELS[zoomMode]}`}
              aria-label="缩放模式"
            >
              <ChevronDown size={12} />
            </button>
          {zoomMenuOpen && (
            <div className="absolute right-0 top-full mt-1 z-40 bg-surface border border-surface-hover rounded-lg shadow-xl py-1 min-w-[100px]">
              {(Object.keys(ZOOM_MODE_LABELS) as ZoomMode[]).map((mode) => (
                <button
                  key={mode}
                  onClick={() => handleZoomModeChange(mode)}
                  className="w-full flex items-center justify-between gap-2 px-3 py-1 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
                >
                  {ZOOM_MODE_LABELS[mode]}
                  {zoomMode === mode && <Check size={12} className="text-primary" />}
                </button>
              ))}
            </div>
          )}
          </div>
        </div>

        <div className="h-4 w-px shrink-0 bg-surface-hover/70" />

        {/* Page theme picker */}
        <ThemePicker
          themeId={themeId}
          customThemes={customThemes}
          onSelect={setThemeId}
          onAddCustom={handleAddCustomTheme}
          onDeleteCustom={handleDeleteCustomTheme}
        />

        <div className="h-4 w-px shrink-0 bg-surface-hover/70" />

        <button
          onClick={() => { setReadingMode(false); setPanel((p) => (p === 'zhisi' ? null : 'zhisi')); }}
          className={`flex items-center gap-1 px-2 py-0.5 rounded text-xs transition-colors ${
            panel === 'zhisi' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
          }`}
        >
          <StickyNote size={13} />
          <span className="hidden xl:inline">智思</span>
        </button>
        <button
          onClick={() => { setReadingMode(false); setPanel((p) => (p === 'notes' ? null : 'notes')); }}
          className={`flex items-center gap-1 px-2 py-0.5 rounded text-xs transition-colors ${
            panel === 'notes' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
          }`}
        >
          <FileText size={13} />
          <span className="hidden xl:inline">笔记</span>
        </button>
        <button
          onClick={() => { setReadingMode(false); setPanel((p) => (p === 'compare' ? null : 'compare')); }}
          title="PDF ↔ 文本双栏对照"
          className={`flex items-center gap-1 px-2 py-0.5 rounded text-xs transition-colors ${
            panel === 'compare' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
          }`}
        >
          <Columns2 size={13} />
          <span className="hidden xl:inline">对照</span>
        </button>
        <div className="h-4 w-px shrink-0 bg-surface-hover/70" />
        <button
          onClick={async () => {
            if (readingMode) { setReadingMode(false); return; }
            const existing = layout ?? await paperLayoutGet(paperId).catch(() => null);
            if (existing) {
              setLayout(existing);
              setPanel('compare');
              setCompareView('layout');
              setLayoutRunOpen(false);
              setReadingMode(true);
              return;
            }
            const pageCount = Math.max(totalPages, paper?.page_count ?? 0);
            if (pageCount === 0) {
              await alert('尚未加载 PDF 页数，无法生成 AI 版式。', { title: '沉浸阅读', kind: 'warning' });
              return;
            }
            // Entering immersive reading without a layout must use the same
            // scope/mode/concurrency dialog as normal generation; otherwise
            // it silently makes a paid model call with an implicit mode.
            setLayoutImmersivePending(true);
            openLayoutScope(false);
          }}
          title={readingMode ? '退出沉浸阅读 (Esc)' : 'Markdown 单栏沉浸阅读'}
          className={`flex items-center gap-1 px-2 py-0.5 rounded text-xs transition-colors disabled:opacity-30 ${
            readingMode ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
          }`}
        >
          <BookOpen size={13} />
          <span className="hidden xl:inline">{readingMode ? '退出阅读' : '沉浸阅读'}</span>
        </button>
        <div className="h-4 w-px shrink-0 bg-surface-hover/70" />
        {/* Drawing tools */}
        <div className="flex items-center gap-0.5">
          <button
            onClick={() => {
              setDrawingTool((t) => t === 'pen' ? null : 'pen');
              setDrawingColor(DEFAULT_PEN_COLOR);
            }}
            className={`p-1 rounded transition-colors ${
              drawingTool === 'pen' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
            }`}
            title="画笔"
          >
            <Pencil size={14} />
          </button>
          <button
            onClick={() => {
              setDrawingTool((t) => t === 'highlighter' ? null : 'highlighter');
              setDrawingColor(DEFAULT_HIGHLIGHTER_COLOR);
            }}
            className={`p-1 rounded transition-colors ${
              drawingTool === 'highlighter' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
            }`}
            title="荧光笔"
          >
            <Highlighter size={14} />
          </button>
          <button
            onClick={() => setDrawingTool((t) => t === 'eraser' ? null : 'eraser')}
            className={`p-1 rounded transition-colors ${
              drawingTool === 'eraser' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'
            }`}
            title="橡皮擦"
          >
            <Eraser size={14} />
          </button>
          {drawingTool && drawingTool !== 'eraser' && (
            <div className="flex items-center gap-0.5 ml-1 pl-1 border-l border-surface-hover">
              {DRAWING_COLORS.map((c) => (
                <button
                  key={c}
                  onClick={() => setDrawingColor(c)}
                  className={`w-3.5 h-3.5 rounded-full border transition-transform ${
                    drawingColor === c ? 'border-text-primary scale-110' : 'border-transparent hover:scale-105'
                  }`}
                  style={{ backgroundColor: c }}
                  title={c}
                />
              ))}
            </div>
          )}
        </div>

        {/* More options dropdown */}
        <div ref={moreRef} className="relative">
          <button
            onClick={() => setMoreOpen((v) => !v)}
            className="p-1 rounded text-text-secondary hover:bg-surface-hover transition-colors"
            title="更多"
            aria-label="更多"
          >
            <MoreVertical size={16} />
          </button>
          {moreOpen && (
            <div className="absolute right-0 top-full mt-1 z-40 bg-surface border border-surface-hover rounded-lg shadow-xl py-1 min-w-[140px]">
              <button
                onClick={() => { setMoreOpen(false); setRotation((r) => (r + 270) % 360); pdfViewerRef.current?.rotateCcw(); }}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <RotateCcw size={13} />
                向左旋转
              </button>
              <button
                onClick={() => { setMoreOpen(false); setRotation((r) => (r + 90) % 360); pdfViewerRef.current?.rotateCw(); }}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <RotateCw size={13} />
                向右旋转
              </button>
              <button
                onClick={handleDownload}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <Download size={13} />
                下载
              </button>
              <button
                onClick={handlePrint}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <Printer size={13} />
                打印
              </button>
              <div className="my-1 border-t border-surface-hover/70" />
              <div className="px-3 pb-0.5 pt-1 text-[10px] uppercase tracking-wider text-text-secondary/40">导出</div>
              {[
                ['md', '导出 Markdown'],
                ['zip', '导出 ZIP'],
                ['html', '导出 HTML'],
              ].map(([kind, label]) => (
                <button
                  key={kind}
                  aria-disabled={!layoutReady}
                  title={!layoutReady ? '需要先完成 AI 版式识别' : layoutSummary && !layoutSummary.complete ? `已识别 ${layoutSummary.done_pages}/${layoutSummary.total_pages} 页，仅导出已识别内容` : label}
                  onClick={() => { void openPaperExport(kind as 'md' | 'zip' | 'html'); }}
                  className={`w-full flex items-center gap-2 px-3 py-1.5 text-xs transition-colors ${
                    layoutReady
                      ? 'text-text-secondary hover:bg-surface-hover hover:text-text-primary'
                      : 'text-text-secondary/40 cursor-not-allowed'
                  }`}
                >
                  <FileDown size={13} />
                  {label}
                </button>
              ))}
              <div className="my-1 border-t border-surface-hover/70" />
              <div className="px-3 pb-0.5 pt-1 text-[10px] uppercase tracking-wider text-text-secondary/40">AI 标注</div>
              <button
                onClick={() => { setMoreOpen(false); void handleToggleStructure(); }}
                className={`w-full flex items-center gap-2 px-3 py-1.5 text-xs transition-colors ${
                  showStructure ? 'text-primary hover:bg-primary/5' : 'text-text-secondary hover:bg-surface-hover hover:text-text-primary'
                }`}
              >
                <ScanSearch size={13} />
                显示标注
              </button>
              <button
                onClick={() => { setMoreOpen(false); setShowExportDialog(true); }}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <Download size={13} />
                导出识别请求
              </button>
              <button
                onClick={() => { setMoreOpen(false); setShowImportDialog(true); }}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <Upload size={13} />
                导入识别结果
              </button>
              <div className="my-1 border-t border-surface-hover/70" />
              <button
                onClick={() => { setMoreOpen(false); void handleExportLayoutBundle(); }}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <PackageOpen size={13} />
                导出 AI 版式包
              </button>
              <button
                onClick={() => { setMoreOpen(false); void handleImportLayoutBundle(); }}
                className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover hover:text-text-primary transition-colors"
              >
                <ArchiveRestore size={13} />
                导入 AI 版式包
              </button>
            </div>
          )}
        </div>
      </div>

      {/* PDF + Sidebars + Snippet Panel */}
      <div ref={layoutRef} className="flex-1 flex min-h-0">
        {/* Left sidebar: outline or thumbnails */}
        {leftSidebar && !readingMode && (
          <>
            <div className="shrink-0 border-r border-surface-hover bg-surface/20" style={{ width: leftSidebarWidth }}>
              {leftSidebar === 'outline' && pdfDoc && (
                <PdfOutline
                  doc={pdfDoc}
                  onJumpToPage={(p) => pdfViewerRef.current?.jumpToPage(p)}
                />
              )}
              {leftSidebar === 'thumbnails' && pdfDoc && (
                <PdfThumbnails
                  doc={pdfDoc}
                  currentPage={currentPage}
                  rotation={rotation}
                  onSelect={(p) => pdfViewerRef.current?.jumpToPage(p)}
                />
              )}
            </div>
            <div
              onMouseDown={onLeftResizeMouseDown}
              className="group relative w-2 shrink-0 cursor-col-resize touch-none"
              style={{ userSelect: 'none' }}
            >
              <div className="pointer-events-none absolute inset-y-0 left-1/2 w-px -translate-x-1/2 bg-surface-hover/30 transition-colors group-hover:bg-primary/50 group-active:bg-primary" />
            </div>
          </>
        )}

        {/* PDF area */}
        <div className={readingMode ? 'hidden' : 'flex-1 min-w-0 relative'}>
          {pdfLoading ? (
            <div className="flex items-center justify-center h-full text-text-secondary">
              <Loader2 size={24} className="animate-spin mr-2" />加载 PDF...
            </div>
          ) : pdfUrl ? (
            <>
              <div className="h-full">
                <PdfViewer
                  ref={pdfViewerRef}
                  src={pdfUrl}
                  initialPage={savedReaderState.page}
                  initialZoom={savedReaderState.zoom}
                  onPageChange={setCurrentPage}
                  anchorHighlight={anchorHighlight}
                  onTotalPages={setTotalPages}
                  onZoomChange={setDisplayZoom}
                  onTextSelect={handleTextSelect}
                  onSelectionClear={() => setToolbarSelection(null)}
                  clearSelectionSignal={clearSelectionSignal}
                  highlightTarget={highlightTarget}
                  structureOverlays={showStructure ? structureOverlays : null}
                  regionSelecting={!!rectRegionTarget}
                  onRegionSelected={handleRectangleSelected}
                  drawingTool={drawingTool}
                  drawingColor={drawingColor}
                  strokes={strokes}
                  onStrokesChange={setStrokes}
                  password={password}
                  onPasswordSubmit={handlePasswordSubmit}
                  onDocumentLoaded={setPdfDoc}
                  pageTheme={pageTheme}
                  onPagePointClick={handlePagePointClick}
                />
              </div>
              {(textRegionTarget || rectRegionTarget) && (
                <div className="pointer-events-none absolute left-1/2 top-3 z-30 -translate-x-1/2 rounded border border-amber-400/40 bg-background/95 px-3 py-1 text-[11px] text-amber-300 shadow">
                  {textRegionTarget ? '在 PDF 中选中文字，然后点击「更新区域」' : '在 PDF 中拖拽框选区域，松开后自动应用'}
                </div>
              )}
              {toolbarSelection && (
                <SelectionToolbar
                  selection={toolbarSelection}
                  onCopy={handleCopy}
                  onSnippet={handleSnippet}
                  onTranslate={handleTranslateSelection}
                  onDismiss={handleToolbarDismiss}
                  onUpdateRegion={textRegionTarget && toolbarSelection?.pageIndex === textRegionTarget.page ? handleUpdateTextRegion : undefined}
                />
              )}
              {translateSel && (
                <TranslatePopover
                  selection={translateSel}
                  targetLang={translateTargetLang}
                  onSave={handleSaveTranslationToZhisi}
                  onClose={() => setTranslateSel(null)}
                />
              )}
              <ExportStructureInputDialog
                isOpen={showExportDialog}
                onClose={() => setShowExportDialog(false)}
                paperId={paperId}
                totalPages={totalPages}
                currentPage={currentPage}
              />
              <ImportStructureOutputDialog
                isOpen={showImportDialog}
                onClose={() => setShowImportDialog(false)}
                paperId={paperId}
                onImported={async () => {
                  const data = await paperLayoutGet(paperId);
                  setLayout(data);
                  if (showStructure) buildStructureOverlays(data);
                }}
              />
            </>
          ) : pdfError ? (
            <div className="flex flex-col items-center justify-center h-full text-text-secondary text-sm gap-2 px-6">
              <p>PDF 加载失败</p>
              <p className="text-xs text-text-secondary/50 break-all text-center max-w-md">{pdfError}</p>
              {pdfError.includes('不存在') && (
                <p className="text-xs text-text-secondary/50 text-center max-w-md">
                  该文件可能尚未同步到本机：50MB 以上的文件需对端在线后经中继分片拉取，200MB 以上需两台设备同时在线（P2P 直连）。
                </p>
              )}
              <button
                onClick={() => setPdfReloadKey((k) => k + 1)}
                className="mt-1 px-3 py-1.5 bg-surface border border-surface-hover rounded-lg text-xs hover:bg-surface-hover transition-colors"
              >
                重试
              </button>
            </div>
          ) : (
            <div className="flex items-center justify-center h-full text-text-secondary/60 text-sm">
              无 PDF 文件
            </div>
          )}
        </div>

        {/* Right panel: 智思 snippets or paper notes */}
        {panel && (
          <>
            {/* Resize handle */}
            {!readingMode && <div
              onMouseDown={onResizeMouseDown}
              className="group relative w-2 shrink-0 cursor-col-resize touch-none"
              style={{ userSelect: 'none' }}
            >
              <div className="pointer-events-none absolute inset-y-0 left-1/2 w-px -translate-x-1/2 bg-surface-hover/30 transition-colors group-hover:bg-primary/50 group-active:bg-primary" />
            </div>}
            <div className={readingMode ? 'relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden' : 'relative flex min-h-0 shrink-0 flex-col overflow-hidden'} style={readingMode ? undefined : { width: panelWidth }}>
              {panel === 'compare' && (
                <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-hover px-3 py-1.5">
                  <div className="flex items-center overflow-hidden rounded border border-surface-hover text-xs">
                    <button
                      onClick={() => { setReadingMode(false); setCompareView('text'); }}
                      className={`px-2 py-0.5 ${compareView === 'text' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'}`}
                    >
                      文本
                    </button>
                    <button
                      onClick={() => setCompareView('layout')}
                      className={`flex items-center gap-1 px-2 py-0.5 ${compareView === 'layout' ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'}`}
                    >
                      <span className="rounded bg-primary/15 px-1 py-[1px] text-[9px] font-semibold leading-none text-primary">AI</span>
                      <span>Markdown</span>
                    </button>
                  </div>
                  <button
                    onClick={() => {
                      if (transRunning) { void (compareView === 'layout' ? handleTranslateLayout() : handleTranslateAll()); return; }
                      if (compareView === 'layout') { setShowTranslateScope(true); return; }
                      setShowTextTranslateScope(true);
                    }}
                    disabled={compareView === 'layout' ? !layout : !compareParagraphs}
                    className={`flex items-center gap-1 rounded px-2 py-0.5 text-xs ${transRunning ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover disabled:opacity-40'}`}
                    title={transRunning ? '取消翻译（已完成结果会保留在缓存）' : '翻译当前视图，结果缓存到本地'}
                  >
                    {transRunning ? <Square size={12} /> : <Languages size={13} />}
                    {transRunning ? '中止' : '翻译'}
                  </button>
                  <div className="flex items-center overflow-hidden rounded border border-surface-hover text-xs">
                    {(['orig', 'bilingual', 'trans'] as const).map((m) => (
                      <button
                        key={m}
                        onClick={() => setTransMode(m)}
                        className={`px-1.5 py-0.5 ${transMode === m ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'}`}
                      >
                        {m === 'orig' ? '原文' : m === 'bilingual' ? '双语' : '译文'}
                      </button>
                    ))}
                  </div>
                  {readingMode && (
                    <button
                      onClick={() => setReadingTocOpen((v) => !v)}
                      disabled={!hasLayoutHeadings}
                      className={`ml-auto flex items-center gap-1 rounded border px-1.5 py-0.5 text-xs transition-colors disabled:opacity-30 ${readingTocOpen ? 'border-primary/30 bg-primary/10 text-primary' : 'border-surface-hover text-text-secondary hover:bg-surface-hover'}`}
                      title={hasLayoutHeadings ? '显示/隐藏目录' : '当前文档没有标题'}
                    >
                      <ListTree size={12} />
                      目录
                    </button>
                  )}
                  {readingMode && (
                    <div className={`${hasLayoutHeadings ? '' : 'ml-auto'} flex items-center overflow-hidden rounded border border-surface-hover text-xs`}>
                      <span className="px-1.5 py-0.5 text-[10px] text-text-secondary/40">宽度</span>
                      {([['standard', '标准'], ['wide', '宽'], ['full', '全宽']] as const).map(([id, label]) => (
                        <button
                          key={id}
                          onClick={() => setReadingWidth(id)}
                          className={`px-1.5 py-0.5 ${readingWidth === id ? 'bg-primary/10 text-primary' : 'text-text-secondary hover:bg-surface-hover'}`}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              )}
              <div className="min-h-0 min-w-0 flex-1">
              {panel === 'zhisi' ? (
                <SnippetPanel
                  paperId={paperId}
                  totalPages={totalPages}
                  onJumpToSnippet={handleJumpToSnippet}
                />
              ) : panel === 'compare' ? (
                compareView === 'layout' ? (
                  <LayoutComparePanel
                    paperId={paperId}
                    layout={layout}
                    generating={effectiveLayoutGenerating}
                    loading={layoutLoading && !layout}
                    error={layoutError}
                    onGenerate={handleGenerateLayout}
                    onRetryPage={handleRegeneratePage}
                    onRetryAllFailed={handleRetryAllFailed}
                    pageGenerating={layoutPageGenerating}
                    queuedPages={layoutQueuedPages}
                    onCancel={handleCancelLayout}
                    cancelling={layoutCancelling}
                    progress={effectiveLayoutProgress}
                    onShowRun={() => { if (readingMode) setReadingMode(false); setLayoutRunOpen(true); }}
                    activeBlockId={activeLayoutBlockId}
                    displayMode={transMode}
                    translations={layoutTranslations}
                    translationErrors={layoutTransErrors}
                    onRetryBlock={handleRetryLayoutBlock}
                    onTranslateBlock={handleTranslateLayoutBlock}
                    onTranslateTitle={handleTranslateLayoutTitle}
                    blockTranslating={layoutBlockTranslating}
                    titleTranslating={layoutTitleTranslating}
                    onBlockClick={handleLayoutBlockClick}
                    onFieldClick={handleLayoutFieldClick}
                    selectedBlockIds={selectedBlockIds}
                    onToggleBlockSelection={toggleBlockSelection}
                    onMergeSelected={() => setMergeDialogOpen(true)}
                    onClearSelection={clearBlockSelection}
                    onUnmergeBlock={handleUnmergeBlock}
                    onSplitFlow={handleSplitFlow}
                    onSplitBlock={handleSplitBlock}
                    onPreviewLine={handlePreviewLine}
                    onUndoSplit={handleUndoSplit}
                    onReprocessIndex={handleReprocessIndex}
                    immersive={readingMode}
                    readingWidth={readingWidth}
                    tocOpen={readingMode && readingTocOpen}
                    tocPinned={tocPinned}
                    onCloseToc={() => setReadingTocOpen(false)}
                    regionTargetId={textRegionTarget?.block.id ?? rectRegionTarget?.block.id ?? null}
                    onUpdateBlock={handleUpdateBlock}
                    onSaveBlockImage={handleSaveBlockImage}
                    onStartRegion={handleStartRegion}
                  />
                ) : compareError ? (
                  <div className="flex items-center justify-center h-full px-4 text-center text-xs text-red-400">
                    {compareError}
                  </div>
                ) : (
                  <ComparePanel
                    paragraphs={compareParagraphs}
                    currentPage={currentPage}
                    activeIndex={activeParagraph}
                    onParagraphClick={handleParagraphClick}
                    followPage={false}
                    displayMode={transMode}
                    translations={translations}
                    translationErrors={transErrors}
                    onRetryParagraph={handleRetryParagraph}
                    onTranslateParagraph={handleTranslateParagraph}
                    paragraphTranslating={paragraphTranslating}
                  />
                )
              ) : (
                <NotesTab paperId={paperId} />
              )}
              </div>
            </div>
            {panel === 'compare' && compareView === 'layout' && layoutRunOpen && (
              <>
                <div className="w-px shrink-0 bg-surface-hover/30" />
                <div className="h-full w-[360px] shrink-0 border-l border-surface-hover bg-background">
                  <LayoutRunSidebar
                    paperId={paperId}
                    layout={layout}
                    run={effectiveLayoutRun}
                    streams={layoutStreams}
                    progress={effectiveLayoutProgress}
                    generating={effectiveLayoutGenerating}
                    cancelling={layoutCancelling}
                    error={layoutError}
                    onClose={() => setLayoutRunOpen(false)}
                    onRegenerateAll={handleRegenerateAll}
                    onRegeneratePage={handleRegeneratePage}
                  />
                </div>
              </>
            )}
          </>
        )}
              <MergeBlocksDialog
                isOpen={mergeDialogOpen}
                blocks={selectedLayoutBlocks}
                busy={mergeBusy}
                error={mergeError}
                onClose={() => { if (!mergeBusy) { setMergeDialogOpen(false); setMergeError(null); } }}
                onConfirm={() => { void handleConfirmMerge(); }}
              />
              <LayoutGenerateScopeDialog
                isOpen={showLayoutScope}
                onClose={() => { setShowLayoutScope(false); setLayoutImmersivePending(false); }}
                paperId={paperId}
                totalPages={effectiveTotalPages}
                currentPage={currentPage}
                force={layoutScopeForce}
                detectBodyEnd={detectLayoutBodyEnd}
                onStart={(pages, mode, concurrency) => {
                  const immersive = layoutImmersivePending;
                  setLayoutImmersivePending(false);
                  void handleStartLayoutScope(pages, immersive, mode, concurrency);
                }}
              />
              <TextTranslateScopeDialog
                isOpen={showTextTranslateScope}
                onClose={() => setShowTextTranslateScope(false)}
                currentPage={currentPage}
                totalPages={effectiveTotalPages}
                countFor={textTranslateCountFor}
                initialConcurrency={translationConcurrency}
                onStart={handleStartTextTranslation}
              />
              <TranslateScopeDialog
                isOpen={showTranslateScope}
                onClose={() => setShowTranslateScope(false)}
                currentPage={currentPage}
                countFor={translationCountFor}
                sections={translationSections}
                initialScope={translationScope}
                initialConcurrency={translationConcurrency}
                onStart={handleStartScopeTranslation}
              />

      </div>
      <PaperExportModeDialog
        isOpen={paperExportKind !== null}
        format={paperExportKind}
        hasTranslations={Object.keys(layoutTranslations).length > 0}
        initialMode={paperExportMode}
        onClose={() => setPaperExportKind(null)}
        onConfirm={(mode) => {
          const kind = paperExportKind;
          setPaperExportKind(null);
          if (kind) void handlePaperExport(kind, mode);
        }}
      />
      {paperHtmlExport && (
        <div ref={paperHtmlHostRef} aria-hidden style={{ position: 'fixed', left: -10000, top: 0, width: 860 }} className="prose prose-invert max-w-none bg-background text-text-primary">
          <WikiMarkdown content={paperHtmlExport.markdown} notes={[]} onNavigate={() => {}} attachmentsDir={paperAssetDir} />
        </div>
      )}
    </div>
  );
}

// The root route renders a bare Outlet, so TanStack Router reuses the route
// component when navigating /reader/A → /reader/B. Keying the view by paperId
// forces a full remount per paper, so per-paper state (currentPage, zoom,
// region cache, pdfDoc, strokes, …) can never leak across papers.
export function ReaderPage() {
  const { paperId } = routeApi.useParams();
  return <ReaderView key={paperId} paperId={paperId} />;
}

