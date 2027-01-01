import { useEffect, useLayoutEffect, useMemo, useRef, useState, useCallback, useDeferredValue } from 'react';
import { useDialog } from '@/hooks/useDialog';
import {
  Check,
  BookOpen,
  Pen,
  MoreVertical,
  Link2,
  Columns2,
  Rows2,
  ExternalLink,
  Star,
  FileDown,
  Trash2,
  FolderOpen,
  History,
  Wand2,
  Code,
  KeyRound,
  List,
  Image as ImageIcon,
  Plus,
  ArrowUp,
  ArrowDown,
  Copy,
  ArrowDownAZ,
  ArrowDownZA,
} from 'lucide-react';
import { WikiMarkdown } from './WikiMarkdown';
import { PrintNotePortal } from './PrintNotePortal';
import { ExportPdfDialog, type PdfExportOptions } from './ExportPdfDialog';
import { hasFixableCitations } from '@/lib/noteCitations';
import { BacklinksPanel } from './BacklinksPanel';
import { OutlinePanel } from './OutlinePanel';
import { VersionHistoryDialog } from './VersionHistoryDialog';
import { LockedNoteCover } from './LockPasswordDialog';
import { ContextMenu, type ContextMenuItem } from '@/components/ui/ContextMenu';
import { escapePw } from '@/lib/passwordToken';
import { scanHeadings, mapHeadingsToEls, type HeadingItem } from '@/lib/headings';
import { readClipboardShot, shotStamp, base64ToBytes } from '@/lib/clipboardImage';
import katexCss from 'katex/dist/katex.min.css?raw';
import { saveTextFile, fileBrowserRevealInSystem, noteVersionRestore, vaultAttachmentsDir, saveAttachmentBytes, noteExportBundle, noteExportImageDataUrl, noteRecoveryGet, noteRecoveryPut, noteRecoveryClear, type NoteRecovery } from '@/lib/tauri';
import { isoToDisplayFull } from '@/lib/time';
import { EditorView } from '@codemirror/view';
import { MarkdownEditor, getTableMenuContext, applyTableMenuAction, toggleInlineMark, applyLineBlock, insertBlockTemplate, insertWikiLink, insertExternalLink, type TableMenuContext, type TableMenuActionId, type LineBlockAction, type BlockTemplate } from '@/components/editor/MarkdownEditor';
import type { Note, NoteVersion } from '@/lib/types';
import { parseNoteTags, parseNoteAliases } from '@/lib/types';
import { useNoteEditorStore, type NoteViewMode } from '@/stores/noteEditorStore';
import { useNotesSettingsStore } from '@/stores/notesSettingsStore';
import { useAllUnlockedSet } from '@/stores/noteLockStore';
import { computeHiddenSet, computeGateIds } from '@/lib/noteLock';

interface Props {
  note: Note;
  notes: Note[];
  onUpdate: (id: string, title: string, content: string) => Promise<void>;
  onUpdateAliases?: (id: string, aliases: string[]) => void;
  onNavigate: (id: string) => void;
  onCreateLink?: (title: string) => void;
  backlinkCount?: number;
  backlinks: { id: string; title: string; context: string; created_at: string }[];
  onDelete?: (id: string, confirmed?: boolean) => void;
  onToggleFavorite?: (id: string, fav: boolean) => void;
  onConvertMention?: (noteId: string) => void;
  /** Called after a version restore so the parent can refresh the note. */
  onVersionRestored?: () => void;
}

type ViewMode = NoteViewMode;

const SAVE_DEBOUNCE_MS = 1500;
/** Upper bound between saves while the user keeps typing without pausing. */
const SAVE_MAX_INTERVAL_MS = 5000;
/** Local crash-recovery draft (device-local, never synced). */
const RECOVERY_DEBOUNCE_MS = 1200;

// ── Component ──────────────────────────────────────────────────────────

/** Map the current window selection to UTF-16 offsets inside an element.
 *  Used when the title is selected while it is still the read-only `<h1>`:
 *  the selection must follow into the `<input>` that replaces it, otherwise
 *  typing/paste starts from a collapsed caret. Only non-empty selections are
 *  transferred — a plain click keeps the normal caret behaviour. */
function selectionOffsetsWithin(el: HTMLElement | null): { start: number; end: number } | null {
  if (!el) return null;
  const selection = window.getSelection();
  if (!selection || selection.rangeCount === 0 || selection.isCollapsed) return null;
  const range = selection.getRangeAt(0);
  if (!el.contains(range.startContainer) || !el.contains(range.endContainer)) return null;
  const before = range.cloneRange();
  before.selectNodeContents(el);
  before.setEnd(range.startContainer, range.startOffset);
  const start = before.toString().length;
  const end = start + range.toString().length;
  if (end <= start) return null;
  return { start, end };
}

