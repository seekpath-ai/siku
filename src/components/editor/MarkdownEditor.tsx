import { useMemo, useRef } from 'react';
import CodeMirror from '@uiw/react-codemirror';
import { markdown, markdownLanguage } from '@codemirror/lang-markdown';
import { languages } from '@codemirror/language-data';
import { oneDark } from '@codemirror/theme-one-dark';
import { EditorView, Decoration, DecorationSet, WidgetType, ViewPlugin, keymap, rectangularSelection, crosshairCursor, type ViewUpdate } from '@codemirror/view';
import { RangeSetBuilder, StateField, Facet, Prec, Annotation, EditorState, type Extension } from '@codemirror/state';
import { syntaxTree, ensureSyntaxTree } from '@codemirror/language';
import { autocompletion, completionStatus, type CompletionContext } from '@codemirror/autocomplete';
import { open as shellOpen } from '@tauri-apps/plugin-shell';
import { emit } from '@/lib/events';
import { getCurrentWindow } from '@tauri-apps/api/window';
import katex from 'katex';
import { saveAttachmentBytes } from '@/lib/tauri';
import { pwTokenRe, unescapePw } from '@/lib/passwordToken';
import { readClipboardShot, shotStamp, base64ToBytes } from '@/lib/clipboardImage';
import { resolveImageUrl, resolveLocalImageUrl, type ResolveImageOptions } from '@/lib/imageCache';
import { parseReaderUrl, type ReaderLinkTarget } from '@/lib/evidence';
import { useEvidenceStore } from '@/stores/evidenceStore';
import type { Note } from '@/lib/types';

/** Open a siku-reader:// deep link from the editor's live preview. Same
 *  dual-channel as WikiMarkdown: main window navigates straight to the
 *  reader; slim note windows have no router, so they forward the request
 *  to the main window via the pet evidence-highlight event. */
function openReaderLink(target: ReaderLinkTarget) {
  if (getCurrentWindow().label === 'main') {
    useEvidenceStore.getState().requestHighlight(target);
    const router = (window as Window & { __sikuRouter?: { navigate: (o: { to: string; params?: Record<string, unknown> }) => Promise<unknown> } }).__sikuRouter;
    router?.navigate({ to: '/reader/$paperId', params: { paperId: target.paperId } }).catch(() => {});
  } else {
    emit('pet:evidence-highlight', { paperId: target.paperId, page: target.page, exact: target.exact }).catch(() => {});
  }
}

// ── Obsidian-style Live Preview extensions ─────────────────────────────

const mark = (cls: string) => Decoration.mark({ class: cls });

// Syntax markers stay visible (dimmed) so markdown stays editable normally.
// Note: the blockquote `>` marker node is `QuoteMark` in @lezer/markdown
// (there is no `BlockquoteMark` node — that typo used to leave `>` visible).
const markerMarks = new Set(['HeaderMark', 'EmphasisMark', 'StrongEmphasisMark', 'StrikethroughMark', 'CodeMark', 'LinkMark', 'QuoteMark', 'ImageMark']);
const styleMarks: Record<string, string> = {
  ATXHeading1: 'cm-live-h1',
  ATXHeading2: 'cm-live-h2',
  ATXHeading3: 'cm-live-h3',
  ATXHeading4: 'cm-live-h4',
  ATXHeading5: 'cm-live-h5',
  ATXHeading6: 'cm-live-h6',
  StrongEmphasis: 'cm-live-strong',
  Strikethrough: 'cm-live-strike',
  InlineCode: 'cm-live-code',
  Blockquote: 'cm-live-quote',
  Link: 'cm-live-link',
  Emphasis: 'cm-live-em',
};

// ── Rendered widgets: math (KaTeX) and tables (GFM) ──

// KaTeX rendering is the most expensive widget operation; cache the HTML so
// scrolling a formula out of and back into the viewport does not re-render it.
const KATEX_CACHE_LIMIT = 200;
const katexCache = new Map<string, string>();

function renderKatex(latex: string, displayMode: boolean): string {
  const key = (displayMode ? 'D' : 'I') + latex;
  const hit = katexCache.get(key);
  if (hit !== undefined) return hit;
  const html = katex.renderToString(latex, { throwOnError: false, displayMode });
  if (katexCache.size >= KATEX_CACHE_LIMIT) katexCache.clear();
  katexCache.set(key, html);
  return html;
}

/** Renders a LaTeX formula via KaTeX. Clicking the rendered formula places the
 *  caret at its source offset so the raw `$...$` becomes editable again.
 *  The position is resolved from the DOM (posAtDOM) rather than stored, so the
 *  widget instance can be reused across document edits. */
class MathWidget extends WidgetType {
  constructor(
    readonly latex: string,
    readonly displayMode: boolean
  ) {
    super();
  }

  toDOM(view: EditorView) {
    const span = document.createElement('span');
    // The block class kills KaTeX's `.katex-display` vertical margins (see
    // index.css): margins are invisible to CM's block-widget height
    // measurement and desync click coordinates.
    span.className = this.displayMode ? 'cm-live-math cm-live-math-block' : 'cm-live-math';
    span.innerHTML = renderKatex(this.latex, this.displayMode);
    span.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      view.dispatch({ selection: { anchor: view.posAtDOM(span) }, scrollIntoView: true });
    });
    return span;
  }

  // Rough height for not-yet-measured offscreen block widgets.
  get estimatedHeight() {
    return this.displayMode ? 60 : -1;
  }

  // No updateDOM override: eq() equality already reuses the DOM, and the
  // default (false) keeps a changed formula from showing stale output.

  ignoreEvent(event: Event) {
    return event.type === 'mousedown';
  }

  eq(other: MathWidget) {
    return other.latex === this.latex && other.displayMode === this.displayMode;
  }
}

// Lucide "copy" / "check" glyphs, inlined because widget DOM is built outside React.
const COPY_ICON = '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>';
const CHECK_ICON = '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>';
const EYE_ICON = '<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z"/><circle cx="12" cy="12" r="3"/></svg>';
const EYE_OFF_ICON = '<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9.88 9.88a3 3 0 1 0 4.24 4.24"/><path d="M10.73 5.08A10.43 10.43 0 0 1 12 5c7 0 10 7 10 7a13.16 13.16 0 0 1-1.67 2.68"/><path d="M6.61 6.61A13.526 13.526 0 0 0 2 12s3 7 10 7a9.74 9.74 0 0 0 5.39-1.61"/><line x1="2" x2="22" y1="2" y2="22"/></svg>';

/** Copy `text` to the clipboard and flash a check glyph on the button. */
function copyWithFeedback(text: string, btn: HTMLElement) {
  if (!text) return;
  navigator.clipboard.writeText(text).then(() => {
    btn.innerHTML = CHECK_ICON;
    btn.classList.add('copied');
    setTimeout(() => {
      btn.innerHTML = COPY_ICON;
      btn.classList.remove('copied');
    }, 1500);
  }).catch(() => { /* ignore */ });
}

// ── Rendered table cell editing ──

/** Editing state of the single cell being edited inside a TableWidget's DOM.
 *  Kept DOM-side (a toDOM closure), not on the widget: `eq()`-based DOM reuse
 *  is exactly what lets an open editor survive unrelated decoration rebuilds. */
interface CellEditingState {
  row: number;
  col: number;
  /** Source text of the cell when editing began; re-validated before write-back. */
  original: string;
  savedHtml: string;
  input: HTMLInputElement;
  cellEl: HTMLTableCellElement;
}

/** Cell focus to restore after a dispatch rebuilds the table widget. Consumed
 *  by the next TableWidget.toDOM whose table shape matches; expires quickly so
 *  a stale record can never hijack an unrelated widget mounted later (e.g. by
 *  scrolling — offscreen block widgets are created lazily). */
interface PendingTableCellFocus {
  row: number;
  col: number;
  /** Expected table shape after the edit — mismatch drops the restore. */
  rows: number;
  cols: number;
}
let pendingTableCellFocus: PendingTableCellFocus | null = null;

function scheduleTableCellFocus(focus: { row: number; col: number }, rows: number, cols: number) {
  const pf: PendingTableCellFocus = { ...focus, rows, cols };
  pendingTableCellFocus = pf;
  setTimeout(() => {
    if (pendingTableCellFocus === pf) pendingTableCellFocus = null;
  }, 1000);
}

/** Sanitize typed cell text for a GFM source cell: single line (GFM cells
 *  cannot span lines), pipes escaped — existing `\|` escapes left alone. */
function sanitizeCellSource(text: string): string {
  // GFM cells are single-line; collapse pasted newlines to spaces.
  const singleLine = text.replace(/\s*\n\s*/g, ' ');
  // Escape pipes, leaving existing `\|` escapes untouched.
  return singleLine
    .split('\\|')
    .map((part) => part.replace(/\|/g, '\\|'))
    .join('\\|');
}

type TableChange = { from: number; to?: number; insert?: string };
const byChangeFrom = (a: TableChange, b: TableChange) => a.from - b.from;

/** Renders a GFM table block as an HTML <table> with Obsidian-style cell
 *  editing: clicking a cell focuses a single-cell editor (the raw source text
 *  of that cell), committing writes back into the cell's source range.
 *  Structural controls (add/remove row/column) rewrite the source too. Every
 *  mutation goes through view.dispatch (undo history); a pending-focus record
 *  re-opens the right cell editor after the rebuild a dispatch causes.
 *
 *  Editing interactions never move the CodeMirror selection, so the
 *  overlapsSelection guard in buildBlockDecorations does not tear the widget
 *  down mid-edit; moving the caret into the table source with the keyboard
 *  (or clicking the widget padding) still reveals the raw markdown. */
class TableWidget extends WidgetType {
  constructor(readonly html: string, readonly markdown: string, readonly table: TableInfo) {
    super();
  }

