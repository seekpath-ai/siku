/**
 * remark plugin: render same-line `$$…$$` as display math.
 *
 * remark-math's grammar (micromark-extension-math) only treats `$$` fences on
 * their own lines as display math; a `$$…$$` sharing its line with prose is
 * parsed as *inline* math even though it uses double dollars. The notes
 * editor's live preview renders every `$$…$$` with KaTeX's display mode, so
 * without this the reading view disagreed (small inline glyphs, operators'
 * limits moved to the side).
 *
 * The mdast node does not retain the delimiter length, so each `inlineMath`
 * node's source span is measured against the original markdown (ReactMarkdown
 * puts it on `file.value`). Double-dollar math is re-classed as rehype-katex's
 * `math-display`, which keeps the paragraph/link/table structure intact while
 * switching KaTeX to display mode.
 */

/** Minimal mdast shape (the project doesn't depend on @types/mdast). */
interface MdNode {
  type: string;
  data?: { hProperties?: Record<string, unknown> };
  position?: { start?: { offset?: number }; end?: { offset?: number } };
  children?: MdNode[];
}

/** Number of consecutive `$` starting at `offset` (step 1) or ending there (-1). */
function dollarRun(source: string, offset: number, step: 1 | -1): number {
  let count = 0;
  for (let i = offset; source[i] === '$'; i += step) count++;
  return count;
}

export function remarkDisplayMath() {
  return (tree: unknown, file: { value?: unknown }): void => {
    const source = typeof file.value === 'string' ? file.value : '';
    if (!source.includes('$$')) return;

    const walk = (node: MdNode): void => {
      if (node.type === 'inlineMath') {
        const start = node.position?.start?.offset;
        const end = node.position?.end?.offset;
        if (
          start != null &&
          end != null &&
          dollarRun(source, start, 1) >= 2 &&
          dollarRun(source, end - 1, -1) >= 2
        ) {
          const className = node.data?.hProperties?.className;
          if (Array.isArray(className)) {
            node.data!.hProperties!.className = className.map((name) =>
              name === 'math-inline' ? 'math-display' : name
            );
          }
        }
      }
      node.children?.forEach(walk);
    };

    walk(tree as MdNode);
  };
}
