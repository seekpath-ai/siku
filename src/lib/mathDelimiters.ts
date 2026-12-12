import { unified } from 'unified';
import remarkParse from 'remark-parse';

interface MdNode {
  type: string;
  position?: { start: { offset?: number }; end: { offset?: number } };
  children?: MdNode[];
}

/** Locate fenced/indented code blocks and inline code spans with the real
 *  markdown parser — these ranges must never see delimiter conversion
 *  (`\(` in a shell regex like `sed 's/\(x\)/\1/'` is not math). */
function codeRanges(src: string): [number, number][] {
  const tree = unified().use(remarkParse).parse(src) as unknown as MdNode;
  const ranges: [number, number][] = [];
  const walk = (node: MdNode) => {
    if (node.type === 'code' || node.type === 'inlineCode') {
      const s = node.position?.start.offset;
      const e = node.position?.end.offset;
      if (s != null && e != null) ranges.push([s, e]);
      return; // code nodes hold no children to scan
    }
    node.children?.forEach(walk);
  };
  walk(tree);
  return ranges.sort((a, b) => a[0] - b[0]);
}

// `(?<!\\)` guards against an escaped backslash: `\\(` is a literal backslash
// followed by `(`, not a math opener.
function convertSegment(text: string): string {
  return text
    .replace(/(?<!\\)\\\[([\s\S]*?)(?<!\\)\\\]/g, (_m, inner) => `$$${inner}$$`)
    .replace(/(?<!\\)\\\(([\s\S]*?)(?<!\\)\\\)/g, (_m, inner) => `$${inner}$`);
}

/** remark-math treats `$$x$$` on one line as inline math, not display math.
 *  Normalize a line that is just one same-line `$$...$$` (only whitespace
 *  around it) into a real block: `$$\nx\n$$`.
 *
 *  The body repeats the line's indentation. It must: a formula inside a list
 *  item (`  $$x$$`) with its body at column 0 ends the list item — the opening
 *  fence became empty display math, the formula fell out as a plain paragraph,
 *  and the leftover closing fence turned into literal `$$` text (with a 2-space
 *  indent it instead opened a new block that swallowed the following blocks).
 *
 *  Lines with other text or with several `$$...$$` stay untouched — rewriting
 *  them would mangle mixed prose/formula lines; same-line math is rendered in
 *  display mode by the remarkDisplayMath plugin instead. Code blocks/inline
 *  code are never touched, and CRLF line endings are preserved. */
export function normalizeDisplayMathBlocks(src: string): string {
  if (!src.includes('$$')) return src;
  const ranges = codeRanges(src);
  const convert = (text: string) => text.replace(
    // The body may not contain `$$`, so two formulas on one line never merge
    // into a single broken block.
    /(^|\n)([ \t]*)\$\$((?:(?!\$\$)[^\n])*?)\$\$([ \t]*)(\r?)(?=\n|$)/g,
    (match, lead: string, indent: string, inner: string, _trailing: string, cr: string) => {
      const body = inner.trim();
      if (!body) return match;
      const eol = cr ? '\r\n' : '\n';
      return `${lead}${indent}$$${eol}${indent}${body}${eol}${indent}$$${cr}`;
    },
  );
  let out = '';
  let pos = 0;
  for (const [s, e] of ranges) {
    if (s < pos) continue;
    out += convert(src.slice(pos, s));
    out += src.slice(s, e);
    pos = e;
  }
  out += convert(src.slice(pos));
  return out;
}

/** Convert LLM-style math delimiters `\(...\)` / `\[...\]` (the default output
 *  of GPT-/DeepSeek-style models) into the `$...$` / `$$...$$` that
 *  remark-math understands. Code blocks and inline code are located with the
 *  real parser and copied byte-for-byte, so normal content is not corrupted. */
export function normalizeMathDelimiters(src: string): string {
  if (!src.includes('\\(') && !src.includes('\\[')) return src;
  const ranges = codeRanges(src);
  let out = '';
  let pos = 0;
  for (const [s, e] of ranges) {
    if (s < pos) continue; // nested/overlapping ranges can't occur, stay safe
    out += convertSegment(src.slice(pos, s));
    out += src.slice(s, e);
    pos = e;
  }
  out += convertSegment(src.slice(pos));
  return out;
}