  toDOM(view: EditorView) {
    const wrap = document.createElement('div');
    wrap.className = 'cm-live-table';
    wrap.innerHTML = this.html;

    // Corner button: copy the whole table as its original markdown source.
    const tableBtn = document.createElement('button');
    tableBtn.className = 'cm-live-table-copy';
    tableBtn.title = '复制表格 (Markdown)';
    tableBtn.innerHTML = COPY_ICON;
    wrap.appendChild(tableBtn);

    // Structural controls stay usable while a cell editor is open: their
    // dispatch rebuilds the widget and the pending-focus record restores it.
    const addRowBtn = document.createElement('button');
    addRowBtn.className = 'cm-live-table-addrow';
    addRowBtn.title = '添加行';
    addRowBtn.textContent = '+';
    wrap.appendChild(addRowBtn);

    const addColBtn = document.createElement('button');
    addColBtn.className = 'cm-live-table-addcol';
    addColBtn.title = '添加列';
    addColBtn.textContent = '+';
    wrap.appendChild(addColBtn);

    // Floating delete handles, positioned over the hovered row/column.
    const delRowBtn = document.createElement('button');
    delRowBtn.className = 'cm-live-table-delrow';
    delRowBtn.title = '删除行';
    delRowBtn.textContent = '×';
    const delColBtn = document.createElement('button');
    delColBtn.className = 'cm-live-table-delcol';
    delColBtn.title = '删除列';
    delColBtn.textContent = '×';
    wrap.appendChild(delRowBtn);
    wrap.appendChild(delColBtn);

    let editing: CellEditingState | null = null;

    // this.table's offsets were captured when the decorations were built and
    // can go stale when the DOM is reused across an unrelated edit (eq() is
    // content-based). Everything that reads or writes the source therefore
    // re-resolves the table from the widget's live DOM position instead.
    const resolveTable = (): TableInfo | null => {
      if (!wrap.isConnected) return null;
      const pos = view.posAtDOM(wrap);
      return findTables(view.state).find((t) => pos >= t.from && pos <= t.to) ?? null;
    };

    // DOM cell ↔ source coordinates: source rows are header + delimiter +
    // body rows, and the delimiter row is not rendered, so tbody row indices
    // shift by 2.
    const srcRowColOfCell = (cell: HTMLTableCellElement): { row: number; col: number } | null => {
      const tr = cell.parentElement as HTMLTableRowElement | null;
      if (!tr) return null;
      const row = tr.parentElement?.tagName === 'THEAD' ? 0 : tr.sectionRowIndex + 2;
      return { row, col: cell.cellIndex };
    };
    const cellDomAt = (row: number, col: number): HTMLTableCellElement | null => {
      const tr =
        row === 0
          ? wrap.querySelector('thead tr')
          : wrap.querySelectorAll('tbody tr')[row - 2];
      const cell = tr?.children[col];
      return cell instanceof HTMLTableCellElement ? cell : null;
    };

    /** The pending edit as a source change, or null when clean/invalid.
     *  Re-validates the cell's current source against what the editor
     *  started from, so a table that changed externally never gets a write
     *  to the wrong range — the edit is dropped instead. */
    const buildEditChange = (table: TableInfo): TableChange | null => {
      if (!editing) return null;
      const rowInfo = table.rows[editing.row];
      const cell = rowInfo?.cells[editing.col];
      if (!rowInfo || rowInfo.kind === 'delimiter' || !cell) return null;
      if (view.state.doc.sliceString(cell.from, cell.to) !== editing.original) return null;
      const insert = sanitizeCellSource(editing.input.value);
      return insert === editing.original ? null : { from: cell.from, to: cell.to, insert };
    };

    const clearEditing = () => {
      if (!editing) return;
      const { cellEl, savedHtml } = editing;
      editing = null;
      cellEl.classList.remove('cm-live-table-cell-editing');
      cellEl.innerHTML = savedHtml;
    };

    const enterEdit = (row: number, col: number) => {
      if (editing && editing.row === row && editing.col === col) return;
      const table = resolveTable() ?? this.table;
      const rowInfo = table.rows[row];
      const cell = rowInfo?.cells[col];
      const cellEl = cellDomAt(row, col);
      if (!rowInfo || rowInfo.kind === 'delimiter' || !cell || !cellEl) return;
      const input = document.createElement('input');
      input.className = 'cm-live-table-input';
      const original = view.state.doc.sliceString(cell.from, cell.to);
      input.value = original;
      input.addEventListener('keydown', (e) => {
        e.stopPropagation(); // belt-and-braces: ignoreEvent already shields CM
        if (e.isComposing) return; // IME candidate keys must not commit/navigate
        if (e.key === 'Tab') {
          e.preventDefault();
          moveCellFocus(e.shiftKey ? -1 : 1);
        } else if (e.key === 'Enter' || e.key === 'Escape') {
          e.preventDefault();
          commitAndExit(true);
        }
      });
      input.addEventListener('blur', () => {
        // Defer: a blur caused by our own dispatch rebuilding the widget must
        // not dispatch again inside CodeMirror's update cycle.
        setTimeout(() => {
          if (editing && editing.input === input) commitAndExit();
        }, 0);
      });
      editing = { row, col, original, savedHtml: cellEl.innerHTML, input, cellEl };
      cellEl.classList.add('cm-live-table-cell-editing');
      cellEl.textContent = '';
      cellEl.appendChild(input);
      input.focus({ preventScroll: true });
      input.setSelectionRange(original.length, original.length);
    };

    const commitAndExit = (focusEditor = false) => {
      const table = resolveTable();
      const change = table ? buildEditChange(table) : null;
      clearEditing();
      if (change) view.dispatch({ changes: change });
      if (focusEditor) view.focus();
    };

    /** Commit the open editor (if dirty) and move the cell editor to
     *  (row, col) — either in place, or through a rebuild + pending focus. */
    const commitAndSwitch = (row: number, col: number) => {
      const table = resolveTable() ?? this.table;
      const change = buildEditChange(table);
      clearEditing();
      if (change) {
        scheduleTableCellFocus({ row, col }, table.rows.length, table.rows[0]?.cells.length ?? 0);
        view.dispatch({ changes: change });
      } else {
        enterEdit(row, col);
      }
    };

    const moveCellFocus = (dir: 1 | -1) => {
      if (!editing) return;
      const table = resolveTable() ?? this.table;
      const rowInfo = table.rows[editing.row];
      if (!rowInfo) return;
      const stepRow = (ri: number) => {
        let n = ri + dir;
        while (n >= 0 && n < table.rows.length && table.rows[n].kind === 'delimiter') n += dir;
        return n;
      };
      let nr = editing.row;
      let nc = editing.col + dir;
      if (nc >= rowInfo.cells.length) {
        nr = stepRow(editing.row);
        nc = 0;
      } else if (nc < 0) {
        nr = stepRow(editing.row);
        nc = nr >= 0 ? table.rows[nr].cells.length - 1 : 0;
      }
      if (nr >= table.rows.length) {
        // Tab past the last cell: append an empty row and land in its first
        // cell — same shape as the source-mode tableKeymap behaviour.
        const cols = table.rows[0]?.cells.length ?? 1;
        const changes = addTableRowChanges(table);
        const change = buildEditChange(table);
        if (change) changes.push(change);
        clearEditing();
        scheduleTableCellFocus({ row: table.rows.length, col: 0 }, table.rows.length + 1, cols);
        view.dispatch({ changes: changes.sort(byChangeFrom) });
        return;
      }
      if (nr < 0 || !table.rows[nr].cells[nc]) return; // first cell / ragged row: stay
      commitAndSwitch(nr, nc);
    };

    /** Structural control handler: combine the pending cell edit and the
     *  structural change into ONE dispatch (single undo step), then restore
     *  the cell editor at `focus` after the rebuild. */
    const runStructural = (
      changes: TableChange[],
      focus: { row: number; col: number } | null,
      rowsAfter: number,
      colsAfter: number,
      dropEdit: boolean
    ) => {
      if (changes.length === 0) return;
      if (!dropEdit) {
        const table = resolveTable();
        const change = table ? buildEditChange(table) : null;
        if (change) changes.push(change);
      }
      clearEditing();
      if (focus) scheduleTableCellFocus(focus, rowsAfter, colsAfter);
      view.dispatch({ changes: changes.sort(byChangeFrom) });
    };

    // Hovered cell translated back to source coordinates.
    let hoverSrcRow = -1;
    let hoverCol = -1;
    wrap.addEventListener('mouseover', (e) => {
      const target = e.target as HTMLElement;
      const cell = target.closest('td, th') as HTMLTableCellElement | null;
      if (!cell || !wrap.contains(cell)) return; // over a control: keep as-is
      const rc = srcRowColOfCell(cell);
      if (!rc) return;
      hoverSrcRow = rc.row;
      hoverCol = rc.col;
      const wrapRect = wrap.getBoundingClientRect();
      const rowInfo = this.table.rows[hoverSrcRow];
      const tr = cell.parentElement as HTMLTableRowElement;
      if (rowInfo && rowInfo.kind === 'body') {
        const r = tr.getBoundingClientRect();
        delRowBtn.style.top = `${r.top - wrapRect.top + r.height / 2}px`;
        delRowBtn.classList.add('visible');
      } else {
        delRowBtn.classList.remove('visible');
      }
      const colCount = this.table.rows[0]?.cells.length ?? 0;
      const tableEl = wrap.querySelector('table');
      if (tableEl && hoverCol >= 0 && hoverCol < colCount && colCount > 1) {
        const c = cell.getBoundingClientRect();
        const t = tableEl.getBoundingClientRect();
        delColBtn.style.left = `${c.left - wrapRect.left + c.width / 2}px`;
        delColBtn.style.top = `${t.top - wrapRect.top}px`;
        delColBtn.classList.add('visible');
      } else {
        delColBtn.classList.remove('visible');
      }
    });
    wrap.addEventListener('mouseleave', () => {
      delRowBtn.classList.remove('visible');
      delColBtn.classList.remove('visible');
    });

    wrap.addEventListener('mousedown', (e) => {
      const target = e.target as HTMLElement;
      // Clicks inside the active cell editor keep native behaviour (caret
      // placement, drag-selecting the text).
      if (target.closest('.cm-live-table-input')) return;
      e.preventDefault();
      e.stopPropagation();
      // Buttons must be handled HERE, on mousedown: preventDefault keeps the
      // focus where it is, so no blur races the handlers below.
      if (target.closest('.cm-live-table-copy')) {
        copyWithFeedback(this.markdown, tableBtn);
        return;
      }
      // Masked password token in a cell: click toggles the reveal in place.
      const pwEl = target.closest('.cm-live-pw') as HTMLElement | null;
      if (pwEl && wrap.contains(pwEl)) {
        const revealed = pwEl.classList.toggle('revealed');
        pwEl.textContent = revealed ? (pwEl.dataset.secret ?? '') : '••••••••';
        return;
      }
      const cellBtn = target.closest('.cm-live-table-cellcopy');
      if (cellBtn) {
        // cellCopyText (not innerText): masked password tokens contribute
        // their real secret, the button itself contributes nothing.
        const cell = cellBtn.closest('td, th') as HTMLElement | null;
        copyWithFeedback(cell ? cellCopyText(cell).trim() : '', cellBtn as HTMLElement);
        return;
      }
      if (target.closest('.cm-live-table-addrow')) {
        const table = resolveTable();
        if (table) {
          const cols = table.rows[0]?.cells.length ?? 1;
          // Land in the new row's first cell, ready to type.
          runStructural(addTableRowChanges(table), { row: table.rows.length, col: 0 }, table.rows.length + 1, cols, false);
        }
        return;
      }
      if (target.closest('.cm-live-table-addcol')) {
        const table = resolveTable();
        if (table) {
          const cols = table.rows[0]?.cells.length ?? 1;
          runStructural(
            addTableColumnChanges(view.state, table),
            editing ? { row: editing.row, col: editing.col } : null,
            table.rows.length,
            cols + 1,
            false
          );
        }
        return;
      }
      if (target.closest('.cm-live-table-delrow')) {
        const table = resolveTable();
        if (table && hoverSrcRow >= 0) {
          const dropEdit = editing?.row === hoverSrcRow;
          runStructural(
            deleteTableRowChanges(view.state, table, hoverSrcRow),
            editing && !dropEdit
              ? { row: editing.row > hoverSrcRow ? editing.row - 1 : editing.row, col: editing.col }
              : null,
            table.rows.length - 1,
            table.rows[0]?.cells.length ?? 0,
            dropEdit
          );
        }
        return;
      }
      if (target.closest('.cm-live-table-delcol')) {
        const table = resolveTable();
        if (table && hoverCol >= 0) {
          const dropEdit = editing?.col === hoverCol;
          runStructural(
            deleteTableColumnChanges(view.state, table, hoverCol),
            editing && !dropEdit
              ? { row: editing.row, col: editing.col > hoverCol ? editing.col - 1 : editing.col }
              : null,
            table.rows.length,
            (table.rows[0]?.cells.length ?? 1) - 1,
            dropEdit
          );
        }
        return;
      }
      const cellEl = target.closest('td, th') as HTMLTableCellElement | null;
      if (cellEl && wrap.contains(cellEl)) {
        const rc = srcRowColOfCell(cellEl);
        if (rc && !(editing && editing.row === rc.row && editing.col === rc.col)) {
          commitAndSwitch(rc.row, rc.col);
        }
        return;
      }
      // Escape hatch kept from the source-click behaviour: clicking the
      // widget's padding moves the caret to the table source, which tears the
      // widget down into raw markdown. Commit the open editor first so the
      // rebuild triggered here cannot swallow it.
      const table = resolveTable();
      const change = table ? buildEditChange(table) : null;
      clearEditing();
      view.dispatch({
        changes: change ?? [],
        selection: { anchor: view.posAtDOM(wrap) },
        scrollIntoView: true,
      });
    });

    // A dispatch we issued rebuilt this widget: re-open the cell editor that
    // was targeted, when the rebuilt table still has the expected shape.
    if (pendingTableCellFocus) {
      const pf = pendingTableCellFocus;
      pendingTableCellFocus = null;
      const rows = this.table.rows;
      const ok =
        rows.length === pf.rows &&
        (rows[0]?.cells.length ?? 0) === pf.cols &&
        pf.row >= 0 &&
        pf.row < rows.length &&
        rows[pf.row].kind !== 'delimiter' &&
        pf.col >= 0 &&
        pf.col < rows[pf.row].cells.length;
      if (ok) {
        // toDOM runs before the widget is attached; focus needs it mounted.
        requestAnimationFrame(() => {
          if (wrap.isConnected) enterEdit(pf.row, pf.col);
        });
      }
    }
    return wrap;
  }

  // Rough height for not-yet-measured offscreen tables: rows + padding.
  get estimatedHeight() {
    return (this.html.split('<tr').length - 1) * 34 + 12;
  }

  // NOTE: no updateDOM override. CM calls it as a LAST-RESORT DOM reuse check
  // when eq() was false (WidgetBuffer.findWidget pass 1) — returning true
  // there would keep the old table's DOM showing stale content after edits.

  ignoreEvent(event: Event) {
    if (event.type === 'mousedown') return true;
    // Everything targeted at the open cell editor (keys, paste, selection)
    // belongs to the input — CodeMirror must not run its keymaps on it.
    const target = event.target;
    return target instanceof HTMLElement && !!target.closest('.cm-live-table-cell-editing');
  }

  // Edit state deliberately NOT compared here: it lives in the DOM, and
  // content-equal rebuilds reusing the DOM (eq true) are exactly what keeps
  // an open cell editor alive across unrelated decoration rebuilds.
  eq(other: TableWidget) {
    return other.html === this.html && other.markdown === this.markdown;
  }
}

/** Bullet glyph replacing the raw `-`/`*`/`+` list marker when the caret is
 *  away from the list item (Obsidian renders a dot instead of the marker). */
class ListBulletWidget extends WidgetType {
  constructor(readonly bullet: string) {
    super();
  }
  toDOM() {
    const span = document.createElement('span');
    span.className = 'cm-live-bullet';
    span.textContent = this.bullet;
    return span;
  }
  eq(other: ListBulletWidget) {
    return other.bullet === this.bullet;
  }
}

/** Checkbox glyph for task list markers (`[ ]` / `[x]`). Clicking toggles the
 *  source marker, like Obsidian. */
class TaskCheckWidget extends WidgetType {
  constructor(readonly checked: boolean) {
    super();
  }
  toDOM(view: EditorView) {
    const span = document.createElement('span');
    span.className = 'cm-live-task';
    span.textContent = this.checked ? '☑' : '☐';
    span.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      // The widget replaces the 3-char TaskMarker ([ ]/[x]); posAtDOM gives
      // its current position even after earlier edits shifted it.
      const pos = view.posAtDOM(span);
      view.dispatch({
        changes: { from: pos, to: pos + 3, insert: this.checked ? '[ ]' : '[x]' },
      });
    });
    return span;
  }
  ignoreEvent(event: Event) {
    return event.type === 'mousedown';
  }
  eq(other: TaskCheckWidget) {
    return other.checked === this.checked;
  }
}

/** Rendered `!pw[secret]` password token: masked dots + eye toggle + copy.
 *  The reveal state lives in the toDOM closure; eq() is secret-based, so a
 *  decoration rebuild that reuses the DOM keeps the toggle. Clicking the dots
 *  drops the caret at the token source, which tears the widget back down into
 *  editable raw text (same contract as MathWidget). */
class PasswordWidget extends WidgetType {
  constructor(readonly secret: string) {
    super();
  }

  toDOM(view: EditorView) {
    const wrap = document.createElement('span');
    wrap.className = 'cm-live-pw';
    const text = document.createElement('span');
    text.className = 'cm-live-pw-text';
    text.textContent = '••••••••';
    const eye = document.createElement('button');
    eye.className = 'cm-live-pw-btn';
    eye.title = '显示/隐藏';
    eye.innerHTML = EYE_ICON;
    const copy = document.createElement('button');
    copy.className = 'cm-live-pw-btn';
    copy.title = '复制密码';
    copy.innerHTML = COPY_ICON;
    let revealed = false;
    eye.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      revealed = !revealed;
      text.textContent = revealed ? this.secret : '••••••••';
      eye.innerHTML = revealed ? EYE_OFF_ICON : EYE_ICON;
    });
    copy.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      copyWithFeedback(this.secret, copy);
    });
    wrap.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      view.dispatch({ selection: { anchor: view.posAtDOM(wrap) }, scrollIntoView: true });
    });
    wrap.append(text, eye, copy);
    return wrap;
  }

  ignoreEvent(event: Event) {
    return event.type === 'mousedown';
  }

  eq(other: PasswordWidget) {
    return other.secret === this.secret;
  }
}

