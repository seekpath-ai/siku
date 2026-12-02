/** Minimal GFM table parse/rebuild used to translate table cells without
 * letting the model rewrite the table structure. */
export type TableAlign = 'left' | 'center' | 'right' | null;

export interface MarkdownTable {
  header: string[];
  align: TableAlign[];
  rows: string[][];
  /** Lines before/after the table (usually empty, but keep them). */
  prefix: string;
  suffix: string;
}

function splitCells(line: string): string[] {
  let s = line.trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|')) s = s.slice(0, -1);
  const cells: string[] = [];
  let cur = '';
  let inCode = false;
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c === '`') { inCode = !inCode; cur += c; continue; }
    if (c === '\\' && i + 1 < s.length) { cur += c; cur += s[++i]; continue; }
    if (c === '|' && !inCode) { cells.push(cur.trim()); cur = ''; continue; }
    cur += c;
  }
  cells.push(cur.trim());
  return cells;
}

function parseAlign(cell: string): TableAlign {
  const c = cell.trim();
  const left = c.startsWith(':');
  const right = c.endsWith(':');
  if (left && right) return 'center';
  if (right) return 'right';
  if (left) return 'left';
  return null;
}

export function parseMarkdownTable(markdown: string): MarkdownTable | null {
  const lines = markdown.replace(/\r\n/g, '\n').split('\n');
  for (let i = 0; i + 1 < lines.length; i++) {
    if (!lines[i].includes('|') || !lines[i + 1].includes('|')) continue;
    const header = splitCells(lines[i]);
    const sep = splitCells(lines[i + 1]);
    if (header.length < 2 || sep.length !== header.length) continue;
    if (!sep.every((c) => /^:?-{3,}:?$/.test(c.trim()))) continue;
    const rows: string[][] = [];
    let j = i + 2;
    while (j < lines.length && lines[j].includes('|') && lines[j].trim()) {
      const cells = splitCells(lines[j]);
      while (cells.length < header.length) cells.push('');
      rows.push(cells.slice(0, header.length));
      j++;
    }
    return {
      header,
      align: sep.map(parseAlign),
      rows,
      prefix: lines.slice(0, i).join('\n'),
      suffix: lines.slice(j).join('\n'),
    };
  }
  return null;
}

export function renderMarkdownTable(table: MarkdownTable): string {
  const sep = table.align.map((a) => a === 'center' ? ':---:' : a === 'right' ? '---:' : a === 'left' ? ':---' : '---');
  const lines = [
    `| ${table.header.join(' | ')} |`,
    `| ${sep.join(' | ')} |`,
    ...table.rows.map((r) => `| ${r.join(' | ')} |`),
  ];
  return `${table.prefix ? `${table.prefix}\n` : ''}${lines.join('\n')}${table.suffix ? `\n${table.suffix}` : ''}`;
}

function shouldTranslateCell(text: string): boolean {
  const value = text.trim();
  if (!value) return false;
  if (/^[0-9.,%+\-–—/():\s]+$/.test(value)) return false;
  if (/^(?:https?:\/\/|www\.)\S+$/i.test(value)) return false;
  if (/^`[^`]*`$/.test(value) || /^\$[^$]*\$$/.test(value)) return false;
  return /[A-Za-z\u4e00-\u9fff]/.test(value);
}

/** Returns a table whose translatable cells are replaced by translated text.
 * Missing/failed translations fall back to the source cell. */
export function translateTableCells(
  table: MarkdownTable,
  translate: (text: string) => Promise<string>,
): Promise<MarkdownTable> {
  const cache = new Map<string, Promise<string>>();
  const get = (text: string) => {
    if (!shouldTranslateCell(text)) return Promise.resolve(text);
    let p = cache.get(text);
    if (!p) { p = translate(text).catch(() => text); cache.set(text, p); }
    return p;
  };
  return Promise.all([
    Promise.all(table.header.map(get)),
    Promise.all(table.rows.map((row) => Promise.all(row.map(get)))),
  ]).then(([header, rows]) => ({ ...table, header, rows }));
}

export interface TableCellTranslationInput {
  key: string;
  text: string;
}

export function collectTableCells(table: MarkdownTable): TableCellTranslationInput[] {
  const cells: TableCellTranslationInput[] = [];
  table.header.forEach((text, c) => {
    if (shouldTranslateCell(text)) cells.push({ key: `H:${c}`, text });
  });
  table.rows.forEach((row, r) => row.forEach((text, c) => {
    if (shouldTranslateCell(text)) cells.push({ key: `R:${r}:${c}`, text });
  }));
  return cells;
}

export function applyTableTranslations(
  table: MarkdownTable,
  translations: Record<string, string>,
): MarkdownTable {
  return {
    ...table,
    header: table.header.map((text, c) => translations[`H:${c}`] ?? text),
    rows: table.rows.map((row, r) => row.map((text, c) => translations[`R:${r}:${c}`] ?? text)),
  };
}
