import { expect, test } from '@playwright/test';

test('阅读渲染把 ==高亮== 转成 mark，代码里的等号保持原样', async ({ page }) => {
  await page.goto('/library', { waitUntil: 'domcontentloaded' });

  const result = await page.evaluate(async () => {
    const { default: React } = await import('/node_modules/.vite/deps/react.js');
    const { default: ReactDOMClient } = await import('/node_modules/.vite/deps/react-dom_client.js');
    const { default: ReactMarkdown } = await import('/node_modules/.vite/deps/react-markdown.js');
    const { remarkHighlight } = await import('/src/lib/remarkHighlight.ts');

    const host = document.createElement('div');
    host.id = 'markdown-highlight-test';
    document.body.appendChild(host);
    const root = ReactDOMClient.createRoot(host);
    root.render(
      React.createElement(
        ReactMarkdown,
        { remarkPlugins: [remarkHighlight] },
        '前 ==重点== 后，代码 `==不是==`，未闭合 ==保留',
      ),
    );

    await new Promise<void>((resolve) => {
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
    });

    return {
      text: host.textContent ?? '',
      marks: host.querySelectorAll('mark').length,
      markText: host.querySelector('mark')?.textContent ?? '',
    };
  });

  expect(result.marks).toBe(1);
  expect(result.markText).toBe('重点');
  expect(result.text).toContain('前 重点 后');
  expect(result.text).toContain('==不是==');
  expect(result.text).toContain('未闭合 ==保留');
});

test('整段只有一个 ==高亮== 时也会转成 mark', async ({ page }) => {
  await page.goto('/library', { waitUntil: 'domcontentloaded' });

  const result = await page.evaluate(async () => {
    const { default: React } = await import('/node_modules/.vite/deps/react.js');
    const { default: ReactDOMClient } = await import('/node_modules/.vite/deps/react-dom_client.js');
    const { default: ReactMarkdown } = await import('/node_modules/.vite/deps/react-markdown.js');
    const { remarkHighlight } = await import('/src/lib/remarkHighlight.ts');

    const host = document.createElement('div');
    host.id = 'markdown-highlight-only-test';
    document.body.appendChild(host);
    const root = ReactDOMClient.createRoot(host);
    root.render(
      React.createElement(
        ReactMarkdown,
        { remarkPlugins: [remarkHighlight] },
        '==python -m netkubebench --agent shellagent --model deepseek/deepseek-flash --case case01_rbac_init_forbidden --output-csv results/main/shellagent_modeA.csv==',
      ),
    );

    await new Promise<void>((resolve) => {
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
    });

    return {
      text: host.textContent ?? '',
      marks: host.querySelectorAll('mark').length,
      markText: host.querySelector('mark')?.textContent ?? '',
    };
  });

  expect(result.marks).toBe(1);
  expect(result.markText).toBe('python -m netkubebench --agent shellagent --model deepseek/deepseek-flash --case case01_rbac_init_forbidden --output-csv results/main/shellagent_modeA.csv');
  expect(result.text).not.toContain('==');
});