function isRemoteImageSrc(src: string): boolean {
  return /^https?:\/\//.test(src);
}

/** Facet that carries image-resolution context (attachments base directory). */
const imageOptionsFacet = Facet.define<ResolveImageOptions, ResolveImageOptions>({
  combine: (values) => values[0] ?? {},
});

/** Rendered image (`![alt](src)`), shown while the caret is elsewhere. */
class ImageWidget extends WidgetType {
  constructor(
    readonly src: string,
    readonly alt: string,
    readonly title?: string,
    readonly isRemote = false
  ) {
    super();
  }
  toDOM(view: EditorView) {
    // Wrapper stays the widget root; on load failure the img is swapped for a
    // visible chip — hiding it (old behaviour) left a blank line indistinguishable
    // from the background, while the reading view shows [图片加载失败].
    const wrap = document.createElement('span');
    wrap.className = 'cm-live-image-wrap';
    const img = document.createElement('img');
    img.className = 'cm-live-image';
    img.alt = this.alt;
    if (this.title) img.title = this.title;
    const showFailed = () => {
      const chip = document.createElement('span');
      chip.className = 'cm-live-image-failed';
      chip.textContent = `[图片加载失败] ${this.alt || this.src}`;
      chip.title = this.src;
      img.remove();
      wrap.appendChild(chip);
    };
    if (this.isRemote) {
      // Remote images must be cached by the Rust backend and loaded through
      // the asset protocol to comply with the CSP.
      resolveImageUrl(this.src)
        .then((url) => {
          img.src = url;
        })
        .catch(showFailed);
    } else {
      img.src = this.src;
    }
    img.onerror = showFailed;
    wrap.appendChild(img);
    // Clicking the widget places the caret on the image's line: the live
    // preview then expands the markdown source so the link can be edited.
    // (WidgetType has no eventHandlers support; a broken image line was only
    // editable from the very start/end of the link.)
    wrap.addEventListener('mousedown', (event) => {
      event.preventDefault();
      const pos = view.posAtDOM(wrap);
      view.dispatch({ selection: { anchor: pos } });
      view.focus();
    });
    return wrap;
  }
  // No updateDOM override: eq() equality already reuses the DOM (so a stable
  // image is not re-fetched); the default (false) redraws a changed one.
  eq(other: ImageWidget) {
    return other.src === this.src && other.alt === this.alt && other.title === this.title;
  }
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

/**
 * Inline markdown inside a rendered table cell.
 *
 * The live preview styles inline constructs through CodeMirror decorations,
 * which cannot reach widget DOM — so cells were plain `escapeHtml` and a cell
 * like `` `previous_response_id` `` kept its backticks, while the reading view
 * (react-markdown) rendered it as code. HTML is escaped first, then the few
 * inline forms that actually show up in table cells are turned into elements.
 * Italic is deliberately not handled: `_` appears inside identifiers
 * (`previous_response_id`), where a naive `_x_` rule would italicise the middle
 * of a word.
 */
function inlineCellHtml(text: string): string {
  // The classes are the live preview's own (see index.css): widget DOM sits
  // outside CodeMirror's decorations, so reusing them is what keeps a cell's
  // inline code looking like inline code elsewhere in the editor.
  let html = escapeHtml(text);
  html = html.replace(/`([^`]+)`/g, '<code class="cm-live-code">$1</code>');
  html = html.replace(/\*\*([^*]+)\*\*/g, '<strong class="cm-live-strong">$1</strong>');
  html = html.replace(
    /\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g,
    '<a class="cm-live-link" href="$2" target="_blank" rel="noreferrer">$1</a>'
  );
  // Password tokens render as masked dots. The secret rides along in
  // data-secret so clicking toggles the reveal and the cell copy button can
  // substitute the real value (copying a password field must copy the
  // password, not the dots). Escape contract (`\\` `\]`; `\|` was already
  // resolved by splitTableRowSpans) lives in @/lib/passwordToken. `"` is not
  // covered by escapeHtml — escape it for the attribute.
  html = html.replace(pwTokenRe(), (_m, s: string) => {
    const secret = unescapePw(s).replace(/"/g, '&quot;');
    return `<span class="cm-live-pw cm-live-pw-cell" data-secret="${secret}">••••••••</span>`;
  });
  return html;
}

/** Text of a rendered table cell for copying: `.cm-live-pw` masks contribute
 *  their real secret (from data-secret — the DOM may be showing dots), the
 *  per-cell copy button contributes nothing. Recursive because a mask may sit
 *  inside <code>/<strong>/<a> wrappers produced by inlineCellHtml. */
function cellCopyText(el: Node): string {
  let out = '';
  el.childNodes.forEach((n) => {
    if (n instanceof HTMLElement) {
      if (n.classList.contains('cm-live-table-cellcopy')) return;
      if (n.classList.contains('cm-live-pw')) {
        out += n.dataset.secret ?? '';
        return;
      }
      out += cellCopyText(n);
      return;
    }
    out += n.textContent ?? '';
  });
  return out;
}

/**
 * Split one table row into cells, keeping source offsets.
 *
 * A naive `split('|')` cuts a cell like `` `a|b` `` in half, and pipes inside
 * inline code are common (shell pipelines, `a || b`, type unions). The reading
 * view (remark-gfm) keeps them, so the live preview has to as well: pipes
 * inside a backtick span are ignored, and GFM's `\|` escape yields a literal
 * `|`. Backtick runs are matched by length, so `` ``a|b`` `` works too.
 *
 * The returned spans carry document offsets (when `lineFrom` is given) so the
 * structural table commands (add/remove row/column, Tab navigation) can target
 * cells precisely; `rawFrom`/`rawTo` cover the untrimmed text between the
 * surrounding delimiter pipes.
 */
interface TableCellSpan {
  /** Cell text with `\|` unescaped and surrounding whitespace trimmed. */
  text: string;
  /** Trimmed content range; collapsed to a point for empty cells. */
  from: number;
  to: number;
  /** Untrimmed range between the surrounding delimiter pipes. */
  rawFrom: number;
  rawTo: number;
}

function splitTableRowSpans(line: string, lineFrom = 0): TableCellSpan[] {
  let start = 0;
  while (start < line.length && (line[start] === ' ' || line[start] === '\t')) start++;
  if (line[start] === '|') start++;
  let end = line.length;
  while (end > start && (line[end - 1] === ' ' || line[end - 1] === '\t')) end--;
  if (end > start && line[end - 1] === '|' && line[end - 2] !== '\\') end--;

  const out: TableCellSpan[] = [];
  let rawFrom = start;
  let cur = '';
  let contentFrom = -1;
  let contentTo = -1;
  let fence: string | null = null;

  const flush = (rawTo: number) => {
    let from: number;
    let to: number;
    if (contentFrom === -1) {
      // Empty cell: collapse to just after the opening pipe's space, so Tab
      // lands at a natural typing position.
      const p = rawFrom < rawTo && line[rawFrom] === ' ' ? rawFrom + 1 : rawFrom;
      from = to = lineFrom + p;
    } else {
      from = lineFrom + contentFrom;
      to = lineFrom + contentTo;
    }
    out.push({ text: cur.trim(), from, to, rawFrom: lineFrom + rawFrom, rawTo: lineFrom + rawTo });
    cur = '';
    contentFrom = -1;
    contentTo = -1;
  };

  for (let i = start; i < end; i++) {
    const ch = line[i];
    if (ch === '\\' && line[i + 1] === '|') {
      if (contentFrom === -1) contentFrom = i;
      contentTo = i + 2;
      cur += '|';
      i += 1;
      continue;
    }
    if (ch === '`') {
      let n = 1;
      while (line[i + n] === '`') n += 1;
      const run = '`'.repeat(n);
      if (fence === null) fence = run;
      else if (run === fence) fence = null;
      if (contentFrom === -1) contentFrom = i;
      contentTo = i + n;
      cur += run;
      i += n - 1;
      continue;
    }
    if (ch === '|' && fence === null) {
      flush(i);
      rawFrom = i + 1;
      continue;
    }
    cur += ch;
    if (ch !== ' ' && ch !== '\t') {
      if (contentFrom === -1) contentFrom = i;
      contentTo = i + 1;
    }
  }
  flush(end);
  return out;
}

function splitTableRow(line: string): string[] {
  return splitTableRowSpans(line).map((c) => c.text);
}

/** Render a GFM table block (lines of `|`-separated cells) as HTML.
 *  Each cell gets a hover-only copy button (rendered tables swallow
 *  mousedown for click-to-edit, so without it cell text cannot be copied
 *  at all). */
function parseMarkdownTable(text: string): string {
  const lines = text.split('\n').map((l) => l.trim());
  const cells = (line: string) => splitTableRow(line);
  const header = cells(lines[0]);
  const isAlignRow = lines.length > 1 && /^[\s:|-]+$/.test(lines[1]) && lines[1].includes('-');
  const body = lines.slice(isAlignRow ? 2 : 1);
  const cellBtn = `<button class="cm-live-table-cellcopy" title="复制单元格">${COPY_ICON}</button>`;

  let html = '<table><thead><tr>';
  html += header.map((c) => `<th>${inlineCellHtml(c)}${cellBtn}</th>`).join('');
  html += '</tr></thead>';
  if (body.length > 0) {
    html += '<tbody>';
    for (const row of body) {
      html += '<tr>' + cells(row).map((c) => `<td>${inlineCellHtml(c)}${cellBtn}</td>`).join('') + '</tr>';
    }
    html += '</tbody>';
  }
  html += '</table>';
  return html;
}

// ── Structured table model (shared by rendering, controls and keymap) ──

interface TableRowInfo {
  kind: 'header' | 'delimiter' | 'body';
  /** Document range of the whole source line. */
  from: number;
  to: number;
  cells: TableCellSpan[];
}

interface TableInfo {
  /** Document range covering every source line of the table. */
  from: number;
  to: number;
  /** Header row, delimiter row, then body rows — in source order. */
  rows: TableRowInfo[];
}

function tableRowInfo(state: EditorState, kind: TableRowInfo['kind'], from: number): TableRowInfo {
  const line = state.doc.lineAt(from);
  return { kind, from: line.from, to: line.to, cells: splitTableRowSpans(line.text, line.from) };
}

/** Regex fallback for findTables when the syntax tree cannot be produced in
 *  time (huge document on a slow tick). Mirrors the pre-tree detection: runs
 *  of `|`-led lines, fenced code still excluded via the partial tree. */
function findTablesFallback(state: EditorState): TableInfo[] {
  const codeRanges: { from: number; to: number }[] = [];
  syntaxTree(state).iterate({
    enter(node) {
      if (node.name === 'FencedCode') codeRanges.push({ from: node.from, to: node.to });
    },
  });
  const inCode = (from: number, to: number) =>
    codeRanges.some((r) => from < r.to && to > r.from);

  const tableLineRe = /^\s*\|/;
  const out: TableInfo[] = [];
  let row = 1;
  while (row <= state.doc.lines) {
    if (!tableLineRe.test(state.doc.line(row).text)) {
      row += 1;
      continue;
    }
    let end = row;
    while (end < state.doc.lines && tableLineRe.test(state.doc.line(end + 1).text)) end += 1;
    const from = state.doc.line(row).from;
    const to = state.doc.line(end).to;
    if (end > row && !inCode(from, to)) {
      const rows: TableRowInfo[] = [];
      for (let ln = row; ln <= end; ln++) {
        const line = state.doc.line(ln);
        let kind: TableRowInfo['kind'] = ln === row ? 'header' : 'body';
        if (ln === row + 1 && /^[\s:|-]+$/.test(line.text.trim()) && line.text.includes('-')) {
          kind = 'delimiter';
        }
        rows.push(tableRowInfo(state, kind, line.from));
      }
      out.push({ from, to, rows });
    }
    row = end + 1;
  }
  return out;
}

/** Find every GFM table in the document with per-row, per-cell source ranges.
 *
 *  Detection walks the lezer syntax tree (`Table` → `TableHeader` /
 *  `TableDelimiter` / `TableRow` nodes; GFM is enabled in markdownLanguage),
 *  so pipe-looking lines inside fenced code blocks are excluded for free and
 *  detection matches what the reading view (remark-gfm) renders — a run of
 *  `|` lines without a `---` delimiter row is plain text, not a table. Cell
 *  spans come from splitTableRowSpans (not the tree's TableCell nodes), so
 *  empty cells get ranges too and `\|`/backtick pipes never split a cell.
 *
 *  Tables nested in a blockquote/list carry `> ` etc. before the row content;
 *  the renderer and the edit commands assume plain pipe lines, so those are
 *  skipped (same as the old `^\s*\|` detection).
 */
function findTables(state: EditorState): TableInfo[] {
  const tree = ensureSyntaxTree(state, state.doc.length, 100);
  if (!tree) return findTablesFallback(state);
  const tables: TableInfo[] = [];
  tree.iterate({
    enter(node) {
      if (node.name !== 'Table') return;
      const rows: TableRowInfo[] = [];
      let plain = true;
      for (let ch = node.node.firstChild; ch; ch = ch.nextSibling) {
        const kind =
          ch.name === 'TableHeader' ? 'header'
          : ch.name === 'TableDelimiter' ? 'delimiter'
          : ch.name === 'TableRow' ? 'body'
          : null;
        if (!kind) continue;
        const line = state.doc.lineAt(ch.from);
        if (state.doc.sliceString(line.from, ch.from).trim() !== '') {
          plain = false;
          break;
        }
        rows.push(tableRowInfo(state, kind, ch.from));
      }
      if (plain && rows.length > 0) {
        tables.push({ from: rows[0].from, to: rows[rows.length - 1].to, rows });
      }
      return false; // table cells don't nest tables
    },
  });
  return tables;
}

/** Locate the table row containing `pos`, if any. */
function tableAtPos(
  state: EditorState,
  pos: number
): { table: TableInfo; rowIndex: number; row: TableRowInfo } | null {
  for (const table of findTables(state)) {
    if (pos < table.from || pos > table.to) continue;
    for (let i = 0; i < table.rows.length; i++) {
      const row = table.rows[i];
      if (pos >= row.from && pos <= row.to) return { table, rowIndex: i, row };
    }
  }
  return null;
}