export function NoteEditor({ note, notes, onUpdate, onUpdateAliases, onNavigate, onCreateLink, backlinkCount = 0, backlinks, onDelete, onToggleFavorite, onConvertMention, onVersionRestored }: Props) {
  const [content, setContent] = useState(note.content);
  /** Only set on an actual failed write; normal autosaves stay silent. */
  const [saveFailed, setSaveFailed] = useState(false);
  /** Bumped to re-run the autosave scheduler (retry after failure, etc.). */
  const [saveTick, setSaveTick] = useState(0);
  /** Bumped when IME composition ends, so a deferred save can be scheduled. */
  const [compositionEpoch, setCompositionEpoch] = useState(0);
  /** Local crash-recovery draft newer than the saved note, if any. */
  const [recovery, setRecovery] = useState<NoteRecovery | null>(null);
  const [cursorPos, setCursorPos] = useState(0);
  const [aliasInput, setAliasInput] = useState('');
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleInput, setTitleInput] = useState(note.title);
  const [mode, setMode] = useState<ViewMode>(() => useNoteEditorStore.getState().getState(note.id).mode);
  const [attachmentsDir, setAttachmentsDir] = useState<string | undefined>(undefined);
  const { alert, confirm } = useDialog();
  const [menuOpen, setMenuOpen] = useState(false);
  const [versionOpen, setVersionOpen] = useState(false);
  // Split-view synchronized scrolling (editor <-> preview).
  const viewRef = useRef<EditorView | null>(null);
  const previewScrollRef = useRef<HTMLDivElement | null>(null);
  const syncLockRef = useRef(false);
  const syncScroll = useCallback((source: 'editor' | 'preview') => {
    if (syncLockRef.current) return;
    const view = viewRef.current;
    const preview = previewScrollRef.current;
    if (!view || !preview) return;
    syncLockRef.current = true;
    try {
      const es = view.scrollDOM;
      const eh = Math.max(es.scrollHeight - es.clientHeight, 1);
      const ph = Math.max(preview.scrollHeight - preview.clientHeight, 1);
      if (source === 'editor') {
        preview.scrollTop = (es.scrollTop / eh) * ph;
      } else {
        es.scrollTop = (preview.scrollTop / ph) * eh;
      }
    } finally {
      setTimeout(() => {
        syncLockRef.current = false;
      }, 0);
    }
  }, []);
  const menuRef = useRef<HTMLDivElement>(null);
  const noteTags = useMemo(() => parseNoteTags(note), [note]);
  const aliases = useMemo(() => parseNoteAliases(note), [note]);
  // Global notes settings (device-local): editor/reading font size.
  const editorFontSize = useNotesSettingsStore((s) => s.editorFontSize);
  const editorLineWrap = useNotesSettingsStore((s) => s.editorLineWrap);
  // Outline panel: per-note state (like the view mode), persisted via
  // noteEditorStore. Notes never opened keep the default (closed).
  const outlineOpen = useNoteEditorStore((s) => s.states[note.id]?.outline ?? false);

  // View lock: gated = inside the subtree of a lock root (locked item that
  // has not been session-unlocked). The cover unlocks the whole gate chain at
  // once, so a note inside a locked folder releases the folder's subtree.
  const unlockedSet = useAllUnlockedSet();
  const hiddenSet = useMemo(() => computeHiddenSet(notes, unlockedSet), [notes, unlockedSet]);
  const lockedView = hiddenSet.has(note.id);
  const gateIds = useMemo(
    () => (lockedView ? computeGateIds(notes, note.id, unlockedSet) : []),
    [lockedView, notes, note.id, unlockedSet]
  );

  // Breadcrumb path relative to the notes root (parent chain), like Obsidian.
  const notePath = useMemo(() => {
    const byId = new Map(notes.map((n) => [n.id, n]));
    const parts: { id: string; title: string }[] = [
      { id: note.id, title: note.title || '未命名笔记' },
    ];
    let cur = note.parent_id;
    let hops = 0;
    while (cur && byId.has(cur) && hops < 50) {
      const parent = byId.get(cur)!;
      parts.unshift({ id: parent.id, title: parent.title || '未命名笔记' });
      cur = parent.parent_id;
      hops += 1;
    }
    return parts;
  }, [notes, note]);

  const saveVersionRef = useRef(0);
  const savedVersionRef = useRef(0);
  const saveInFlightRef = useRef(false);
  /** A draft loaded from a previous crash; must not be cleared by a save the
   *  user made before deciding whether to restore it. */
  const recoveryRef = useRef<NoteRecovery | null>(null);
  const maxSaveTimerRef = useRef<number | null>(null);
  const retrySaveTimerRef = useRef<number | null>(null);
  const composingRef = useRef(false);
  const cursorPosRef = useRef(0);
  const onUpdateRef = useRef(onUpdate);
  // Latest content / note id / title for flush-on-switch and per-note state
  // memory. Refs (not the effect closure) are used so a rename that happened
  // after the effect last ran isn't reverted by the flush.
  const contentRef = useRef(note.content);
  const noteIdRef = useRef(note.id);
  const titleRef = useRef(note.title);
  const titleInputRef = useRef<HTMLInputElement | null>(null);
  const titleHeadingRef = useRef<HTMLHeadingElement | null>(null);
  const titleSelectionRef = useRef<{ start: number; end: number } | null>(null);
  const titleComposingRef = useRef(false);

  useEffect(() => {
    noteIdRef.current = note.id;
    titleRef.current = note.title;
  }, [note.id, note.title]);

  // The title input lives outside CodeMirror, but autosave still re-renders
  // this component every few seconds. Some WebView re-renders drop the input's
  // text selection (the user then typed the new name on top of the old one).
  // Remember the selection and restore it after every render while editing.
  useLayoutEffect(() => {
    if (!editingTitle) {
      titleSelectionRef.current = null;
      return;
    }
    const el = titleInputRef.current;
    if (!el) return;
    // Restoring a range during IME composition breaks the candidate window.
    if (titleComposingRef.current) return;
    const sel = titleSelectionRef.current;
    if (!sel) {
      // Record whatever selection the browser created on focus (caret or, if
      // the WebView selected the title, the full range) — do not force a
      // selection of our own.
      if (document.activeElement === el) {
        titleSelectionRef.current = {
          start: el.selectionStart ?? 0,
          end: el.selectionEnd ?? 0,
        };
      }
      return;
    }
    if (document.activeElement !== el) return;
    if (el.selectionStart !== sel.start || el.selectionEnd !== sel.end) {
      el.setSelectionRange(sel.start, sel.end);
    }
  });

  useEffect(() => {
    onUpdateRef.current = onUpdate;
  }, [onUpdate]);

  const handleContentChange = useCallback((value: string) => {
    setContent(value);
    contentRef.current = value;
    saveVersionRef.current += 1;
  }, []);

  const handleCompositionChange = useCallback((composing: boolean) => {
    composingRef.current = composing;
    // Composition updates are normal doc changes; only schedule the save once
    // the candidate window closes, so we never write half-composed text or
    // reconfigure CodeMirror mid-composition.
    if (!composing) setCompositionEpoch((n) => n + 1);
  }, []);

  // Reset local state when the active note changes
  useEffect(() => {
    // Restore the per-note editor state (view mode, scroll, cursor)
    // remembered from the last time this note was open.
    const saved = useNoteEditorStore.getState().getState(note.id);
    setMode(saved.mode);
    setContent(note.content);
    contentRef.current = note.content;
    setTitleInput(note.title);
    setEditingTitle(false);
    setSaveFailed(false);
    composingRef.current = false;
    saveVersionRef.current = 0;
    savedVersionRef.current = 0;
    // Wait a frame so CodeMirror has swapped in the new document.
    requestAnimationFrame(() => {
      const view = viewRef.current;
      if (!view) return;
      view.scrollDOM.scrollTop = saved.scroll;
      const pos = Math.min(saved.cursor, view.state.doc.length);
      if (pos > 0) view.dispatch({ selection: { anchor: pos } });
    });
    return () => {
      if (maxSaveTimerRef.current != null) {
        window.clearTimeout(maxSaveTimerRef.current);
        maxSaveTimerRef.current = null;
      }
      if (retrySaveTimerRef.current != null) {
        window.clearTimeout(retrySaveTimerRef.current);
        retrySaveTimerRef.current = null;
      }
      // Flush pending edits before switching notes / unmounting: the debounced
      // autosave below is cancelled on teardown and would otherwise drop the
      // last edit. The local draft covers the async race if the app dies.
      if (saveVersionRef.current !== savedVersionRef.current) {
        const flushId = noteIdRef.current;
        const flushTitle = titleRef.current;
        const flushContent = contentRef.current;
        if (!recoveryRef.current) {
          void noteRecoveryPut(flushId, flushTitle, flushContent).catch(() => {});
        }
        onUpdateRef.current(flushId, flushTitle, flushContent)
          .catch((err) => console.error('flush on note switch:', err));
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [note.id]);

  // Adopt external content changes (AI 笔记整理的 note_write、同步落盘) while
  // the same note stays open — but only when there are no unsaved local edits.
  // A dirty editor keeps its text: its next autosave wins, and the external
  // version is preserved in the version history.
  useEffect(() => {
    const clean = saveVersionRef.current === savedVersionRef.current;
    if (!clean) return;
    if (note.content !== content) {
      setContent(note.content);
      contentRef.current = note.content;
    }
    if (note.title !== titleInput && !editingTitle) setTitleInput(note.title);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [note.content, note.title]);

  // Resolve the vault attachments directory for image rendering and paste/drop.
  useEffect(() => {
    let active = true;
    vaultAttachmentsDir(note.vault_id)
      .then((dir) => {
        if (active) setAttachmentsDir(dir);
      })
      .catch((err) => {
        console.error('attachments dir:', err);
        if (active) setAttachmentsDir(undefined);
      });
    return () => {
      active = false;
    };
  }, [note.vault_id]);

  // Commit a rename from the title row (single click to edit, Obsidian-style).
  const commitRename = useCallback(() => {
    setEditingTitle(false);
    const t = titleInput.trim();
    if (t && t !== note.title) {
      titleRef.current = t; // keep the autosave / flush-on-switch title up to date
      onUpdate(note.id, t, contentRef.current)
        .catch((err) => console.error('笔记重命名失败:', err));
    } else {
      setTitleInput(note.title);
    }
  }, [titleInput, note.title, note.id, onUpdate]);

  // Save scheduling:
  // - 1.5s debounce after the last edit (normal case)
  // - a 5s max interval while the user types continuously
  // - flush on blur / window hidden / note switch (below)
  // - never while IME composition is active
  // The UI deliberately stays quiet: no spinner per save, and a save response
  // must never rebuild the editor's CodeMirror extensions.
  const performSave = useCallback(async () => {
    if (composingRef.current) return;
    if (saveVersionRef.current === savedVersionRef.current) return;
    if (saveInFlightRef.current) return;
    saveInFlightRef.current = true;
    if (maxSaveTimerRef.current != null) {
      window.clearTimeout(maxSaveTimerRef.current);
      maxSaveTimerRef.current = null;
    }
    if (retrySaveTimerRef.current != null) {
      window.clearTimeout(retrySaveTimerRef.current);
      retrySaveTimerRef.current = null;
    }
    // Snapshot the version before the request: content typed while the IPC is
    // in flight leaves the editor dirty and schedules the next save.
    const version = saveVersionRef.current;
    const savedNoteId = note.id;
    const savedTitle = titleRef.current;
    const savedContent = contentRef.current;
    let failed = false;
    try {
      await onUpdateRef.current(savedNoteId, savedTitle, savedContent);
      if (noteIdRef.current !== savedNoteId) {
        // The tab switched while the old note's save was in flight. The write
        // itself is valid; just never let its version bookkeeping leak into
        // the newly opened note.
        return;
      }
      savedVersionRef.current = version;
      const stillDirty = saveVersionRef.current !== savedVersionRef.current;
      setSaveFailed(false);
      if (stillDirty) {
        setSaveTick((n) => n + 1);
      } else if (!recoveryRef.current) {
        // Only clear the local draft when there is no pending crash draft the
        // user has not decided on yet.
        void noteRecoveryClear(savedNoteId).catch(() => {});
      }
    } catch (err) {
      console.error('autosave:', err);
      if (noteIdRef.current !== savedNoteId) {
        void noteRecoveryPut(savedNoteId, savedTitle, savedContent).catch(() => {});
        return;
      }
      failed = true;
      setSaveFailed(true);
      // Keep a device-local draft so a crash/offline session cannot lose the
      // edit; retry once after the max interval.
      void noteRecoveryPut(savedNoteId, savedTitle, savedContent).catch(() => {});
      if (retrySaveTimerRef.current == null) {
        retrySaveTimerRef.current = window.setTimeout(() => {
          retrySaveTimerRef.current = null;
          setSaveTick((n) => n + 1);
        }, SAVE_MAX_INTERVAL_MS);
      }
    } finally {
      saveInFlightRef.current = false;
      // On failure the 5s retry timer below owns the next attempt; on success
      // or a cross-note completion, schedule immediately if still dirty.
      if (!failed && !composingRef.current && saveVersionRef.current !== savedVersionRef.current) {
        setSaveTick((n) => n + 1);
      }
    }
  }, [note.id]);

  useEffect(() => {
    if (saveVersionRef.current === savedVersionRef.current) {
      if (maxSaveTimerRef.current != null) {
        window.clearTimeout(maxSaveTimerRef.current);
        maxSaveTimerRef.current = null;
      }
      return;
    }
    if (composingRef.current) return;
    if (saveInFlightRef.current) return;
    const debounce = window.setTimeout(() => {
      void performSave();
    }, SAVE_DEBOUNCE_MS);
    if (maxSaveTimerRef.current == null) {
      maxSaveTimerRef.current = window.setTimeout(() => {
        maxSaveTimerRef.current = null;
        void performSave();
      }, SAVE_MAX_INTERVAL_MS);
    }
    return () => window.clearTimeout(debounce);
  }, [content, note.id, compositionEpoch, saveTick, performSave]);

  // Device-local crash-recovery draft (not synced). Written while dirty; a
  // successful autosave deletes it.
  useEffect(() => {
    if (saveVersionRef.current === savedVersionRef.current) return;
    if (composingRef.current) return;
    // Do not overwrite a draft from a previous crash until the user decides
    // whether to restore or discard it.
    if (recoveryRef.current) return;
    const timer = window.setTimeout(() => {
      // The save may have completed (or composition resumed) while the timer
      // was pending.
      if (saveVersionRef.current === savedVersionRef.current) return;
      if (composingRef.current) return;
      void noteRecoveryPut(note.id, titleRef.current, contentRef.current).catch(() => {});
    }, RECOVERY_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [content, note.id, compositionEpoch]);

  // Offer a draft left by a crash or a failed/offline save. A draft older than
  // the saved note (e.g. another device won the merge) is discarded silently.
  useEffect(() => {
    let active = true;
    recoveryRef.current = null;
    setRecovery(null);
    noteRecoveryGet(note.id)
      .then((draft) => {
        if (!active || !draft) return;
        if (draft.content === note.content) {
          void noteRecoveryClear(note.id).catch(() => {});
          return;
        }
        const draftAt = Date.parse(draft.saved_at);
        const noteAt = Date.parse(note.updated_at);
        if (!Number.isNaN(draftAt) && !Number.isNaN(noteAt) && draftAt < noteAt) {
          void noteRecoveryClear(note.id).catch(() => {});
          return;
        }
        recoveryRef.current = draft;
        setRecovery(draft);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
    // Only on note switch: autosave updates note.content/updated_at and must
    // not re-prompt for a draft the user is already editing.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [note.id]);

  // Flush when the window loses focus or is hidden. Async IPC cannot be
  // guaranteed in beforeunload, but it gives the common case a chance; the
  // local recovery draft covers the rest.
  useEffect(() => {
    const flush = () => {
      if (composingRef.current) return;
      void performSave();
    };
    const onVisibility = () => {
      if (document.hidden) flush();
    };
    window.addEventListener('blur', flush);
    window.addEventListener('beforeunload', flush);
    document.addEventListener('visibilitychange', onVisibility);
    return () => {
      window.removeEventListener('blur', flush);
      window.removeEventListener('beforeunload', flush);
      document.removeEventListener('visibilitychange', onVisibility);
    };
  }, [performSave]);

  const restoreRecovery = useCallback(() => {
    if (!recovery) return;
    setContent(recovery.content);
    contentRef.current = recovery.content;
    if (recovery.title) {
      setTitleInput(recovery.title);
      titleRef.current = recovery.title;
    }
    saveVersionRef.current += 1;
    recoveryRef.current = null;
    setRecovery(null);
    setSaveTick((n) => n + 1);
  }, [recovery]);

  const discardRecovery = useCallback(() => {
    if (!recovery) return;
    void noteRecoveryClear(recovery.note_id).catch(() => {});
    recoveryRef.current = null;
    setRecovery(null);
  }, [recovery]);

  const addAlias = useCallback(() => {
    const v = aliasInput.trim();
    if (!v || aliases.includes(v)) return;
    onUpdateAliases?.(note.id, [...aliases, v]);
    setAliasInput('');
  }, [aliasInput, aliases, onUpdateAliases, note.id]);

  const removeAlias = useCallback(
    (a: string) => onUpdateAliases?.(note.id, aliases.filter((x) => x !== a)),
    [aliases, onUpdateAliases, note.id]
  );

  // ── View mode & overflow menu ────────────────────────────────
  const toggleMode = useCallback((next: ViewMode) => {
    setMode((m) => {
      const v = m === next ? 'edit' : next;
      // Remember per-note so switching tabs restores the view mode.
      useNoteEditorStore.getState().setState(noteIdRef.current, { mode: v });
      return v;
    });
  }, []);

  // 导出PDF：先弹出导出选项（编号/封面），确认后渲染打印副本并打开系统
  // 打印对话框（GTK/WebView2 均支持另存为 PDF）。Markdown 原文导出见 handleExport。
  const [pdfOptionsOpen, setPdfOptionsOpen] = useState(false);
  const [printOptions, setPrintOptions] = useState<PdfExportOptions | null>(null);
  const handleExportPdf = useCallback(() => setPdfOptionsOpen(true), []);
  const handlePrintDone = useCallback(() => setPrintOptions(null), []);

  // Restore a note from a version snapshot, then let the parent refresh.
  const handleVersionRestore = useCallback(
    async (version: NoteVersion) => {
      try {
        await noteVersionRestore(version.id);
        onVersionRestored?.();
      } catch (err) {
        console.error('restore version:', err);
      }
    },
    [onVersionRestored]
  );

  const exportTitle = note.title || '未命名笔记';

  const handleExport = useCallback(async () => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: `${exportTitle}.md`,
        filters: [{ name: 'Markdown', extensions: ['md'] }],
      });
      if (!target) return;
      const result = await noteExportBundle(target, content, attachmentsDir ?? '', false);
      const missing = result.missing.length ? `；${result.missing.length} 张图片缺失` : '';
      await alert(`已导出：${result.images} 张图片${missing}`, { title: '导出Markdown', kind: 'success' });
    } catch (err) {
      await alert(String(err), { title: '导出失败', kind: 'error' });
    }
  }, [exportTitle, content, attachmentsDir]);

  const handleExportZip = useCallback(async () => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: `${exportTitle}.zip`,
        filters: [{ name: 'ZIP', extensions: ['zip'] }],
      });
      if (!target) return;
      const result = await noteExportBundle(target, content, attachmentsDir ?? '', true);
      const missing = result.missing.length ? `；${result.missing.length} 张图片缺失` : '';
      await alert(`已导出 ZIP：${result.images} 张图片${missing}`, { title: '导出 ZIP', kind: 'success' });
    } catch (err) {
      await alert(String(err), { title: '导出失败', kind: 'error' });
    }
  }, [exportTitle, content, attachmentsDir]);

  const [htmlExportTarget, setHtmlExportTarget] = useState<string | null>(null);
  const htmlExportHostRef = useRef<HTMLDivElement | null>(null);

  const handleExportHtml = useCallback(async () => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: `${exportTitle}.html`,
        filters: [{ name: 'HTML', extensions: ['html'] }],
      });
      if (target) setHtmlExportTarget(target);
    } catch (err) {
      console.error('export html:', err);
    }
  }, [exportTitle]);

  useEffect(() => {
    if (!htmlExportTarget) return;
    let cancelled = false;
    const timer = window.setTimeout(async () => {
      try {
        const host = htmlExportHostRef.current;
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
          const original = img.getAttribute('data-export-src') || '';
          try {
            if (original && !/^(https?:|data:|asset:)/i.test(original)) {
              img.setAttribute('src', await noteExportImageDataUrl(original, attachmentsDir ?? ''));
              continue;
            }
            const resp = await fetch(src);
            const blob = await resp.blob();
            const bytes = new Uint8Array(await blob.arrayBuffer());
            let binary = '';
            for (let i = 0; i < bytes.length; i += 0x8000) {
              binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
            }
            img.setAttribute('src', `data:${blob.type || 'image/png'};base64,${btoa(binary)}`);
          } catch {
            // Keep the asset URL if it cannot be embedded.
          }
        }
        if (cancelled) return;
        const clone = host.cloneNode(true) as HTMLElement;
        clone.querySelectorAll('button').forEach((b) => b.remove());
        const title = exportTitle.replace(/[<>&"]/g, (c) => ({ '<': '&lt;', '>': '&gt;', '&': '&amp;', '"': '&quot;' }[c] ?? c));
        const html = `<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>${title}</title>
<style>
body{max-width:820px;margin:40px auto;padding:0 24px;color:#1f2937;background:#fff;font:16px/1.75 -apple-system,BlinkMacSystemFont,"Segoe UI","Noto Sans SC",sans-serif}
h1,h2,h3,h4{line-height:1.3;margin:1.5em 0 .6em}h1{font-size:2em}h2{font-size:1.5em}h3{font-size:1.25em}
p{margin:.8em 0}a{color:#2563eb}img{max-width:100%;height:auto;border-radius:4px}
pre{background:#f3f4f6;padding:14px;border-radius:6px;overflow:auto}code{font-family:ui-monospace,SFMono-Regular,Consolas,monospace;font-size:.9em}
:not(pre)>code{background:#f3f4f6;padding:2px 4px;border-radius:3px}
blockquote{border-left:3px solid #d1d5db;margin:1em 0;padding-left:1em;color:#4b5563}
table{border-collapse:collapse;width:100%;margin:1em 0}th,td{border:1px solid #d1d5db;padding:6px 10px;text-align:left}
th{background:#f9fafb}.prose{max-width:none}${katexCss}
</style></head><body>${clone.innerHTML}</body></html>`;
        await saveTextFile(htmlExportTarget, html);
        await alert('已导出HTML', { title: '导出 HTML', kind: 'success' });
      } catch (err) {
        await alert(String(err), { title: '导出 HTML 失败', kind: 'error' });
      } finally {
        if (!cancelled) setHtmlExportTarget(null);
      }
    }, 350);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [htmlExportTarget, exportTitle]);

  // Close the overflow menu when clicking outside it.
  useEffect(() => {
    if (!menuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        setMenuOpen(false);
      }
    };
    window.addEventListener('mousedown', onDown);
    return () => window.removeEventListener('mousedown', onDown);
  }, [menuOpen]);

  // Open the note in a separate Tauri window. The slim note window reads the
  // note id from its URL (?note=<id>) and renders only that note.
  const handleOpenInNewWindow = useCallback(async () => {
    try {
      const { WebviewWindow } = await import('@tauri-apps/api/webviewWindow');
      const label = `note-${note.id}-${Date.now()}`;
      new WebviewWindow(label, {
        url: `index.html?note=${encodeURIComponent(note.id)}`,
        title: `${note.title || '未命名笔记'} - 思库`,
        width: 1000,
        height: 760,
        minWidth: 640,
        minHeight: 480,
        center: true,
        decorations: false,
        transparent: true,
        shadow: false,
      });
    } catch (err) {
      console.error('open note in new window:', err);
    }
  }, [note.id, note.title]);

  // Notes live in the database, so "reveal in system file manager" exports the
  // note to a .md file (user picks the location) and reveals that file.
  const handleReveal = useCallback(async () => {
    try {
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: `${note.title || '未命名笔记'}.md`,
        filters: [{ name: 'Markdown', extensions: ['md'] }],
      });
      if (!target) return;
      await noteExportBundle(target, content, attachmentsDir ?? '', false);
      await fileBrowserRevealInSystem(target);
    } catch (err) {
      console.error('reveal note:', err);
    }
  }, [note.title, content]);

  // Cursor position for the status bar (also remembered per note).
  const cursorListener = useMemo(
    () =>
      EditorView.updateListener.of((u) => {
        if (u.selectionSet) {
          const head = u.state.selection.main.head;
          if (head !== cursorPosRef.current) {
            cursorPosRef.current = head;
            setCursorPos(head);
            useNoteEditorStore.getState().setState(noteIdRef.current, { cursor: head });
          }
        }
      }),
    []
  );

  const words = useMemo(() => {
    return content.trim() === '' ? 0 : content.trim().split(/\s+/).length;
  }, [content]);
  const chars = content.length;
  const { line, col } = useMemo(() => {
    const before = content.slice(0, cursorPos);
    const lines = before.split('\n');
    return { line: lines.length, col: lines[lines.length - 1].length + 1 };
  }, [content, cursorPos]);

  // The preview pipeline (react-markdown + KaTeX) re-parses the whole document
  // on every render; defer it so typing in split/reading view stays responsive.
  const previewContent = useDeferredValue(content);

  // ── Outline panel ─────────────────────────────────────────────────
  // Items come from a raw-source line scan (fenced code skipped); jump
  // targets are source offsets in edit views and text-matched DOM headings in
  // reading view.
  const outlineItems = useMemo(() => scanHeadings(content), [content]);
  const [readingActiveIdx, setReadingActiveIdx] = useState(-1);

  // Reading view: current heading = the last one scrolled above a threshold
  // near the container top. rAF-throttled; also recomputed on content/mode
  // changes (the effect below) so opening the panel shows a sane state.
  const readingActiveRaf = useRef(0);
  const updateReadingActive = useCallback(() => {
    cancelAnimationFrame(readingActiveRaf.current);
    readingActiveRaf.current = requestAnimationFrame(() => {
      const container = previewScrollRef.current;
      if (!container) return;
      const els = mapHeadingsToEls(container, outlineItems);
      const threshold = container.getBoundingClientRect().top + 80;
      let idx = -1;
      for (let i = 0; i < els.length; i++) {
        const el = els[i];
        if (el && el.getBoundingClientRect().top <= threshold) idx = i;
      }
      setReadingActiveIdx(idx);
    });
  }, [outlineItems]);

  useEffect(() => {
    if (mode === 'reading' && outlineOpen) updateReadingActive();
    return () => cancelAnimationFrame(readingActiveRaf.current);
  }, [content, mode, outlineOpen, updateReadingActive]);

  // Edit/source/split views: current heading follows the caret (cursorPos is
  // already tracked for the status bar).
  const activeHeadingIdx = useMemo(() => {
    if (mode === 'reading') return readingActiveIdx;
    let idx = -1;
    for (let i = 0; i < outlineItems.length; i++) {
      if (outlineItems[i].offset <= cursorPos) idx = i;
      else break;
    }
    return idx;
  }, [mode, readingActiveIdx, outlineItems, cursorPos]);

  const handleOutlineJump = useCallback(
    (item: HeadingItem) => {
      if (mode === 'reading') {
        const container = previewScrollRef.current;
        if (!container) return;
        const idx = outlineItems.indexOf(item);
        const el = mapHeadingsToEls(container, outlineItems)[idx];
        if (el) {
          el.scrollIntoView({ block: 'start' });
          setReadingActiveIdx(idx);
        }
        return;
      }
      const view = viewRef.current;
      if (!view) return;
      view.dispatch({ selection: { anchor: item.offset }, scrollIntoView: true });
      view.focus();
    },
    [mode, outlineItems]
  );

  // Stable editor callbacks: inline closures here used to rebuild
  // MarkdownEditor's extensions array on every render (cursor moves included),
  // forcing a full CodeMirror reconfigure per keystroke.
  const handleEditorRef = useCallback((view: EditorView | null) => {
    viewRef.current = view;
  }, []);

  // Editor right-click menu: insert a `!pw[...]` password token at the caret
  // (rendered masked in the reading view and live preview). Selected text
  // becomes the token's content — escaped first (`\\` `\]` `|`, see
  // @/lib/passwordToken) — so existing plaintext can be masked by selecting
  // it and right-clicking.
  //
  // Rendered tables get a structural menu instead (add/move/duplicate/delete
  // rows & columns, sort by column — see MarkdownEditor.applyTableMenuAction);
  // the password conversion is a menu item there, applied to the open cell
  // editor's selection.
  const [editorMenu, setEditorMenu] = useState<{
    x: number;
    y: number;
    hasSelection?: boolean;
    table?: { wrapEl: HTMLElement; ctx: TableMenuContext; input: HTMLInputElement | null };
  } | null>(null);
  const insertPasswordField = useCallback(() => {
    const view = viewRef.current;
    if (!view) return;
    const { from, to } = view.state.selection.main;
    const selected = view.state.doc.sliceString(from, to);
    const insert = `!pw[${escapePw(selected)}]`;
    view.dispatch({
      changes: { from, to, insert },
      // Caret inside the brackets when empty, after the token when wrapping.
      selection: { anchor: selected ? from + insert.length : from + 4 },
      scrollIntoView: true,
    });
    view.focus();
  }, []);

  // Editor right-click menu: paste a clipboard image (e.g. a screenshot taken
  // with Ctrl+Shift+S) — save it to the vault attachments directory and insert
  // the markdown image link at the caret. The clipboard is only read, never
  // cleared, so the image stays available to other apps. No-op (silently)
  // when the clipboard holds no image.
  const pasteClipboardImage = useCallback(async () => {
    const view = viewRef.current;
    if (!view) return;
    const shot = await readClipboardShot();
    if (!shot) return;
    try {
      const stamp = shotStamp();
      const relPath = await saveAttachmentBytes({
        bytes: base64ToBytes(shot.base64),
        filename: `截图-${stamp}.png`,
        vaultId: note.vault_id,
      });
      const pos = view.state.selection.main.from;
      const insert = `![截图-${stamp}.png](${relPath})`;
      view.dispatch({
        changes: { from: pos, insert },
        selection: { anchor: pos + insert.length },
        scrollIntoView: true,
      });
      view.focus();
    } catch (err) {
      console.error('paste clipboard image:', err);
    }
  }, [note.vault_id]);
  const handleEditorScroll = useCallback(() => {
    syncScroll('editor');
    const top = viewRef.current?.scrollDOM.scrollTop;
    if (top != null) {
      useNoteEditorStore.getState().setState(noteIdRef.current, { scroll: top });
    }
  }, [syncScroll]);
  const editorExtensions = useMemo(() => [cursorListener], [cursorListener]);

  // Right-click menu for rendered tables: row/column structure ops (see
  // image4-style Obsidian menu). The password-token conversion used to be the
  // DEFAULT right-click action on a cell editor; it is now an explicit item.
  const tableMenuItems = (t: { wrapEl: HTMLElement; ctx: TableMenuContext; input: HTMLInputElement | null }): ContextMenuItem[] => {
    const { ctx } = t;
    const view = viewRef.current;
    const run = (action: TableMenuActionId) => () => {
      if (view) applyTableMenuAction(view, t.wrapEl, t.ctx, action);
    };
    const isHeader = ctx.kind !== 'body';
    const lastRow = ctx.rows - 1;
    const lastCol = ctx.cols - 1;
    const items: ContextMenuItem[] = [];
    if (t.input) {
      items.push({
        label: '转为密码字段',
        icon: <KeyRound size={13} />,
        onClick: () => {
          const input = t.input!;
          const start = input.selectionStart ?? input.value.length;
          const end = input.selectionEnd ?? start;
          const selected = input.value.slice(start, end);
          input.setRangeText(`!pw[${escapePw(selected)}]`, start, end, selected ? 'end' : 'start');
          if (!selected) input.setSelectionRange(start + 4, start + 4); // caret inside the brackets
        },
      });
    }
    items.push(
      {
        label: '行',
        icon: <Rows2 size={13} />,
        children: [
          { label: '在上方新增行', icon: <Plus size={13} />, disabled: isHeader, onClick: run('insert-row-above') },
          { label: '在下方新增行', icon: <Plus size={13} />, onClick: run('insert-row-below') },
          { label: '向上移动行', icon: <ArrowUp size={13} />, disabled: isHeader || ctx.row <= 2, separatorBefore: true, onClick: run('move-row-up') },
          { label: '向下移动行', icon: <ArrowDown size={13} />, disabled: isHeader || ctx.row >= lastRow, onClick: run('move-row-down') },
          { label: '复制行', icon: <Copy size={13} />, disabled: isHeader, separatorBefore: true, onClick: run('duplicate-row') },
          { label: '删除行', icon: <Trash2 size={13} />, disabled: isHeader, destructive: true, onClick: run('delete-row') },
        ],
      },
      {
        label: '列',
        icon: <Columns2 size={13} />,
        children: [
          { label: '在左侧新增列', icon: <Plus size={13} />, onClick: run('insert-col-left') },
          { label: '在右侧新增列', icon: <Plus size={13} />, onClick: run('insert-col-right') },
          { label: '向左移动列', icon: <ArrowUp size={13} className="-rotate-90" />, disabled: ctx.col === 0, separatorBefore: true, onClick: run('move-col-left') },
          { label: '向右移动列', icon: <ArrowDown size={13} className="-rotate-90" />, disabled: ctx.col >= lastCol, onClick: run('move-col-right') },
          { label: '复制列', icon: <Copy size={13} />, separatorBefore: true, onClick: run('duplicate-col') },
          { label: '删除列', icon: <Trash2 size={13} />, disabled: ctx.cols <= 1, destructive: true, onClick: run('delete-col') },
        ],
      },
      { label: '按列升序 (A–Z)', icon: <ArrowDownAZ size={13} />, separatorBefore: true, onClick: run('sort-asc') },
      { label: '按列降序 (Z–A)', icon: <ArrowDownZA size={13} />, onClick: run('sort-desc') },
    );
    return items;
  };

  // Full-featured editor context menu (outside tables). Clipboard actions use
  // navigator.clipboard directly — the webview has clipboard permission.
  const editorMenuItems = (hasSelection: boolean): ContextMenuItem[] => {
    const view = viewRef.current;
    if (!view) return [];
    const cut = async () => {
      const { from, to } = view.state.selection.main;
      if (from === to) return;
      await navigator.clipboard.writeText(view.state.doc.sliceString(from, to));
      view.dispatch({ changes: { from, to }, selection: { anchor: from } });
      view.focus();
    };
    const copy = async () => {
      const { from, to } = view.state.selection.main;
      if (from === to) return;
      await navigator.clipboard.writeText(view.state.doc.sliceString(from, to));
      view.focus();
    };
    const pasteText = async () => {
      const text = await navigator.clipboard.readText();
      if (!text) return;
      const { from, to } = view.state.selection.main;
      view.dispatch({ changes: { from, to, insert: text }, selection: { anchor: from + text.length } });
      view.focus();
    };
    const externalLink = async () => {
      let url = '';
      try {
        const clip = (await navigator.clipboard.readText()).trim();
        if (/^https?:\/\/\S+$/.test(clip)) url = clip;
      } catch { /* clipboard unavailable: caret lands in the parens */ }
      insertExternalLink(view, url);
    };
    const fmt = (marker: string) => () => toggleInlineMark(view, marker);
    const block = (action: LineBlockAction) => () => applyLineBlock(view, action);
    const tpl = (kind: BlockTemplate) => () => insertBlockTemplate(view, kind);
    return [
      { label: '新增链接', icon: <Link2 size={13} />, onClick: () => insertWikiLink(view) },
      { label: '新增外部链接', icon: <ExternalLink size={13} />, onClick: () => void externalLink() },
      {
        label: '文本格式',
        icon: <Pen size={13} />,
        separatorBefore: true,
        children: [
          { label: '加粗', onClick: fmt('**') },
          { label: '倾斜', onClick: fmt('*') },
          { label: '删除线', onClick: fmt('~~') },
          { label: '高亮', onClick: fmt('==') },
          { label: '代码', onClick: fmt('`') },
          { label: '数学', onClick: fmt('$') },
        ],
      },
      {
        label: '段落设置',
        icon: <List size={13} />,
        children: [
          { label: '无序列表', onClick: block('ul') },
          { label: '有序列表', onClick: block('ol') },
          { label: '任务列表', onClick: block('task') },
          { label: '1 级标题', separatorBefore: true, onClick: block('h1') },
          { label: '2 级标题', onClick: block('h2') },
          { label: '3 级标题', onClick: block('h3') },
          { label: '4 级标题', onClick: block('h4') },
          { label: '5 级标题', onClick: block('h5') },
          { label: '6 级标题', onClick: block('h6') },
          { label: '正文', separatorBefore: true, onClick: block('body') },
          { label: '引用', onClick: block('quote') },
        ],
      },
      {
        label: '插入',
        icon: <Plus size={13} />,
        children: [
          { label: '表格', onClick: tpl('table') },
          { label: '代码块', onClick: tpl('code') },
          { label: '数学块', onClick: tpl('math') },
          { label: '分隔线', onClick: tpl('hr') },
          { label: '标注', onClick: tpl('callout') },
        ],
      },
      { label: '剪切', disabled: !hasSelection, separatorBefore: true, onClick: () => void cut() },
      { label: '复制', disabled: !hasSelection, onClick: () => void copy() },
      { label: '粘贴', onClick: () => void pasteText() },
      { label: '以纯文本形式粘贴', onClick: () => void pasteText() },
      { label: '全选', onClick: () => { view.dispatch({ selection: { anchor: 0, head: view.state.doc.length } }); view.focus(); } },
      {
        label: '插入密码字段',
        icon: <KeyRound size={13} />,
        separatorBefore: true,
        onClick: insertPasswordField,
      },
      {
        label: '粘贴图片',
        icon: <ImageIcon size={13} />,
        onClick: () => void pasteClipboardImage(),
      },
    ];
  };

  // Obsidian-style quiet status: normal autosaves do not flip a label; only an
  // actual failed write is surfaced. The dot and text are static otherwise.
  const saveIndicator = saveFailed
    ? { dot: 'bg-red-400', text: '保存失败', title: '保存失败，草稿已保存在本机；恢复连接后会自动重试' }
    : { dot: 'bg-success/60', text: '自动保存', title: '更改会自动保存到本地' };

  const editorEl = (
    <div
      className="h-full"
      onContextMenu={(e) => {
        e.preventDefault();
        const target = e.target as HTMLElement;
        const view = viewRef.current;
        // Rendered table: structural menu (rows/columns/sort). The ContextMenu
        // preventDefaults mousedown, so an open cell editor keeps focus and its
        // selection while the menu is up — the password item can therefore wrap
        // the input's selection in place and structural actions commit the
        // pending edit in the same dispatch (see applyTableMenuAction).
        const tableWrap = target.closest<HTMLElement>('.cm-live-table');
        if (tableWrap && view) {
          const cellInput = target.closest<HTMLInputElement>('.cm-live-table-input');
          const cellEl = (cellInput?.closest('td, th') ?? target.closest('td, th')) as HTMLTableCellElement | null;
          if (!cellEl) return; // table chrome outside any cell: no menu
          const ctx = getTableMenuContext(view, tableWrap, cellEl);
          if (!ctx) return;
          setEditorMenu({ x: e.clientX, y: e.clientY, table: { wrapEl: tableWrap, ctx, input: cellInput } });
          return;
        }
        setEditorMenu({ x: e.clientX, y: e.clientY, hasSelection: !!view && !view.state.selection.main.empty });
      }}
    >
      <MarkdownEditor
      value={content}
      onChange={handleContentChange}
      notes={notes}
      currentNoteId={note.id}
      onNavigate={onNavigate}
      onCreateLink={onCreateLink}
      // Source mode (Obsidian-style): raw markdown, no live-preview rendering.
      livePreview={mode !== 'source'}
      editorRef={handleEditorRef}
      onEditorScroll={handleEditorScroll}
      onCompositionChange={handleCompositionChange}
      extensions={editorExtensions}
      vaultId={note.vault_id}
      attachmentsDir={attachmentsDir}
      fontSize={editorFontSize}
      lineWrap={editorLineWrap}
    />
    </div>
  );
  const previewEl = (
    <div
      ref={previewScrollRef}
      onScroll={() => {
        syncScroll('preview');
        if (outlineOpen) updateReadingActive();
      }}
      className="h-full overflow-y-auto p-8 md:px-16 prose prose-base prose-invert max-w-none"
      // Inline style overrides prose-base: Tailwind typography sizes children
      // in em, so the whole reading view scales from this one value.
      style={{ fontSize: `${editorFontSize}px` }}
    >
      <WikiMarkdown
        content={previewContent || ' '}
        notes={notes}
        onNavigate={onNavigate}
        onCreateLink={onCreateLink}
        attachmentsDir={attachmentsDir}
      />
    </div>
  );

  return (
    <div className="flex-1 min-w-0 flex flex-col h-full bg-background">
      {/* Obsidian-style tab bar: centered breadcrumb path + view toggle + overflow menu */}
      <div className="relative flex items-center px-6 pt-2.5 pb-0.5 shrink-0">
        {note.agent_edit_count > 0 &&
          (note.agent_edited_at && note.updated_at > note.agent_edited_at ? (
            // AI edited, but manually modified afterwards — weakened badge.
            <span
              className="flex items-center gap-1 text-[10px] px-1.5 py-0.5 rounded bg-surface-hover text-text-secondary/70 shrink-0"
              title={`由 AI 整理于 ${note.agent_edited_at}，其后有人工修改（最后修改 ${note.updated_at}）`}
            >
              <Wand2 size={10} /> AI 已整理 · 已人工修改
            </span>
          ) : (
            <span
              className="flex items-center gap-1 text-[10px] px-1.5 py-0.5 rounded bg-primary/10 text-primary shrink-0"
              title={note.agent_edited_at ? `最近由 AI 整理：${note.agent_edited_at}` : '已由 AI 整理'}
            >
              <Wand2 size={10} /> AI 已整理
            </span>
          ))}
        <div
          className="absolute left-1/2 -translate-x-1/2 max-w-[55%] truncate text-[11px] text-text-secondary/60 flex items-center"
          title={notePath.map((p) => p.title).join(' / ')}
        >
          {notePath.map((part, idx) => (
            <span key={part.id} className="flex items-center">
              {idx > 0 && <span className="mx-1 text-text-secondary/30">/</span>}
              <button
                onClick={() => onNavigate(part.id)}
                className={`hover:text-text-primary hover:underline ${
                  idx === notePath.length - 1 ? 'text-text-secondary/80 font-medium' : ''
                }`}
              >
                {part.title}
              </button>
            </span>
          ))}
        </div>
        <div className="flex items-center gap-0.5 ml-auto shrink-0">
          {!lockedView && (
            <>
          <button
            onClick={() => toggleMode('reading')}
            title={
              mode === 'reading'
                ? '该标签页处于阅读视图中，点击此处切换至编辑视图'
                : mode === 'backlinks'
                  ? '该标签页处于反向链接视图中，点击此处切换至阅读视图'
                  : '该标签页处于编辑视图中，点击此处切换至阅读视图'
            }
            className="p-1.5 rounded hover:bg-surface-hover text-text-secondary hover:text-text-primary"
          >
            {mode === 'reading' ? <Pen size={13} /> : <BookOpen size={13} />}
          </button>
          <div className="relative" ref={menuRef}>
            <button
              onClick={() => setMenuOpen((o) => !o)}
              title="更多操作"
              className="p-1.5 rounded hover:bg-surface-hover text-text-secondary hover:text-text-primary"
            >
              <MoreVertical size={13} />
            </button>
            {menuOpen && (
              <div className="absolute right-0 top-full z-50 mt-1 w-52 bg-surface border border-surface-hover rounded-lg shadow-xl py-1">
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    toggleMode('source');
                  }}
                >
                  <Code size={13} />
                  <span className="flex-1">源码模式</span>
                  {mode === 'source' && <Check size={13} className="text-primary" />}
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    toggleMode('backlinks');
                  }}
                >
                  <Link2 size={13} />
                  <span className="flex-1">在标签页中显示反向链接</span>
                  {mode === 'backlinks' && <Check size={13} className="text-primary" />}
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    toggleMode('split-h');
                  }}
                >
                  <Columns2 size={13} />
                  <span className="flex-1">左右分屏</span>
                  {mode === 'split-h' && <Check size={13} className="text-primary" />}
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    toggleMode('split-v');
                  }}
                >
                  <Rows2 size={13} />
                  <span className="flex-1">上下分屏</span>
                  {mode === 'split-v' && <Check size={13} className="text-primary" />}
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    useNoteEditorStore.getState().setState(noteIdRef.current, { outline: !outlineOpen });
                  }}
                >
                  <List size={13} />
                  <span className="flex-1">大纲</span>
                  {outlineOpen && <Check size={13} className="text-primary" />}
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    handleOpenInNewWindow();
                  }}
                >
                  <ExternalLink size={13} /> 在新窗口中打开
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    onToggleFavorite?.(note.id, !note.is_favorite);
                  }}
                >
                  <Star size={13} className={note.is_favorite ? 'text-yellow-400' : ''} />
                  {note.is_favorite ? '取消收藏' : '收藏'}
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    handleExport();
                  }}
                >
                  <FileDown size={13} /> 导出Markdown
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    handleExportZip();
                  }}
                >
                  <FileDown size={13} /> 导出ZIP
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    handleExportHtml();
                  }}
                >
                  <FileDown size={13} /> 导出HTML
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    handleExportPdf();
                  }}
                >
                  <FileDown size={13} /> 导出PDF
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    setVersionOpen(true);
                  }}
                >
                  <History size={13} /> 版本历史
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-text-secondary hover:bg-surface-hover hover:text-text-primary w-full text-left"
                  onClick={() => {
                    setMenuOpen(false);
                    handleReveal();
                  }}
                >
                  <FolderOpen size={13} /> 在系统资源管理器中显示
                </button>
                <button
                  className="flex items-center gap-2 px-3 py-1.5 text-[12px] text-red-400 hover:bg-red-500/10 w-full text-left"
                  onClick={async () => {
                    setMenuOpen(false);
                    // Folder delete is recursive — count descendants so the
                    // confirmation can say they go too.
                    const ids = [note.id];
                    for (let i = 0; i < ids.length; i++) {
                      for (const n of notes) {
                        if (n.parent_id === ids[i]) ids.push(n.id);
                      }
                    }
                    const childCount = ids.length - 1;
                    const ok = await confirm(
                      childCount > 0
                        ? `确定删除文件夹「${note.title}」吗？其中的 ${childCount} 个子项将一并删除，此操作不可撤销。`
                        : `确定删除笔记「${note.title}」吗？此操作不可撤销。`,
                      { danger: true }
                    );
                    if (ok) onDelete?.(note.id, true);
                  }}
                >
                  <Trash2 size={13} /> 删除
                </button>
              </div>
            )}
          </div>
            </>
          )}
        </div>
      </div>

      {/* Note title — single click to rename (Obsidian-style) */}
      <div className="px-6 pb-1 shrink-0">
        {editingTitle && !lockedView ? (
          <input
            ref={titleInputRef}
            autoFocus
            value={titleInput}
            onFocus={(e) => {
              const sel = titleSelectionRef.current;
              if (!sel || titleComposingRef.current) return;
              const el = e.currentTarget;
              const start = Math.max(0, Math.min(sel.start, el.value.length));
              const end = Math.max(0, Math.min(sel.end, el.value.length));
              if (start !== end) el.setSelectionRange(start, end);
            }}
            onChange={(e) => {
              setTitleInput(e.target.value);
              const el = e.currentTarget;
              titleSelectionRef.current = {
                start: el.selectionStart ?? 0,
                end: el.selectionEnd ?? 0,
              };
            }}
            onSelect={(e) => {
              const el = e.currentTarget;
              titleSelectionRef.current = {
                start: el.selectionStart ?? 0,
                end: el.selectionEnd ?? 0,
              };
            }}
            onMouseUp={(e) => {
              const el = e.currentTarget;
              titleSelectionRef.current = {
                start: el.selectionStart ?? 0,
                end: el.selectionEnd ?? 0,
              };
            }}
            onKeyUp={(e) => {
              const el = e.currentTarget;
              titleSelectionRef.current = {
                start: el.selectionStart ?? 0,
                end: el.selectionEnd ?? 0,
              };
            }}
            onCompositionStart={() => {
              titleComposingRef.current = true;
            }}
            onCompositionEnd={(e) => {
              titleComposingRef.current = false;
              const el = e.currentTarget;
              titleSelectionRef.current = {
                start: el.selectionStart ?? 0,
                end: el.selectionEnd ?? 0,
              };
            }}
            onClick={(e) => {
              const el = e.currentTarget;
              titleSelectionRef.current = {
                start: el.selectionStart ?? 0,
                end: el.selectionEnd ?? 0,
              };
            }}
            onBlur={commitRename}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                commitRename();
              }
              if (e.key === 'Escape') {
                setEditingTitle(false);
                setTitleInput(note.title);
              }
            }}
            className="w-full bg-transparent text-center text-2xl font-bold text-text-primary outline-none border-b border-primary/30 pb-0.5"
          />
        ) : (
          <h1
            ref={titleHeadingRef}
            className={`text-center text-2xl font-bold text-text-primary truncate transition-colors ${
              lockedView ? '' : 'cursor-text hover:text-success'
            }`}
            title={lockedView ? undefined : '单击重命名'}
            onClick={() => {
              if (lockedView) return;
              // If the user dragged/selected the title while it was still the
              // read-only h1, carry that exact range into the input that
              // replaces it. A plain click (collapsed selection) stays a
              // plain click; we never force select-all.
              const selected = note.title ? selectionOffsetsWithin(titleHeadingRef.current) : null;
              setTitleInput(note.title);
              titleSelectionRef.current = selected
                ? {
                    start: Math.min(selected.start, note.title.length),
                    end: Math.min(selected.end, note.title.length),
                  }
                : null;
              setEditingTitle(true);
            }}
          >
            {note.title || '未命名笔记'}
          </h1>
        )}
      </div>

      {/* Tags & aliases */}
      {!lockedView && (noteTags.length > 0 || aliases.length > 0 || onUpdateAliases) && (
        <div className="flex flex-wrap items-center gap-1 px-6 pb-1 shrink-0">
          {noteTags.map((t) => (
            <span key={t} className="px-1.5 py-0.5 rounded text-[10px] bg-primary/10 text-primary">
              #{t}
            </span>
          ))}
          {aliases.map((a) => (
            <span
              key={a}
              className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] bg-surface-hover text-text-secondary"
            >
              {a}
              {onUpdateAliases && (
                <button onClick={() => removeAlias(a)} className="hover:text-red-400" aria-label="删除别名">
                  ×
                </button>
              )}
            </span>
          ))}
          {onUpdateAliases && (
            <input
              value={aliasInput}
              onChange={(e) => setAliasInput(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  addAlias();
                }
              }}
              onBlur={addAlias}
              placeholder="+ 别名"
              className="w-20 bg-transparent text-[11px] text-text-secondary placeholder:text-text-secondary/40 outline-none"
            />
          )}
        </div>
      )}

      {!lockedView && recovery && (
        <div className="flex shrink-0 items-center gap-2 border-b border-amber-400/20 bg-amber-400/5 px-4 py-1.5 text-[11px]">
          <span className="text-amber-300">
            发现 {isoToDisplayFull(recovery.saved_at)} 的未保存草稿
          </span>
          <button
            onClick={restoreRecovery}
            className="rounded border border-amber-400/40 px-2 py-0.5 text-amber-300 hover:bg-amber-400/10 transition-colors"
          >
            恢复
          </button>
          <button
            onClick={discardRecovery}
            className="rounded border border-surface-hover px-2 py-0.5 text-text-secondary hover:bg-surface-hover transition-colors"
          >
            丢弃
          </button>
        </div>
      )}

      {/* Editor / Reading / Split / Backlinks views (+ outline panel) — a
          locked note replaces the whole region with the unlock cover. */}
      {lockedView ? (
        <div className="flex-1 min-h-0 relative overflow-hidden">
          <LockedNoteCover note={note} gateIds={gateIds} />
        </div>
      ) : (
      <div className="flex-1 min-h-0 relative overflow-hidden flex">
        <div className="flex-1 min-w-0 min-h-0 relative overflow-hidden">
          {mode === 'backlinks' ? (
            <BacklinksPanel
              activeNote={note}
              notes={notes}
              backlinks={backlinks}
              onNavigate={onNavigate}
              onConvertMention={onConvertMention}
            />
          ) : mode === 'reading' ? (
            previewEl
          ) : mode === 'split-h' || mode === 'split-v' ? (
            <div className={`flex h-full ${mode === 'split-v' ? 'flex-col' : ''}`}>
              <div className={`min-h-0 min-w-0 ${mode === 'split-h' ? 'w-1/2' : 'h-1/2'}`}>{editorEl}</div>
              <div className={mode === 'split-h' ? 'w-px bg-surface-hover' : 'h-px bg-surface-hover'} />
              <div className={`min-h-0 min-w-0 ${mode === 'split-h' ? 'w-1/2' : 'h-1/2'}`}>{previewEl}</div>
            </div>
          ) : (
            editorEl
          )}
        </div>
        {outlineOpen && mode !== 'backlinks' && (
          <OutlinePanel items={outlineItems} activeIdx={activeHeadingIdx} onJump={handleOutlineJump} />
        )}
      </div>
      )}

      {/* Status bar */}
      {lockedView ? (
        <div className="flex items-center justify-between px-4 py-1.5 border-t border-surface-hover text-[11px] text-text-secondary/70 gap-4 shrink-0">
          <span>已锁定</span>
        </div>
      ) : (
      <div className="flex items-center justify-between px-4 py-1.5 border-t border-surface-hover text-[11px] text-text-secondary/70 gap-4 shrink-0">
        <div
          className={`flex min-w-[72px] items-center gap-1.5 ${saveFailed ? 'text-red-400' : 'text-text-secondary/50'}`}
          title={saveIndicator.title}
        >
          <span className={`h-1.5 w-1.5 shrink-0 rounded-full ${saveIndicator.dot}`} />
          <span>{saveIndicator.text}</span>
        </div>
        <div className="flex items-center gap-4">
          <div className="flex items-center gap-1.5">
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
              <path d="M4 11a9 9 0 0 1 9 9" />
              <path d="M4 4a16 16 0 0 1 16 16" />
              <circle cx="5" cy="19" r="1" />
            </svg>
            <span>{backlinkCount} 条反向链接</span>
          </div>
          <div className="flex items-center gap-1.5">
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
              <path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5L14.5 2z" />
              <polyline points="14 2 14 8 20 8" />
            </svg>
            <span>{words} 个词</span>
          </div>
          <span>{chars} 个字符</span>
          <span>行 {line}, 列 {col}</span>
        </div>
      </div>
      )}

      {versionOpen && (
        <VersionHistoryDialog
          current={note}
          onRestore={handleVersionRestore}
          onClose={() => setVersionOpen(false)}
        />
      )}

      {pdfOptionsOpen && (
        <ExportPdfDialog
          noteTitle={note.title}
          canFixCitations={hasFixableCitations(content)}
          onCancel={() => setPdfOptionsOpen(false)}
          onConfirm={(opts) => {
            setPdfOptionsOpen(false);
            setPrintOptions(opts);
          }}
        />
      )}

      {printOptions && (
        <PrintNotePortal
          note={note}
          content={content}
          notes={notes}
          attachmentsDir={attachmentsDir}
          options={printOptions}
          onDone={handlePrintDone}
        />
      )}

      {htmlExportTarget && (
        <div
          ref={htmlExportHostRef}
          aria-hidden
          style={{ position: 'fixed', left: -10000, top: 0, width: 820 }}
          className="prose prose-invert max-w-none bg-background text-text-primary"
        >
          <WikiMarkdown
            content={content}
            notes={notes}
            onNavigate={() => {}}
            attachmentsDir={attachmentsDir}
          />
        </div>
      )}

      {editorMenu && (
        <ContextMenu
          x={editorMenu.x}
          y={editorMenu.y}
          onClose={() => setEditorMenu(null)}
          items={editorMenu.table ? tableMenuItems(editorMenu.table) : editorMenuItems(!!editorMenu.hasSelection)}
        />
      )}
    </div>
  );
}
