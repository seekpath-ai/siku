/**
 * remark plugin: render Obsidian-style `==highlight==` as HTML <mark>.
 *
 * The editor's live preview already handles this syntax with a regex. The
 * reading view goes through react-markdown/remark, whose default grammar does
 * not know `==`; without this plugin the markers leak into the rendered text.
 *
 * Text inside inline code, fenced code and math is not a `text` node, so it is
 * deliberately left untouched. Markdown emphasis inside the markers remains
 * ordinary phrasing content when it sits inside one text node.
 */
const HIGHLIGHT_RE = /(?<![=])==([^=\n]+)==(?![=])/g;

type MdNode = {
  type?: string;
  value?: string;
  children?: MdNode[];
  data?: Record<string, unknown>;
};

type HighlightNode = {
  type: 'highlight';
  children: { type: 'text'; value: string }[];
  data: { hName: 'mark' };
};

function splitHighlight(value: string): (MdNode | HighlightNode)[] {
  const out: (MdNode | HighlightNode)[] = [];
  let last = 0;
  let match: RegExpExecArray | null;
  HIGHLIGHT_RE.lastIndex = 0;

  while ((match = HIGHLIGHT_RE.exec(value))) {
    if (match.index > last) out.push({ type: 'text', value: value.slice(last, match.index) });
    out.push({
      type: 'highlight',
      children: [{ type: 'text', value: match[1] }],
      data: { hName: 'mark' },
    });
    last = match.index + match[0].length;
  }

  if (last < value.length) out.push({ type: 'text', value: value.slice(last) });
  return out.length > 0 ? out : [{ type: 'text', value }];
}

export function remarkHighlight() {
  return (tree: unknown) => {
    const walk = (node: MdNode) => {
      if (!Array.isArray(node.children)) return;

      let i = 0;
      while (i < node.children.length) {
        const child = node.children[i];
        if (child.type === 'text' && typeof child.value === 'string' && child.value.includes('==')) {
          const replacements = splitHighlight(child.value);
          // A text node that is exactly one `==highlight==` produces a
          // single replacement node — still a replacement, not a no-op.
          const hasHighlight = replacements.some((replacement) => replacement.type === 'highlight');
          if (hasHighlight) {
            node.children.splice(i, 1, ...(replacements as MdNode[]));
            i += replacements.length - 1;
          }
        } else {
          walk(child);
        }
        i += 1;
      }
    };

    walk(tree as MdNode);
  };
}