// ── Structural table edits (all dispatched as source rewrites → undo history).
// These return change lists instead of dispatching, so the table widget can
// merge a pending cell edit and a structural change into one transaction. ──

function emptyTableRowSource(cols: number): string {
  return '|' + '  |'.repeat(Math.max(1, cols));
}

/** Append an empty row at the end of the table. */
function addTableRowChanges(table: TableInfo): TableChange[] {
  const cols = table.rows[0]?.cells.length ?? 1;
  return [{ from: table.to, insert: '\n' + emptyTableRowSource(cols) }];
}

/** Append an empty column at the right edge of every row (the delimiter row
 *  gets a `---` cell). */
function addTableColumnChanges(state: EditorState, table: TableInfo): TableChange[] {
  return table.rows.map((row) => {
    const text = state.doc.sliceString(row.from, row.to);
    const trimmedEnd = row.from + text.replace(/\s+$/, '').length;
    const cell = row.kind === 'delimiter' ? ' --- ' : '  ';
    return { from: trimmedEnd, insert: text.trimEnd().endsWith('|') ? `${cell}|` : ` |${cell}|` };
  });
}

/** Delete a body row (header/delimiter rows are refused: removing either
 *  would break the GFM table). */
function deleteTableRowChanges(state: EditorState, table: TableInfo, rowIndex: number): TableChange[] {
  const row = table.rows[rowIndex];
  if (!row || row.kind !== 'body') return [];
  let { from, to } = row;
  if (to < state.doc.length) to += 1; // swallow the trailing newline
  else if (from > table.from) from -= 1; // last line of the doc: swallow the preceding one
  return [{ from, to }];
}

/** Delete the column at `colIndex` from every row. Data rows lose the cell
 *  plus one adjacent pipe (keeping at least one pipe so the line stays a
 *  table row); the delimiter row is rebuilt from its remaining cells so it
 *  stays a valid GFM delimiter line. Ragged rows missing that cell are left
 *  untouched. */
function deleteTableColumnChanges(state: EditorState, table: TableInfo, colIndex: number): TableChange[] {
  const colCount = table.rows[0]?.cells.length ?? 0;
  if (colCount <= 1 || colIndex < 0 || colIndex >= colCount) return [];
  const doc = state.doc;
  const changes: TableChange[] = [];
  for (const row of table.rows) {
    const cell = row.cells[colIndex];
    if (!cell) continue;
    if (row.kind === 'delimiter') {
      const cells = row.cells.filter((_, j) => j !== colIndex).map((c) => c.text || '---');
      let insert: string;
      if (cells.length <= 1) {
        insert = `| ${cells[0] ?? '---'} |`;
      } else {
        const line = doc.sliceString(row.from, row.to);
        insert = `${/^\s*\|/.test(line) ? '| ' : ''}${cells.join(' | ')}${/\|\s*$/.test(line) ? ' |' : ''}`;
      }
      changes.push({ from: row.from, to: row.to, insert });
      continue;
    }
    let { rawFrom: from, rawTo: to } = cell;
    if (doc.sliceString(to, to + 1) === '|') {
      to += 1; // cell + the pipe after it
    } else if (
      from > row.from &&
      doc.sliceString(from - 1, from) === '|' &&
      doc.sliceString(row.from, from - 1).includes('|')
    ) {
      from -= 1; // cell + the pipe before it, but never the row's last pipe
    }
    changes.push({ from, to });
  }
  return changes;
}

// ── Extended structural edits for the table right-click menu ──

/** Insert an empty body row above/below the given source row. */
function insertTableRowAt(table: TableInfo, srcRow: number, below: boolean): TableChange[] {
  const cols = table.rows[0]?.cells.length ?? 1;
  const empty = emptyTableRowSource(cols);
  const row = table.rows[srcRow];
  if (!row) return [];
  return below ? [{ from: row.to, insert: '\n' + empty }] : [{ from: row.from, insert: empty + '\n' }];
}

/** Swap a body row with its neighbor (dir=-1 up / 1 down). */
function moveTableRowChanges(state: EditorState, table: TableInfo, srcRow: number, dir: -1 | 1): TableChange[] {
  const row = table.rows[srcRow];
  const other = table.rows[srcRow + dir];
  if (!row || !other || row.kind !== 'body' || other.kind !== 'body') return [];
  const a = dir === -1 ? other : row;
  const b = dir === -1 ? row : other;
  const aText = state.doc.sliceString(a.from, a.to);
  const bText = state.doc.sliceString(b.from, b.to);
  return [{ from: a.from, to: b.to, insert: bText + '\n' + aText }];
}

/** Duplicate a body row right below itself. */
function duplicateTableRowChanges(state: EditorState, table: TableInfo, srcRow: number): TableChange[] {
  const row = table.rows[srcRow];
  if (!row || row.kind !== 'body') return [];
  return [{ from: row.to, insert: '\n' + state.doc.sliceString(row.from, row.to) }];
}

/** Insert an empty column to the left (dir=-1) or right (dir=1) of colIndex. */
function insertTableColumnAt(state: EditorState, table: TableInfo, colIndex: number, dir: -1 | 1): TableChange[] {
  if (dir === 1 && colIndex >= (table.rows[0]?.cells.length ?? 0) - 1) {
    return addTableColumnChanges(state, table);
  }
  const target = dir === -1 ? colIndex : colIndex + 1;
  const changes: TableChange[] = [];
  for (const row of table.rows) {
    const cell = row.cells[target];
    if (!cell) continue; // ragged row: leave it short rather than misplacing the pipe
    const fill = row.kind === 'delimiter' ? ' --- |' : '  |';
    changes.push({ from: cell.rawFrom, insert: fill });
  }
  return changes;
}

/** Swap a column with its neighbor (dir=-1 left / 1 right). Raw spans keep
 *  each cell's padding; the delimiter row swaps too so alignment follows. */
function moveTableColumnChanges(state: EditorState, table: TableInfo, colIndex: number, dir: -1 | 1): TableChange[] {
  const other = colIndex + dir;
  if (other < 0 || other >= (table.rows[0]?.cells.length ?? 0)) return [];
  const changes: TableChange[] = [];
  for (const row of table.rows) {
    const a = row.cells[colIndex];
    const b = row.cells[other];
    if (!a || !b) continue;
    const aText = state.doc.sliceString(a.rawFrom, a.rawTo);
    const bText = state.doc.sliceString(b.rawFrom, b.rawTo);
    changes.push({ from: a.rawFrom, to: a.rawTo, insert: bText });
    changes.push({ from: b.rawFrom, to: b.rawTo, insert: aText });
  }
  return changes;
}

/** Duplicate a column right after itself. */
function duplicateTableColumnChanges(state: EditorState, table: TableInfo, colIndex: number): TableChange[] {
  const changes: TableChange[] = [];
  for (const row of table.rows) {
    const cell = row.cells[colIndex];
    if (!cell) continue;
    const raw = state.doc.sliceString(cell.rawFrom, cell.rawTo);
    // rawTo is the pipe position following the cell: insert "| raw" before it.
    changes.push({ from: cell.rawTo, insert: `|${raw}` });
  }
  return changes;
}

/** Sort body rows by a column's cell text (numeric-aware, stable-ish). */
function sortTableByColumnChanges(state: EditorState, table: TableInfo, colIndex: number, dir: -1 | 1): TableChange[] {
  const bodyRows = table.rows.filter((r) => r.kind === 'body');
  if (bodyRows.length < 2) return [];
  const key = (r: TableRowInfo) => r.cells[colIndex]?.text ?? '';
  const sorted = [...bodyRows].sort(
    (a, b) => dir * key(a).localeCompare(key(b), undefined, { numeric: true, sensitivity: 'base' })
  );
  if (sorted.every((r, i) => r === bodyRows[i])) return [];
  const from = bodyRows[0].from;
  const to = bodyRows[bodyRows.length - 1].to;
  const insert = sorted.map((r) => state.doc.sliceString(r.from, r.to)).join('\n');
  return [{ from, to, insert }];
}

export type TableMenuActionId =
  | 'insert-row-above' | 'insert-row-below' | 'move-row-up' | 'move-row-down' | 'duplicate-row' | 'delete-row'
  | 'insert-col-left' | 'insert-col-right' | 'move-col-left' | 'move-col-right' | 'duplicate-col' | 'delete-col'
  | 'sort-asc' | 'sort-desc';

export interface TableMenuContext {
  /** Source row: 0 = header, 1 = delimiter (never rendered), 2+ = body. */
  row: number;
  col: number;
  kind: 'header' | 'delimiter' | 'body';
  rows: number;
  cols: number;
}

/** Map a rendered table cell element back to its source coordinates. The
 *  delimiter row is not rendered, so tbody indices shift by 2. */
export function getTableMenuContext(
  view: EditorView,
  wrapEl: HTMLElement,
  cellEl: HTMLTableCellElement
): TableMenuContext | null {
  const tr = cellEl.parentElement as HTMLTableRowElement | null;
  if (!tr) return null;
  const row = tr.parentElement?.tagName === 'THEAD' ? 0 : tr.sectionRowIndex + 2;
  const pos = view.posAtDOM(wrapEl);
  const table = findTables(view.state).find((t) => pos >= t.from && pos <= t.to);
  if (!table) return null;
  const rowInfo = table.rows[row];
  if (!rowInfo) return null;
  return { row, col: cellEl.cellIndex, kind: rowInfo.kind, rows: table.rows.length, cols: table.rows[0]?.cells.length ?? 0 };
}

/** Apply a table context-menu action. A still-open cell editor inside the
 *  table is committed into the SAME dispatch (single undo step) unless the
 *  action removes its row/column, in which case the edit is dropped. */
export function applyTableMenuAction(
  view: EditorView,
  wrapEl: HTMLElement,
  ctx: TableMenuContext,
  action: TableMenuActionId
): void {
  const pos = view.posAtDOM(wrapEl);
  const table = findTables(view.state).find((t) => pos >= t.from && pos <= t.to);
  if (!table) return;
  const { row, col } = ctx;
  let changes: TableChange[] = [];
  switch (action) {
    case 'insert-row-above': changes = insertTableRowAt(table, row, false); break;
    case 'insert-row-below': changes = insertTableRowAt(table, row === 0 ? 1 : row, true); break;
    case 'move-row-up': changes = moveTableRowChanges(view.state, table, row, -1); break;
    case 'move-row-down': changes = moveTableRowChanges(view.state, table, row, 1); break;
    case 'duplicate-row': changes = duplicateTableRowChanges(view.state, table, row); break;
    case 'delete-row': changes = deleteTableRowChanges(view.state, table, row); break;
    case 'insert-col-left': changes = insertTableColumnAt(view.state, table, col, -1); break;
    case 'insert-col-right': changes = insertTableColumnAt(view.state, table, col, 1); break;
    case 'move-col-left': changes = moveTableColumnChanges(view.state, table, col, -1); break;
    case 'move-col-right': changes = moveTableColumnChanges(view.state, table, col, 1); break;
    case 'duplicate-col': changes = duplicateTableColumnChanges(view.state, table, col); break;
    case 'delete-col': changes = deleteTableColumnChanges(view.state, table, col); break;
    case 'sort-asc': changes = sortTableByColumnChanges(view.state, table, col, 1); break;
    case 'sort-desc': changes = sortTableByColumnChanges(view.state, table, col, -1); break;
  }
  // Commit the open cell editor (if any) into the same transaction so the
  // menu action and the pending edit stay one undo step, mirroring the
  // widget's runStructural. The widget's later blur-commit finds the source
  // already changed and drops its duplicate write.
  const input = wrapEl.querySelector<HTMLInputElement>('.cm-live-table-input');
  if (input) {
    const cellEl = input.closest('td, th') as HTMLTableCellElement | null;
    const editCtx = cellEl ? getTableMenuContext(view, wrapEl, cellEl) : null;
    const dropEdit =
      editCtx != null &&
      ((action === 'delete-row' && editCtx.row === row) || (action === 'delete-col' && editCtx.col === col));
    if (editCtx && !dropEdit) {
      const cell = table.rows[editCtx.row]?.cells[editCtx.col];
      if (cell && table.rows[editCtx.row]?.kind !== 'delimiter') {
        const insert = sanitizeCellSource(input.value);
        if (view.state.doc.sliceString(cell.from, cell.to) !== insert) {
          changes.push({ from: cell.from, to: cell.to, insert });
        }
      }
    }
  }
  if (changes.length === 0) return;
  view.dispatch({ changes: changes.sort(byChangeFrom) });
}

// ── Context-menu editing actions (note editor right-click menu) ──

/** Toggle an inline marker (`**` `*` `~~` `==` `` ` `` `$`) around the main
 *  selection: wrapped → unwrap, bare → wrap. Empty selection inserts a marker
 *  pair and parks the caret inside. */
export function toggleInlineMark(view: EditorView, marker: string) {
  const { from, to } = view.state.selection.main;
  const doc = view.state.doc;
  const m = marker.length;
  const before = doc.sliceString(Math.max(0, from - m), from);
  const after = doc.sliceString(to, to + m);
  // Guard `*` against matching inside `**`: refuse when the char beyond the
  // candidate marker is also `*`.
  const guarded = marker === '*'
    && (doc.sliceString(Math.max(0, from - m - 1), from - m) === '*' || doc.sliceString(to + m, to + m + 1) === '*');
  if (before === marker && after === marker && !guarded) {
    view.dispatch({
      changes: [
        { from: to, to: to + m },
        { from: from - m, to: from },
        // No-op insert keeps the selection mapping stable.
      ].sort(byChangeFrom),
      selection: { anchor: from - m, head: to - m },
    });
  } else {
    view.dispatch({
      changes: [
        { from, insert: marker },
        { from: to, insert: marker },
      ],
      selection: { anchor: from + m, head: to + m },
    });
  }
  view.focus();
}

export type LineBlockAction = 'ul' | 'ol' | 'task' | 'quote' | 'body' | 'h1' | 'h2' | 'h3' | 'h4' | 'h5' | 'h6';

const LINE_PREFIX_RE = /^(\s*)((?:>\s*)*)(#{1,6}\s+)?((?:[-*+]|\d+\.)\s+(?:\[[ xX]\]\s+)?)?/;

/** Apply a paragraph-level block type to every selected line: lists, quote,
 *  headings, or 正文 (strip all prefixes). Re-selecting the same type on a
 *  fully-typed range removes it (toggle). */
export function applyLineBlock(view: EditorView, action: LineBlockAction) {
  const { state } = view;
  const sel = state.selection.main;
  const startLine = state.doc.lineAt(sel.from);
  const endLine = state.doc.lineAt(sel.to);
  const prefixFor: Record<LineBlockAction, string> = {
    ul: '- ', ol: '1. ', task: '- [ ] ', quote: '> ', body: '',
    h1: '# ', h2: '## ', h3: '### ', h4: '#### ', h5: '##### ', h6: '###### ',
  };
  const wanted = prefixFor[action];

  interface Parsed { indent: string; quotes: string; rest: string; current: string }
  const parse = (text: string): Parsed => {
    const m = LINE_PREFIX_RE.exec(text)!;
    const current = [m[3], m[4]].filter(Boolean).join('');
    return { indent: m[1], quotes: m[2], rest: text.slice(m[0].length), current };
  };
  // 引用单独切换（一级 > 的增减），其余类型是「设置+再点取消」。
  if (action === 'quote') {
    const changes: TableChange[] = [];
    let allQuoted = true;
    for (let ln = startLine.number; ln <= endLine.number; ln++) {
      const t = state.doc.line(ln).text;
      if (t.trim() === '') continue;
      if (!/^\s*>/.test(t)) { allQuoted = false; break; }
    }
    for (let ln = startLine.number; ln <= endLine.number; ln++) {
      const line = state.doc.line(ln);
      if (line.text.trim() === '') continue;
      const next = allQuoted
        ? line.text.replace(/^(\s*)>\s?/, '$1')
        : line.text.replace(/^(\s*)/, '$1> ');
      if (next !== line.text) changes.push({ from: line.from, to: line.to, insert: next });
    }
    if (changes.length > 0) view.dispatch({ changes });
    view.focus();
    return;
  }
  // Toggle-off only when EVERY selected line already carries exactly the
  // wanted prefix (and nothing else to strip for 正文).
  let allMatch = true;
  for (let ln = startLine.number; ln <= endLine.number; ln++) {
    const p = parse(state.doc.line(ln).text);
    if (action === 'body' ? p.current === '' : p.current !== wanted) { allMatch = false; break; }
  }
  const toggleOff = action !== 'body' && allMatch;

  const changes: TableChange[] = [];
  for (let ln = startLine.number; ln <= endLine.number; ln++) {
    const line = state.doc.line(ln);
    if (line.text.trim() === '') continue; // blank lines stay blank
    const p = parse(line.text);
    const next = toggleOff ? p.indent + p.quotes + p.rest : p.indent + p.quotes + wanted + p.rest;
    if (next !== line.text) changes.push({ from: line.from, to: line.to, insert: next });
  }
  if (changes.length > 0) view.dispatch({ changes });
  view.focus();
}

export type BlockTemplate = 'table' | 'code' | 'math' | 'hr' | 'callout';

/** Insert a block template at the caret (replacing any selection), parked on
 *  blank lines so the block parses. The caret lands at the edit point. */
export function insertBlockTemplate(view: EditorView, kind: BlockTemplate) {
  const { state } = view;
  const sel = state.selection.main;
  const line = state.doc.lineAt(sel.from);
  // Non-empty line: move to its end and open two blank lines first.
  const at = line.text.trim() !== '' ? line.to : sel.from;
  const head = line.text.trim() !== '' ? '\n\n' : '';
  let body: string;
  let caretOffset: number; // from insertion start
  switch (kind) {
    case 'table':
      body = `|  |  |\n| --- | --- |\n|  |  |\n`;
      caretOffset = head.length + 2;
      break;
    case 'code':
      body = `\`\`\`\n\n\`\`\`\n`;
      caretOffset = head.length + 4;
      break;
    case 'math':
      body = `$$\n\n$$\n`;
      caretOffset = head.length + 3;
      break;
    case 'hr':
      body = `---\n`;
      caretOffset = head.length + 4;
      break;
    case 'callout':
      body = `> [!note] \n> \n`;
      caretOffset = head.length + 11;
      break;
  }
  view.dispatch({
    changes: { from: at, to: at === sel.from ? sel.to : at, insert: head + body },
    selection: { anchor: at + caretOffset },
    scrollIntoView: true,
  });
  view.focus();
}

/** Wrap the selection as a [[wiki link]]; empty selection gets an empty pair
 *  with the caret inside (autocomplete kicks in). */
export function insertWikiLink(view: EditorView) {
  const { from, to } = view.state.selection.main;
  view.dispatch({
    changes: [
      { from, insert: '[[' },
      { from: to, insert: ']]' },
    ],
    selection: { anchor: from + 2, head: to + 2 },
  });
  view.focus();
}

/** Wrap the selection as [text](url); when `url` is empty the caret lands
 *  between the parens ready for a paste. */
export function insertExternalLink(view: EditorView, url: string) {
  const { from, to } = view.state.selection.main;
  view.dispatch({
    changes: [
      { from, insert: '[' },
      { from: to, insert: `](${url})` },
    ],
    selection: url
      ? { anchor: to + 3 + url.length }
      : { anchor: to + 3 },
  });
  view.focus();
}

// ── In-table key bindings (Tab / Shift-Tab / Enter) ──

/** Move the caret one cell forward (dir=1) or backward (dir=-1). Tab past the
 *  last cell wraps to the next row's first cell, appending a fresh empty row
 *  at the bottom of the table when there is none. Returns false outside
 *  tables so the default bindings (indent etc.) keep working. */
function moveTableCell(view: EditorView, dir: 1 | -1): boolean {
  const { state } = view;
  const sel = state.selection.main;
  if (!sel.empty) return false;
  const hit = tableAtPos(state, sel.head);
  if (!hit) return false;
  const { table, rowIndex, row } = hit;

  let idx: number;
  if (row.kind === 'delimiter') {
    idx = dir === 1 ? row.cells.length : -1; // step straight to the adjacent row
  } else {
    idx = row.cells.findIndex((c) => sel.head >= c.rawFrom && sel.head <= c.rawTo);
    if (idx === -1) {
      // Caret sits on a delimiter pipe or outside the cells: take the nearest
      // cell in the travel direction.
      const next = row.cells.findIndex((c) => c.rawFrom > sel.head);
      const bound = next === -1 ? row.cells.length : next;
      idx = dir === 1 ? bound : bound - 1;
    } else {
      idx += dir;
    }
  }

  const stepRow = (ri: number) => {
    let n = ri + dir;
    while (n >= 0 && n < table.rows.length && table.rows[n].kind === 'delimiter') n += dir;
    return n;
  };

  let r = rowIndex;
  let c = idx;
  if (c >= row.cells.length) {
    const nr = stepRow(rowIndex);
    if (nr >= table.rows.length) {
      const cols = table.rows[0]?.cells.length ?? 1;
      const newRow = emptyTableRowSource(cols);
      view.dispatch({
        changes: { from: table.to, insert: '\n' + newRow },
        selection: { anchor: table.to + 1 + 2 }, // after the new row's "| "
        scrollIntoView: true,
      });
      return true;
    }
    r = nr;
    c = 0;
  } else if (c < 0) {
    const pr = stepRow(rowIndex);
    if (pr < 0) return true; // already on the first cell: swallow Shift-Tab
    r = pr;
    c = table.rows[pr].cells.length - 1;
  }
  const target = table.rows[r]?.cells[c];
  if (!target) return true; // ragged row: stay put, but keep Tab from indenting
  view.dispatch({ selection: { anchor: target.from }, scrollIntoView: true });
  return true;
}

/** Enter at the end of a table row inserts a fresh empty row below it (below
 *  the delimiter line when pressed on the header) and moves the caret into
 *  its first cell. Mid-line Enter falls through to the default newline. */
function insertTableRowBelow(view: EditorView): boolean {
  const { state } = view;
  const sel = state.selection.main;
  if (!sel.empty) return false;
  if (completionStatus(state) === 'active') return false; // let Enter accept completions
  const hit = tableAtPos(state, sel.head);
  if (!hit) return false;
  if (sel.head !== hit.row.to) return false;
  const anchorRow =
    hit.row.kind === 'header' && hit.table.rows[1]?.kind === 'delimiter'
      ? hit.table.rows[1]
      : hit.row;
  const cols = hit.table.rows[0]?.cells.length ?? 1;
  const newRow = emptyTableRowSource(cols);
  view.dispatch({
    changes: { from: anchorRow.to, insert: '\n' + newRow },
    selection: { anchor: anchorRow.to + 1 + 2 }, // after the new row's "| "
    scrollIntoView: true,
  });
  return true;
}

const tableKeymap = Prec.high(
  keymap.of([
    { key: 'Tab', run: (view) => moveTableCell(view, 1) },
    { key: 'Shift-Tab', run: (view) => moveTableCell(view, -1) },
    { key: 'Enter', run: insertTableRowBelow },
  ])
);

// ── Code fence auto-close (Obsidian-style) ──

/** Marks the closing-fence transaction dispatched by the filter below, so it
 *  never reacts to its own expansion. */
const fenceExpandAnn = Annotation.define<boolean>();

/** Typing the third backtick that completes a ``` fence on an otherwise empty
 *  line inserts "\n\n```" after it, leaving the caret on the empty content
 *  line between the fences. The expansion is merged into the typing
 *  transaction itself (sequential spec), so one Ctrl+Z undoes both.
 *
 *  Detected from the final document state (not the keystroke): the caret sits
 *  at the end of a line that is only whitespace + ``` and this transaction
 *  inserted the last backtick. The code-block guard looks at the PRE-typing
 *  state: a caret already inside a FencedCode node means this ``` line closes
 *  that block rather than opening a new one (checking post-typing is
 *  ambiguous — the closing fence sits exactly on the node boundary). */
const fenceAutoClose = EditorState.transactionFilter.of((tr) => {
  if (!tr.docChanged || !tr.isUserEvent('input.type') || tr.annotation(fenceExpandAnn)) return tr;
  if (tr.state.selection.ranges.length !== 1) return tr;
  const sel = tr.state.selection.main;
  if (!sel.empty) return tr;
  const line = tr.state.doc.lineAt(sel.head);
  if (sel.head !== line.to || !/^[ \t]*```$/.test(line.text)) return tr;
  // This transaction itself must have inserted the backtick at the caret
  // (rules out transactions that merely move the caret onto a ``` line).
  let typedBacktick = false;
  tr.changes.iterChanges((_fromA: number, _toA: number, _fromB: number, toB: number, inserted: { toString(): string }) => {
    if (toB === sel.head && inserted.toString().endsWith('`')) typedBacktick = true;
  });
  if (!typedBacktick) return tr;
  const start = tr.startState;
  const tree = ensureSyntaxTree(start, start.doc.length, 50) ?? syntaxTree(start);
  // side -1: a caret at the very end of an unclosed block still counts as
  // inside it (the typed fence would close, not open).
  let node: SyntaxNodeLike | null = tree.resolveInner(start.selection.main.head, -1);
  while (node) {
    if (node.name === 'FencedCode') return tr;
    node = node.parent;
  }
  // sequential: the spec's positions are in the post-typing document, and CM
  // merges both into ONE transaction — a single Ctrl+Z undoes the whole
  // expansion (typing + closing fence) at once.
  return [
    tr,
    {
      changes: { from: sel.head, insert: '\n\n```' },
      selection: { anchor: sel.head + 1 },
      scrollIntoView: true,
      sequential: true,
      annotations: fenceExpandAnn.of(true),
    },
  ];
});

/** Renders markdown semantics inline; syntax markers are hidden unless the
 *  caret is within/adjacent to their content (Obsidian-style live preview).
 *
 *  Implemented as a ViewPlugin over `view.visibleRanges`: only the visible
 *  part of the document is decorated. The previous full-document StateField
 *  scanned the entire syntax tree and ran several full-text regexes on every
 *  keystroke and caret move, which did not scale to long notes. */
const livePreviewPlugin = ViewPlugin.fromClass(
  class {
    decorations: DecorationSet;

    constructor(view: EditorView) {
      this.decorations = buildLivePreview(view);
    }

    update(u: ViewUpdate) {
      // While a non-empty selection is being dragged (mouse) or extended
      // (shift+arrows), the preview layout does not depend on it. Rebuilding on
      // every selection transaction would tear down and recreate rendered
      // widgets (images/math/tables) as the selection boundary sweeps across
      // them, causing visible flicker. Reuse the last set until the selection
      // collapses; doc/viewport changes always rebuild.
      if (
        !u.docChanged &&
        !u.viewportChanged &&
        u.state.selection.ranges.some((r) => !r.empty)
      ) {
        return;
      }
      if (u.docChanged || u.selectionSet || u.viewportChanged) {
        this.decorations = buildLivePreview(u.view);
      }
    }
  },
  { decorations: (v) => v.decorations }
);

type SyntaxNodeInfo = { name: string; from: number; to: number };
/** Structural subset of lezer's SyntaxNode (which is not a direct dependency). */
interface SyntaxNodeLike { name: string; from: number; to: number; parent: SyntaxNodeLike | null }
type DecoItem = {
  from: number;
  to: number;
  /** 'line' = Decoration.line, 'widget' = point widget; both are exempt from
   *  the "covered by a replace range" cleanup (they carry no text styling). */
  kind: 'mark' | 'replace' | 'line' | 'widget';
  deco: Decoration;
};

/** Language badge + copy button floated at the top-right of a fenced code
 *  block (Obsidian style). The widget is recreated on every rebuild (default
 *  eq), so the stored source range is always fresh when copying. */
class CodeHeaderWidget extends WidgetType {
  constructor(
    readonly lang: string,
    readonly from: number,
    readonly to: number
  ) {
    super();
  }
  toDOM(view: EditorView) {
    const span = document.createElement('span');
    span.className = 'cm-live-code-header';
    if (this.lang) {
      const label = document.createElement('span');
      label.className = 'cm-live-code-lang';
      label.textContent = this.lang;
      span.appendChild(label);
    }
    const btn = document.createElement('button');
    btn.className = 'cm-live-code-copy';
    btn.type = 'button';
    btn.textContent = '复制';
    btn.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const code = view.state.doc.sliceString(this.from, this.to);
      navigator.clipboard.writeText(code).then(() => {
        btn.textContent = '已复制';
        setTimeout(() => { btn.textContent = '复制'; }, 1200);
      }).catch(() => { /* ignore */ });
    });
    span.appendChild(btn);
    return span;
  }
  ignoreEvent(event: Event) {
    return event.type === 'mousedown';
  }
}

const INLINE_PARENTS = new Set([
  'Emphasis',
  'StrongEmphasis',
  'Strikethrough',
  'InlineCode',
  'Link',
  'Image',
]);

function buildLivePreview(view: EditorView): DecorationSet {
  const { state } = view;
  const builder = new RangeSetBuilder<Decoration>();

  const ranges = state.selection.ranges;
  const near = (from: number, to: number) =>
    ranges.some((r) => r.from <= to && r.to >= from);

  // ±1 adjacency is clamped to the marker's own line: an unclamped
  // near(from-1, to+1) bleeds across line boundaries, so a caret at the end
  // of the line above (or on an empty line above) would wrongly reveal the
  // marker's source.
  const markerNear = (n: { from: number; to: number }) => {
    const line = state.doc.lineAt(n.from);
    return near(Math.max(n.from - 1, line.from), Math.min(n.to + 1, line.to));
  };

  // Obsidian-style behaviour: only the line(s) that contain the cursor show raw
  // markdown markers; block-level elements that span multiple lines do not force
  // adjacent lines into source mode.
  const selectedLineRanges = ranges.map((r) => {
    const startLine = state.doc.lineAt(r.from);
    const endLine = state.doc.lineAt(r.to);
    return { from: startLine.from, to: endLine.to };
  });
  const onSelectedLine = (pos: number) =>
    selectedLineRanges.some((l) => pos >= l.from && pos <= l.to);

  const markItem = (from: number, to: number, cls: string): DecoItem => ({
    from, to, kind: 'mark', deco: mark(cls),
  });
  const replaceItem = (from: number, to: number, spec: Parameters<typeof Decoration.replace>[0]): DecoItem => ({
    from, to, kind: 'replace', deco: Decoration.replace(spec),
  });

  let adds: DecoItem[] = [];
  // Block-level constructs (tables, $$ math, horizontal rules) are rendered
  // by livePreviewBlockField — CodeMirror forbids block decorations from
  // view plugins. Their ranges are still collected here so overlapping
  // inline decorations get dropped. Table detection shares the syntax-tree
  // based findTables with the block field (fenced code excluded for free).
  const tableRanges: { from: number; to: number }[] = findTables(state);
  const blockMathRanges: { from: number; to: number }[] = [];

  // Only visible ranges are decorated. A block starting just above the
  // viewport (fenced code, table) may be rendered once scrolled to — that is
  // the same trade-off Obsidian makes.
  for (const vr of view.visibleRanges) {
    const codeRanges: { from: number; to: number }[] = [];
    const stack: SyntaxNodeInfo[] = [];

    syntaxTree(state).iterate({
      from: vr.from,
      to: vr.to,
      enter(node) {
        // Nearest enclosing construct (skipping Document/Paragraph) — the
        // iteration stack replaces the old O(n) scopeFor search.
        let parent: SyntaxNodeInfo | undefined;
        for (let k = stack.length - 1; k >= 0; k--) {
          if (stack[k].name !== 'Document' && stack[k].name !== 'Paragraph') {
            parent = stack[k];
            break;
          }
        }
        const n: SyntaxNodeInfo = { name: node.name, from: node.from, to: node.to };

        if (n.name === 'FencedCode' || n.name === 'InlineCode') {
          codeRanges.push({ from: n.from, to: n.to });
        }

        if (n.name === 'FencedCode') {
          // Obsidian-style code block: content lines get a full-width
          // background (also while editing inside). While the caret is
          // anywhere inside the block the fence lines stay expanded with
          // their ``` markers visible so the block remains editable; with
          // the caret away the fences collapse to a slim gap and a language
          // badge + copy button floats at the top-right.
          const caretInside = near(n.from, n.to);
          const openLine = state.doc.lineAt(n.from);
          const closeLine = state.doc.lineAt(n.to);
          const fenceRe = /^\s*(`{3,}|~{3,})\s*$/;
          // An unclosed fence (user is still typing) ends at the doc: then
          // the last line is content, not a fence.
          const hasClose = closeLine.number > openLine.number && fenceRe.test(closeLine.text);
          const lastContentLine = hasClose ? closeLine.number - 1 : closeLine.number;

          for (let ln = openLine.number + 1; ln <= lastContentLine; ln++) {
            const line = state.doc.line(ln);
            let cls = 'cm-live-codeblock-line';
            if (ln === openLine.number + 1) cls += ' cm-live-codeblock-first';
            if (ln === lastContentLine) cls += ' cm-live-codeblock-last';
            adds.push({ from: line.from, to: line.from, kind: 'line', deco: Decoration.line({ class: cls }) });
          }
          // With no content lines (an empty block) the fences stay expanded —
          // collapsing both would make the block zero-height and unclickable.
          const hasContent = lastContentLine >= openLine.number + 1;
          if (!caretInside && hasContent) {
            adds.push({ from: openLine.from, to: openLine.from, kind: 'line', deco: Decoration.line({ class: 'cm-live-fence' }) });
          }
          if (hasClose && !caretInside && hasContent) {
            adds.push({ from: closeLine.from, to: closeLine.from, kind: 'line', deco: Decoration.line({ class: 'cm-live-fence' }) });
          }
          if (hasContent && !caretInside) {
            const contentFrom = openLine.to + 1;
            const contentTo = state.doc.line(lastContentLine).to;
            const lang = openLine.text.replace(/^\s*(`{3,}|~{3,})\s*/, '').trim();
            adds.push({
              from: contentFrom, to: contentFrom, kind: 'widget',
              deco: Decoration.widget({ widget: new CodeHeaderWidget(lang, contentFrom, contentTo), side: -1 }),
            });
          }
        } else if (styleMarks[n.name]) {
          adds.push(markItem(n.from, n.to, styleMarks[n.name]));
        } else if (markerMarks.has(n.name) || n.name === 'CodeInfo') {
          // Citation link [[2]](siku-reader://…): lezer parses the inner [2]
          // as a shortcut-ref Link; keep ITS brackets visible so the citation
          // renders as [2] (matching the reading view). The outer [ and the
          // ](url) tail are hidden by the citation branch in the wiki pass.
          const citationInnerMark = n.name === 'LinkMark' && parent?.name === 'Link'
            && state.doc.sliceString(Math.max(0, parent.from - 1), parent.from) === '['
            && state.doc.sliceString(parent.to, parent.to + 16).startsWith('](siku-reader://');
          if (citationInnerMark) {
            adds.push(markItem(n.from, n.to, 'cm-live-marker'));
          } else {
          const inline = parent && INLINE_PARENTS.has(parent.name);
          // Inline markers keep their parent scope so both delimiters of a
          // wrapped emphasis/link stay visible while editing it. Fence markers
          // (``` / language info) follow the whole code block so the block
          // stays editable while the caret is anywhere inside it. Other block
          // markers (headings, blockquotes, list bullets) are tied to the
          // current line.
          const showSource = inline || parent?.name === 'FencedCode'
            ? near(parent!.from, parent!.to) || markerNear(n)
            : onSelectedLine(n.from) || markerNear(n);
          if (showSource) {
            adds.push(markItem(n.from, n.to, 'cm-live-marker'));
          } else {
            // QuoteMark covers only the `>` char; swallow the single space
            // after it too, so quoted text aligns flush with the quote bar.
            const hideTo = n.name === 'QuoteMark' && state.doc.sliceString(n.to, n.to + 1) === ' '
              ? n.to + 1
              : n.to;
            adds.push(replaceItem(n.from, hideTo, {}));
          }
          }
        } else if (n.name === 'URL') {
          // Inside a Link, a URL node is usually the destination `(url)` part —
          // but when the link TEXT is itself a URL (`[https://a](https://b)`),
          // GFM autolink marks the text as a URL node too. Only the destination
          // (preceded by `(`) is hidden/dimmed; a text URL needs no decoration —
          // the enclosing Link's cm-live-link mark already styles it.
          const precededByParen = parent?.name === 'Link'
            && /\(\s*$/.test(state.doc.sliceString(Math.max(0, n.from - 10), n.from));
          if (precededByParen && parent) {
            // URL part of a `[text](url)` link: hide it when rendering the link.
            if (near(parent.from, parent.to) || markerNear(n)) {
              adds.push(markItem(n.from, n.to, 'cm-live-marker'));
            } else {
              adds.push(replaceItem(n.from, n.to, {}));
            }
          } else if (parent?.name !== 'Link' && !markerNear(n)) {
            // Bare URL or <autolink>: keep it visible as a styled link while
            // the caret is away; plain text while editing.
            adds.push(markItem(n.from, n.to, 'cm-live-link'));
          }
        } else if (n.name === 'CodeText') {
          // Fenced code content is styled by the block's line decorations;
          // only indented code still needs the inline mark.
          if (parent?.name !== 'FencedCode') {
            adds.push(markItem(n.from, n.to, 'cm-live-codeblock'));
          }
        } else if (n.name === 'ListMark') {
          const inListItem = parent?.name === 'ListItem' || parent?.name === 'Task';
          if (inListItem && !onSelectedLine(n.from) && !markerNear(n)) {
            const text = state.doc.sliceString(n.from, n.to);
            if (/^\d+\./.test(text)) {
              // Ordered markers keep their number (Obsidian shows it).
              adds.push(markItem(n.from, n.to, 'cm-live-listmark'));
            } else {
              adds.push(replaceItem(n.from, n.to, { widget: new ListBulletWidget('•') }));
            }
          }
        } else if (n.name === 'TaskMarker') {
          if (!onSelectedLine(n.from) && !markerNear(n)) {
            const text = state.doc.sliceString(n.from, n.to).toLowerCase();
            adds.push(replaceItem(n.from, n.to, { widget: new TaskCheckWidget(text.includes('x')) }));
          }
        } else if (n.name === 'HorizontalRule') {
          // Rendered as a slim clickable line (text hidden via font-size: 0,
          // rule drawn with border-top). A line decoration — not a block
          // widget — keeps the `---` reachable by mouse click, and avoids a
          // block widget whose CSS margins would desync CM's height map.
          if (!onSelectedLine(n.from)) {
            const line = state.doc.lineAt(n.from);
            adds.push({ from: line.from, to: line.from, kind: 'line', deco: Decoration.line({ class: 'cm-live-hr-line' }) });
          }
        } else if (n.name === 'Image') {
          if (!onSelectedLine(n.from)) {
            const seg = state.doc.sliceString(n.from, n.to);
            // Support optional title: ![alt](url "title")
            const m = /!\[([^\]]*)\]\(([^)\s]+)(?:\s+"([^"]*)")?\)/.exec(seg);
            if (m) {
              const imageOptions = state.facet(imageOptionsFacet);
              const rawSrc = m[2];
              const isRemote = isRemoteImageSrc(rawSrc);
              const resolvedSrc = isRemote
                ? rawSrc
                : resolveLocalImageUrl(rawSrc, imageOptions);
              adds.push(replaceItem(n.from, n.to, {
                widget: new ImageWidget(resolvedSrc, m[1], m[3], isRemote),
              }));
            }
          }
        }

        stack.push(n);
      },
      leave() {
        stack.pop();
      },
    });

    // ── Regex-based decorations over the visible text slice ──
    const base = vr.from;
    const vtext = state.doc.sliceString(vr.from, vr.to);
    const inCode = (from: number, to: number) =>
      codeRanges.some((r) => from < r.to && to > r.from);
    let m: RegExpExecArray | null;

    // Wiki links: brackets hidden unless the caret is near the link. An alias
    // ([[target|alias]]) renders as just the alias, like Obsidian.
    const wikiRe = /\[\[([^\]\n]+)\]\]/g;
    while ((m = wikiRe.exec(vtext))) {
      const from = base + m.index;
      const to = from + m[0].length;
      if (inCode(from, to)) continue;
      // Citation link [[2]](siku-reader://…): lezer parses the inner [2] as a
      // shortcut-ref Link and leaves the destination as plain text, so the
      // generic URL-hiding never reaches it — hide the wrapper here instead.
      // Renders as [2], matching the reading view.
      const citeM = /^\(siku-reader:\/\/[^)\s]+\)/.exec(state.doc.sliceString(to, to + 1000));
      if (citeM) {
        if (onSelectedLine(from) || near(from, to + citeM[0].length)) continue;
        adds.push(replaceItem(from, from + 1, {})); // outer [
        adds.push(replaceItem(to - 1, to + citeM[0].length, {})); // outer ] + (url)
        continue;
      }
      if (onSelectedLine(from) || near(from, to)) {
        adds.push(markItem(from, to, 'cm-live-wiki'));
        continue;
      }
      const pipe = m[1].indexOf('|');
      const visibleFrom = pipe >= 0 ? from + 2 + pipe + 1 : from + 2;
      adds.push(replaceItem(from, visibleFrom, {}));
      adds.push(replaceItem(to - 2, to, {}));
      if (visibleFrom < to - 2) {
        adds.push(markItem(visibleFrom, to - 2, 'cm-live-wiki'));
      }
    }

    // ==highlight== (Obsidian flavour): markers hidden while the caret is away.
    const hlRe = /(?<![=])==([^=\n]+)==(?![=])/g;
    while ((m = hlRe.exec(vtext))) {
      const from = base + m.index;
      const to = from + m[0].length;
      if (inCode(from, to)) continue;
      if (onSelectedLine(from) || near(from, to)) {
        adds.push(markItem(from, to, 'cm-live-highlight'));
      } else {
        adds.push(replaceItem(from, from + 2, {}));
        adds.push(replaceItem(to - 2, to, {}));
        adds.push(markItem(from + 2, to - 2, 'cm-live-highlight'));
      }
    }

    // !pw[secret] password tokens: replaced by a masked widget while the
    // caret is away; the caret inside/adjacent keeps the raw source editable.
    // Escape contract (`\\` `\]` `\|`) lives in @/lib/passwordToken — the
    // widget gets the unescaped secret.
    const pwRe = pwTokenRe();
    while ((m = pwRe.exec(vtext))) {
      const from = base + m.index;
      const to = from + m[0].length;
      if (inCode(from, to)) continue;
      if (markerNear({ from, to })) continue;
      adds.push(replaceItem(from, to, { widget: new PasswordWidget(unescapePw(m[1])) }));
    }

    // Block math $$...$$ is rendered by livePreviewBlockField; here we only
    // collect the ranges so inline math/marks inside them are skipped.
    const blockMathRe = /\$\$([\s\S]+?)\$\$/g;
    while ((m = blockMathRe.exec(vtext))) {
      const from = base + m.index;
      const to = from + m[0].length;
      if (inCode(from, to)) continue;
      blockMathRanges.push({ from, to });
    }

    // Inline math uses a wider tolerance: after clicking the rendered widget
    // the caret may land a few chars past the `$...$` range.
    const inlineMathRe = /(?<!\\)\$(?!\$)([^$\n]+?)\$(?!\$)/g;
    while ((m = inlineMathRe.exec(vtext))) {
      const from = base + m.index;
      const to = from + m[0].length;
      if (inCode(from, to)) continue;
      if (blockMathRanges.some((r) => from >= r.from && to <= r.to)) continue;
      // Caret inside/adjacent → keep source. The ±5 tolerance is clamped to
      // the math's own line (inline math never spans lines) so a caret on the
      // line above/below doesn't count as "adjacent".
      const mathLine = state.doc.lineAt(from);
      if (near(Math.max(from - 5, mathLine.from), Math.min(to + 5, mathLine.to))) continue;
      adds.push(replaceItem(from, to, { widget: new MathWidget(m[1].trim(), false) }));
    }
  }

  // Drop decorations that overlap a rendered table or block-math range
  // (markers/links/inline math inside), which the block field replaces.
  if (tableRanges.length > 0) {
    adds = adds.filter((a) => !tableRanges.some((t) => a.from < t.to && a.to > t.from));
  }
  if (blockMathRanges.length > 0) {
    adds = adds.filter(
      (a) => !blockMathRanges.some((t) => a.from >= t.from && a.to <= t.to)
    );
  }

  // Inner decorations that are fully covered by a replace widget (e.g. image
  // marks inside a rendered image) are redundant and can conflict with the outer
  // widget when they share the same `from` position. Drop them. Line and point
  // decorations carry no text styling and must survive.
  const replaceRanges = adds.filter((a) => a.kind === 'replace');
  adds = adds.filter(
    (a) =>
      (a.kind !== 'mark' && a.kind !== 'replace') ||
      !replaceRanges.some(
        (r) => r !== a && r.from <= a.from && r.to >= a.to && (r.from < a.from || r.to > a.to)
      )
  );

  // RangeSetBuilder requires ranges added in ascending `from` order. If two
  // decorations share the exact same range, keep the replace (which hides
  // content) over a mark so the startSide ordering is deterministic. Line
  // decorations live in their own key space: they legitimately share a
  // position with a point widget or mark at the same line start.
  const seen = new Map<string, number>();
  adds = adds.filter((a, idx) => {
    const key = `${a.kind === 'line' ? 'L' : ''}${a.from}:${a.to}`;
    if (seen.has(key)) {
      const firstIdx = seen.get(key)!;
      if (a.kind === 'replace' && adds[firstIdx].kind !== 'replace') {
        adds[firstIdx] = a;
      }
      return false;
    }
    seen.set(key, idx);
    return true;
  });

  adds.sort((a, b) => a.from - b.from || a.to - b.to);
  for (const { from, to, deco } of adds) {
    builder.add(from, to, deco);
  }

  return builder.finish();
}

/** Block-level decorations (tables, block math). These MUST come from a
 *  StateField — CodeMirror forbids block decorations from view plugins — so
 *  the heavy inline work lives in the viewport-scoped plugin above while this
 *  field runs a few linear full-text scans. Horizontal rules deliberately use
 *  a plugin line decoration instead: a block widget's CSS margins are
 *  invisible to CM's height map (desyncing click coordinates) and the widget
 *  swallowed clicks, making the `---` source unreachable by mouse. */
/** Selected-line ranges as a compact key: every block decoration depends on
 *  the selection only through the lines it touches, so an unchanged key means
 *  a caret move cannot alter the decorations and the full-document rescans
 *  below can be skipped. */
function selectedLinesKey(state: EditorState): string {
  return state.selection.ranges
    .map((r) => {
      const a = state.doc.lineAt(r.from);
      const b = state.doc.lineAt(r.to);
      return `${a.from}:${b.to}`;
    })
    .join(',');
}

type BlockDecoValue = { decorations: DecorationSet; selKey: string };

const livePreviewBlockField = StateField.define<BlockDecoValue>({
  create(state) {
    return { decorations: buildBlockDecorations(state), selKey: selectedLinesKey(state) };
  },
  update(value, tr) {
    if (!tr.docChanged && !tr.selection) {
      return { decorations: value.decorations.map(tr.changes), selKey: value.selKey };
    }
    const selKey = selectedLinesKey(tr.state);
    if (!tr.docChanged) {
      // Caret moved but stayed on the same line(s): decorations unchanged.
      if (selKey === value.selKey) return value;
      // Same drag guard as the inline plugin: keep widgets alive while a
      // non-empty selection is being dragged.
      if (tr.state.selection.ranges.some((r) => !r.empty)) {
        return { decorations: value.decorations, selKey };
      }
    }
    return { decorations: buildBlockDecorations(tr.state), selKey };
  },
  provide: (f) => EditorView.decorations.from(f, (v) => v.decorations),
});

function buildBlockDecorations(state: EditorState): DecorationSet {
  const builder = new RangeSetBuilder<Decoration>();
  const adds: { from: number; to: number; deco: Decoration }[] = [];

  const selectedLineRanges = state.selection.ranges.map((r) => {
    const startLine = state.doc.lineAt(r.from);
    const endLine = state.doc.lineAt(r.to);
    return { from: startLine.from, to: endLine.to };
  });
  const overlapsSelection = (from: number, to: number) =>
    selectedLineRanges.some((l) => from <= l.to && to >= l.from);

  // Code ranges — math / table lines inside fenced or inline code stay raw.
  const codeRanges: { from: number; to: number; block: boolean }[] = [];
  syntaxTree(state).iterate({
    enter(node) {
      if (node.name === 'FencedCode' || node.name === 'InlineCode') {
        codeRanges.push({ from: node.from, to: node.to, block: node.name === 'FencedCode' });
      }
    },
  });
  // Block widgets (tables, $$…$$) are only blocked by *block* code. Gating them
  // on InlineCode too broke valid tables: one stray backtick above the table
  // makes Lezer extend an InlineCode node over it, so the table fell back to
  // source — while the reading view (remark) renders it fine, because an
  // unmatched backtick stays literal text there. Inline code is a span and
  // cannot contain a block, so it must not block a block widget.
  const inFencedCode = (from: number, to: number) =>
    codeRanges.some((r) => r.block && from < r.to && to > r.from);

  const text = state.doc.toString();
  let m: RegExpExecArray | null;

  // Block math $$...$$.
  const blockMathRe = /\$\$([\s\S]+?)\$\$/g;
  while ((m = blockMathRe.exec(text))) {
    const from = m.index;
    const to = from + m[0].length;
    if (inFencedCode(from, to) || overlapsSelection(from, to)) continue;
    const lineFrom = state.doc.lineAt(from).from;
    const lineTo = state.doc.lineAt(to).to;
    const widget = new MathWidget(m[1].trim(), true);
    adds.push({
      from,
      to,
      deco: Decoration.replace(
        lineFrom === from && lineTo === to ? { widget, block: true } : { widget }
      ),
    });
  }

  // Tables: syntax-tree GFM tables (see findTables), rendered unless the
  // caret is inside. Pipe lines inside fenced code never reach here — the
  // tree does not parse them as tables.
  for (const table of findTables(state)) {
    if (overlapsSelection(table.from, table.to)) continue;
    const source = state.doc.sliceString(table.from, table.to);
    adds.push({
      from: table.from,
      to: table.to,
      deco: Decoration.replace({
        widget: new TableWidget(parseMarkdownTable(source), source, table),
        block: true,
      }),
    });
  }

  adds.sort((a, b) => a.from - b.from || a.to - b.to);
  for (const a of adds) {
    builder.add(a.from, a.to, a.deco);
  }
  return builder.finish();
}

/** `[[` autocomplete against note titles. The getters are read on every
 *  completion request, so the extension itself never has to be rebuilt when
 *  note titles change (which happens on every autosave). */
function wikiAutocomplete(getNotes: () => Note[], getCurrentId: () => string) {
  return autocompletion({
    override: [
      (ctx: CompletionContext) => {
        const before = ctx.state.doc.sliceString(0, ctx.pos);
        const idx = before.lastIndexOf('[[');
        if (idx === -1) return null;
        const afterIdx = before.indexOf(']]', idx);
        if (afterIdx !== -1 && afterIdx < ctx.pos) return null;
        const query = before.slice(idx + 2).toLowerCase();
        if (query.length > 40) return null;
        const currentId = getCurrentId();
        const matches = getNotes()
          .filter((n) => n.id !== currentId && n.title.toLowerCase().includes(query))
          .slice(0, 8);
        if (matches.length === 0) return null;
        return {
          from: idx + 2,
          options: matches.map((n) => ({
            label: n.title,
            type: 'text',
            // Custom apply: closeBrackets has usually already auto-closed the
            // `[[` with a `]]` sitting right after the cursor. Appending our
            // own `]]` unconditionally produced `[[title]]]]` — so reuse the
            // existing closer when present, otherwise add one.
            apply: (view, _completion, from, to) => {
              const hasCloser = view.state.doc.sliceString(to, to + 2) === ']]';
              const insert = hasCloser ? n.title : `${n.title}]]`;
              view.dispatch({
                changes: { from, to, insert },
                selection: { anchor: from + insert.length + (hasCloser ? 2 : 0) },
              });
            },
          })),
        };
      },
    ],
  });
}

/** Resolve a [[link]] target (title or alias) to a note. */
function resolveTarget(raw: string, notes: Note[]): { id: string | null; title: string } {
  const title = raw.split('|')[0].trim();
  const target = notes.find(
    (n) =>
      n.title.trim().toLowerCase() === title.toLowerCase() ||
      (() => {
        try {
          const aliases = JSON.parse(n.aliases || '[]');
          return Array.isArray(aliases) && aliases.some((a: string) => a.trim().toLowerCase() === title.toLowerCase());
        } catch {
          return false;
        }
      })()
  );
  return { id: target?.id ?? null, title };
}

const editorTheme = EditorView.theme({
  // fontSize intentionally NOT set here: it comes from the `fontSize` prop
  // (notes settings) via fontSizeTheme appended after this theme.
  '&': { backgroundColor: 'transparent', height: '100%' },
  '.cm-scroller': { fontFamily: 'inherit', lineHeight: '1.65' },
  '.cm-gutters': {
    backgroundColor: 'transparent',
    borderRight: '1px solid rgb(var(--codex-primary) / 0.06)',
    color: 'rgb(var(--codex-primary) / 0.25)',
    paddingRight: '2px',
  },
  // oneDark is always applied (below) for its syntax palette; its neutral
  // colors assume a dark background, so anything structural follows the app
  // theme vars instead — otherwise the light theme gets #abb2bf body text
  // on white.
  '.cm-content': {
    caretColor: 'rgb(var(--text-primary))',
    color: 'rgb(var(--text-primary))',
    padding: '1rem 0.75rem',
  },
  '.cm-cursor': { borderLeftColor: 'rgb(var(--text-primary))' },
  // CodeMirror's drawSelection paints a dedicated layer instead of using the
  // browser's native ::selection. oneDark's focused selector is more specific
  // than a plain `.cm-selectionBackground`, so override the exact selector as
  // well. Use a blue selection to match the preview view and keep it readable
  // on both the light and dark app themes.
  '&.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground': {
    backgroundColor: 'rgb(59 130 246 / 0.45)',
  },
  '.cm-selectionBackground': {
    backgroundColor: 'rgb(59 130 246 / 0.28)',
  },
  '.cm-content ::selection': {
    backgroundColor: 'rgb(59 130 246 / 0.45)',
  },
  '.cm-panels': {
    backgroundColor: 'rgb(var(--surface))',
    color: 'rgb(var(--text-primary))',
  },
  // Search/replace panel (basicSetup's @codemirror/search): CM's default
  // styling is a light gray box with gradient buttons — replace it with the
  // app theme vars. Text fields/buttons/checkboxes use CM's own class names
  // (cm-textfield / cm-button / cm-checkbox), so the goto-line panel gets the
  // same treatment for free.
  '.cm-panel': {
    fontFamily: 'inherit',
    fontSize: '12px',
  },
  '.cm-panel.cm-search': {
    padding: '6px 10px',
    borderTop: '1px solid rgb(var(--surface-hover))',
  },
  '.cm-panel .cm-textfield': {
    backgroundColor: 'rgb(var(--background))',
    color: 'rgb(var(--text-primary))',
    border: '1px solid rgb(var(--surface-hover))',
    borderRadius: '6px',
    padding: '3px 8px',
    outline: 'none',
  },
  '.cm-panel .cm-textfield:focus': {
    borderColor: 'rgb(var(--primary))',
  },
  '.cm-panel .cm-button': {
    backgroundImage: 'none',
    backgroundColor: 'rgb(var(--surface-hover))',
    color: 'rgb(var(--text-primary))',
    border: 'none',
    borderRadius: '6px',
    padding: '3px 10px',
    margin: '0 2px',
    cursor: 'pointer',
  },
  '.cm-panel .cm-button:hover': {
    filter: 'brightness(1.15)',
  },
  '.cm-panel label': {
    color: 'rgb(var(--text-secondary))',
    display: 'inline-flex',
    alignItems: 'center',
    gap: '3px',
    margin: '0 4px',
    whiteSpace: 'nowrap',
  },
  '.cm-panel .cm-checkbox': {
    accentColor: 'rgb(var(--primary))',
  },
  '.cm-panel.cm-search [name=close]': {
    color: 'rgb(var(--text-secondary))',
    cursor: 'pointer',
  },
  '.cm-tooltip': {
    backgroundColor: 'rgb(var(--surface))',
    color: 'rgb(var(--text-primary))',
    border: '1px solid rgb(var(--surface-hover))',
  },
  '&.cm-focused': { outline: 'none' },
});

/** Chinese labels for the built-in search/replace and goto-line panels
 *  (basicSetup's @codemirror/search) — CodeMirror's i18n hook is
 *  EditorState.phrases; keys must match the library's English source strings. */
const zhPanelPhrases = EditorState.phrases.of({
  'Find': '查找',
  'Replace': '替换',
  'next': '下一个',
  'previous': '上一个',
  'all': '全部',
  'match case': '区分大小写',
  'regexp': '正则',
  'by word': '全词匹配',
  'replace': '替换',
  'replace all': '全部替换',
  'close': '关闭',
  'current match': '当前匹配',
  'replaced $ matches': '已替换 $ 处',
  'replaced match on line $': '已替换第 $ 行的匹配',
  'on line': '所在行',
  'go to line': '跳转到行',
  'go': '跳转',
});

// ── Component ──────────────────────────────────────────────────────────

interface Props {
  value: string;
  onChange: (v: string) => void;
  /** 可选：提供则启用 [[wiki]] 补全/点击 */
  notes?: Note[];
  currentNoteId?: string;
  onNavigate?: (id: string) => void;
  onCreateLink?: (title: string) => void;
  /** 编辑器滚动时回调（分屏同步滚动用） */
  onEditorScroll?: () => void;
  /** 输入法组合状态变化（组合期间不要自动保存，见 NoteEditor）。 */
  onCompositionChange?: (composing: boolean) => void;
  /** 暴露 EditorView 实例（分屏同步滚动用） */
  editorRef?: (view: EditorView | null) => void;
  /** 额外扩展（外壳层如光标位置监听等） */
  extensions?: Extension[];
  /** Current vault id used to save pasted/dropped image attachments. */
  vaultId?: string;
  /** Absolute path to the vault attachments directory (for resolving relative image paths). */
  attachmentsDir?: string;
  /** Editor font size in px (notes settings). Default 16. */
  fontSize?: number;
  /** Soft-wrap long lines (notes settings). Default true. Off = horizontal
   *  scroll with visual lines == source lines, for reliable column selection. */
  lineWrap?: boolean;
  /** false = source mode: raw markdown without live-preview rendering. */
  livePreview?: boolean;
}

// Stable identity matters: @uiw/react-codemirror lists `basicSetup` in its
// extension-reconfigure effect deps. An inline object here would dispatch a
// full CodeMirror reconfigure on every React render (i.e. every keystroke).
const MARKDOWN_BASIC_SETUP = {
  foldGutter: false,
  highlightActiveLine: false,
  // Selecting a line must not paint every identical line with the
  // "selection match" decoration. That made copying repeated code lines look
  // like the wrong line was selected. The find panel still highlights actual
  // search matches independently.
  highlightSelectionMatches: false,
};

export function MarkdownEditor({
  value,
  onChange,
  notes,
  currentNoteId,
  onNavigate,
  onCreateLink,
  onEditorScroll,
  onCompositionChange,
  editorRef,
  extensions,
  vaultId,
  attachmentsDir,
  fontSize = 16,
  lineWrap = true,
  livePreview = true,
}: Props) {
  // Volatile props are read through refs by the long-lived CodeMirror
  // extensions below. Autosave replaces the note list and callback identities
  // every few seconds; rebuilding the extension array for that made
  // @uiw/react-codemirror dispatch a full `reconfigure` on each save, which
  // visibly re-rendered the editor (and could interrupt IME composition).
  const notesRef = useRef(notes);
  const currentNoteIdRef = useRef(currentNoteId);
  const onNavigateRef = useRef(onNavigate);
  const onCreateLinkRef = useRef(onCreateLink);
  const onEditorScrollRef = useRef(onEditorScroll);
  const onCompositionChangeRef = useRef(onCompositionChange);
  notesRef.current = notes;
  currentNoteIdRef.current = currentNoteId;
  onNavigateRef.current = onNavigate;
  onCreateLinkRef.current = onCreateLink;
  onEditorScrollRef.current = onEditorScroll;
  onCompositionChangeRef.current = onCompositionChange;
  const hasNotes = notes !== undefined;

  // Ctrl/Cmd+click handling: wiki links navigate (or create); external
  // markdown links and bare URLs open in the system browser. A plain click
  // enters edit mode so the user can modify the link without being pulled away.
  const linkClick = useMemo<Extension>(() => {
    const openExternal = (url: string) => {
      shellOpen(url).catch(() => window.open(url, '_blank', 'noopener'));
    };
    return EditorView.domEventHandlers({
      mousedown(event, view) {
        if (!(event.ctrlKey || event.metaKey)) return false;
        const pos = view.posAtCoords({ x: event.clientX, y: event.clientY });
        if (pos == null) return false;

        // Wiki link [[target]] / [[target|alias]].
        const notes = notesRef.current;
        if (notes) {
          const text = view.state.doc.toString();
          const re = /\[\[([^\]\n]+)\]\]/g;
          let m: RegExpExecArray | null;
          while ((m = re.exec(text))) {
            // Citation links [[2]](siku-reader://…) only look like wiki links;
            // leave them to the Link branch below.
            if (text.slice(m.index + m[0].length, m.index + m[0].length + 14).startsWith('(siku-reader://')) continue;
            if (pos >= m.index && pos < m.index + m[0].length) {
              event.preventDefault();
              const { id, title } = resolveTarget(m[1], notes);
              if (id) onNavigateRef.current?.(id);
              else onCreateLinkRef.current?.(title);
              return true;
            }
          }
        }

        // External link: walk the syntax tree up from the click position to
        // find a Link ([text](url)) or bare URL node.
        let node: SyntaxNodeLike | null = syntaxTree(view.state).resolveInner(pos, 0);
        while (node) {
          if (node.name === 'Link') {
            const seg = view.state.doc.sliceString(node.from, node.to);
            const um = /\(([^)\s]+)(?:\s+"[^"]*")?\)/.exec(seg);
            // Citation link [[2]](siku-reader://…): lezer parses the inner
            // [2] as a shortcut-ref Link and leaves the destination outside
            // the Link node — look right past it for the ](url) tail.
            const citationUm = um ?? /^\]\((siku-reader:\/\/[^)\s]+)\)/.exec(
              view.state.doc.sliceString(node.to, node.to + 1000)
            );
            const url = um?.[1] ?? citationUm?.[1];
            if (url?.startsWith('siku-reader://')) {
              const target = parseReaderUrl(url);
              if (target) {
                event.preventDefault();
                openReaderLink(target);
                return true;
              }
              return false;
            }
            if (um && isRemoteImageSrc(um[1])) {
              event.preventDefault();
              openExternal(um[1]);
              return true;
            }
            return false;
          }
          if (node.name === 'URL') {
            const url = view.state.doc.sliceString(node.from, node.to).replace(/^<|>$/g, '');
            if (isRemoteImageSrc(url)) {
              event.preventDefault();
              openExternal(url);
              return true;
            }
            return false;
          }
          node = node.parent;
        }
        return false;
      },
    });
  }, []);

  const imageOptions = useMemo<ResolveImageOptions>(() => ({ attachmentsDir }), [attachmentsDir]);

  // Appended after editorTheme so the notes-settings font size wins.
  const fontSizeTheme = useMemo(
    () => EditorView.theme({ '&': { fontSize: `${fontSize}px` } }),
    [fontSize]
  );

  // Paste / drop image files into the editor, save them to the vault attachments
  // directory, and insert a standard Markdown image link at the cursor.
  const imagePasteDropExtension = useMemo<Extension | null>(() => {
    if (!vaultId) return null;
    // Shared tail: save bytes under a 截图-<timestamp> name and insert the
    // markdown image link at the caret.
    const saveAndInsert = async (view: EditorView, bytes: number[], ext: string) => {
      const stamp = shotStamp();
      const relPath = await saveAttachmentBytes({
        bytes,
        filename: `截图-${stamp}.${ext}`,
        vaultId,
      });
      const pos = view.state.selection.main.from;
      const insert = `![截图-${stamp}.${ext}](${relPath})`;
      view.dispatch({
        changes: { from: pos, insert },
        selection: { anchor: pos + insert.length },
        scrollIntoView: true,
      });
    };
    return EditorView.domEventHandlers({
      paste(event, view) {
        const clipboardData = event.clipboardData;
        if (!clipboardData) return false;
        const types = Array.from(clipboardData.types || []);
        const hasImage = types.some((t) => t === 'Files' || t.startsWith('image/'));
        if (hasImage) {
          // Read the image straight from the paste payload instead of the system
          // clipboard: the webview receives the real file/bitmap here, while a raw
          // clipboard read fails when the source only put a file list or a format
          // that cannot be decoded (e.g. arboard ConversionFailure on Windows).
          const item = Array.from(clipboardData.items || []).find(
            (it) => it.kind === 'file' && it.type.startsWith('image/'),
          );
          const file =
            item?.getAsFile() ??
            Array.from(clipboardData.files || []).find((f) => f.type.startsWith('image/'));
          if (!file) return false;
          event.preventDefault();
          (async () => {
            try {
              const buffer = await file.arrayBuffer();
              const bytes = Array.from(new Uint8Array(buffer));
              const extByType: Record<string, string> = {
                'image/png': 'png',
                'image/jpeg': 'jpg',
                'image/gif': 'gif',
                'image/webp': 'webp',
                'image/bmp': 'bmp',
                'image/svg+xml': 'svg',
              };
              const ext = file.name ? file.name.split('.').pop() ?? 'png' : extByType[file.type] ?? 'png';
              await saveAndInsert(view, bytes, ext);
            } catch (err) {
              console.error('paste image:', err);
            }
          })();
          return true;
        }
        // WebKitGTK (Linux) reports NO Files/image types for a clipboard
        // bitmap — same gap the chat input handles. When the clipboard carries
        // no text either, fall back to the native clipboard read so a
        // screenshot pasted with Ctrl+V still lands as an attachment.
        const hasText = Array.from(clipboardData.items || []).some((i) => i.kind === 'string');
        if (hasText) return false;
        event.preventDefault();
        (async () => {
          try {
            const shot = await readClipboardShot();
            if (shot) await saveAndInsert(view, base64ToBytes(shot.base64), 'png');
          } catch (err) {
            console.error('paste clipboard image:', err);
          }
        })();
        return true;
      },
      drop(event, view) {
        const files = event.dataTransfer?.files;
        if (!files || files.length === 0) return false;
        const imageFile = Array.from(files).find((f) => f.type.startsWith('image/'));
        if (!imageFile) return false;
        event.preventDefault();
        (async () => {
          try {
            const buffer = await imageFile.arrayBuffer();
            const bytes = Array.from(new Uint8Array(buffer));
            const relPath = await saveAttachmentBytes({
              bytes,
              filename: imageFile.name,
              vaultId,
            });
            const alt = imageFile.name.replace(/\.[^.]+$/, '');
            const pos = view.posAtCoords({ x: event.clientX, y: event.clientY });
            const insertPos = pos ?? view.state.selection.main.from;
            view.dispatch({ changes: { from: insertPos, insert: `![${alt}](${relPath})` } });
          } catch (err) {
            console.error('drop image:', err);
          }
        })();
        return true;
      },
    });
  }, [vaultId]);

  const assembled = useMemo(() => {
    const list: Extension[] = [
      markdown({ base: markdownLanguage, codeLanguages: languages }),
      // Live-preview decorations are opt-out: source mode (NoteEditor's
      // 源码模式) shows raw markdown without any rendering.
      ...(livePreview ? [livePreviewPlugin, livePreviewBlockField] as Extension[] : []),
      // Structural table keys (Tab/Shift-Tab/Enter between cells). Active only
      // on table source lines — the handlers return false elsewhere — so this
      // is useful in source mode too.
      tableKeymap,
      // Chinese labels for the search/replace panel (and goto-line).
      zhPanelPhrases,
      // Auto-close a ``` fence when its third backtick is typed (works in
      // source mode too — no rendering involved).
      fenceAutoClose,
      oneDark,
      editorTheme,
      fontSizeTheme,
      // 列选择（矩形选区）：Alt+左键拖选 / 中键（滚轴按压）拖选 /
      // Shift+Alt+方向键，复制粘贴按行对齐。依赖多选区支持；crosshair
      // 光标提示 Alt 按住时可列选。中键拖选复用同一套矩形逻辑，CM 接管
      // 拖拽后 preventDefault，WebView 的自动滚动不会触发。
      EditorState.allowMultipleSelections.of(true),
      rectangularSelection({
        eventFilter: (e) => (e.altKey && e.button === 0) || e.button === 1,
      }),
      crosshairCursor(),
      ...(lineWrap ? [EditorView.lineWrapping] : []),
      EditorView.domEventHandlers({
        scroll: () => onEditorScrollRef.current?.(),
        compositionstart: () => {
          onCompositionChangeRef.current?.(true);
          return false;
        },
        compositionend: () => {
          onCompositionChangeRef.current?.(false);
          return false;
        },
      }),
      imageOptionsFacet.of(imageOptions),
      linkClick,
    ];
    if (hasNotes) {
      list.push(wikiAutocomplete(
        () => notesRef.current ?? [],
        () => currentNoteIdRef.current ?? ''
      ));
    }
    if (imagePasteDropExtension) list.push(imagePasteDropExtension);
    if (extensions) list.push(...extensions);
    return list;
  }, [hasNotes, extensions, imageOptions, imagePasteDropExtension, livePreview, fontSizeTheme, lineWrap, linkClick]);

  return (
    <CodeMirror
      ref={(cm) => {
        editorRef?.(cm?.view ?? null);
      }}
      value={value}
      onChange={onChange}
      extensions={assembled}
      height="100%"
      style={{ height: '100%', fontSize: `${fontSize}px` }}
      basicSetup={MARKDOWN_BASIC_SETUP}
      className="h-full overflow-hidden"
    />
  );
}
