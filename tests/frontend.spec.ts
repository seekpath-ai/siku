import { test, expect } from '@playwright/test';

const BASE_URL = 'http://localhost:1420';

test.describe('思库 E2E', () => {
  test.beforeEach(async ({ page }) => {
    page.on('pageerror', (err) => console.error(`[Page Error] ${err.message}`));
    page.on('console', (msg) => {
      if (msg.type() === 'error') console.error(`[Browser Error] ${msg.text()}`);
    });
    // Onboarding is now persisted via localStorage; keep it completed in tests
    // so it does not block navigation or add skip-onboarding delays.
    await page.addInitScript(() => {
      try {
        localStorage.setItem('siku.onboarding.completed', '1');
      } catch { /* ignore */ }
    });
  });

  // ===== 基础加载 =====
  test('页面加载无异常 + 标题正确', async ({ page }) => {
    const errors: string[] = [];
    page.on('pageerror', (err) => errors.push(err.message));
    page.on('console', (msg) => {
      if (msg.type() === 'error') errors.push(msg.text());
    });

    await page.goto(BASE_URL, { waitUntil: 'networkidle' });
    await expect(page).toHaveTitle('思库 · 让灵感涌动');
    expect(errors.filter(e => !e.includes('asset.localhost'))).toEqual([]);
  });

  // ===== 导航结构 =====
  test('侧边栏 7 个主导航项全部可见', async ({ page }) => {
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });

    const sidebar = page.locator('aside.w-11');
    await expect(sidebar).toBeVisible();

    const navItems = ['图书馆', '对话', '知识库', '科研追踪', '笔记', '知识图谱', '文件列表'];
    for (const item of navItems) {
      await expect(sidebar.locator(`button[title="${item}"]`)).toBeVisible();
    }
  });

  test('导航跳转正确', async ({ page }) => {
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });

    const sidebar = page.locator('aside.w-11');
    const routes: Record<string, string> = {
      '图书馆': '/library',
      '知识库': '/knowledge',
      '文件列表': '/files',
    };

    for (const [label, path] of Object.entries(routes)) {
      await sidebar.locator(`button[title="${label}"]`).click();
      await page.waitForTimeout(800);
      expect(page.url()).toContain(path);
    }
  });

  // ===== 空状态页面 =====
  test('图书馆空状态', async ({ page }) => {
    await page.goto(BASE_URL + '/library', { waitUntil: 'networkidle' });

    // Without Tauri backend: error state or empty state, or loading skeleton.
    // 查询失败要经过 react-query 重试退避，轮询等待而不是定长 sleep。
    const target = page
      .getByText('还没有导入任何文献')
      .or(page.getByText('加载文献失败'))
      .or(page.locator('.animate-pulse').first())
      .or(page.locator('.animate-spin').first());
    await expect(target).toBeVisible({ timeout: 15000 });
  });

  test('知识库页面加载', async ({ page }) => {
    await page.goto(BASE_URL + '/knowledge', { waitUntil: 'load' });
    await page.waitForTimeout(3000);
    // Page should render without crashing
    const title = await page.title();
    expect(title).toBe('思库 · 让灵感涌动');
  });

  test('科研追踪页面加载', async ({ page }) => {
    await page.goto(BASE_URL + '/research', { waitUntil: 'load' });
    await page.waitForTimeout(3000);
    // Page should render without crashing
    const title = await page.title();
    expect(title).toBe('思库 · 让灵感涌动');
  });

  test('笔记页面加载', async ({ page }) => {
    await page.goto(BASE_URL + '/notes', { waitUntil: 'networkidle' });
    await page.waitForTimeout(2000);

    await expect(page.getByText('文件列表')).toBeVisible();
    await expect(page.locator('button[title="新建笔记"]').first()).toBeVisible();
  });

  test('知识图谱页面加载', async ({ page }) => {
    await page.goto(BASE_URL + '/graph', { waitUntil: 'networkidle' });
    await page.waitForTimeout(3000);

    const hasGraph = await page.locator('canvas').isVisible().catch(() => false);
    const hasEmpty = await page.getByText('暂无图谱数据').isVisible().catch(() => false);
    expect(hasGraph || hasEmpty).toBeTruthy();
  });

  test('文件浏览器页面加载', async ({ page }) => {
    await page.goto(BASE_URL + '/files', { waitUntil: 'networkidle' });
    await page.waitForTimeout(2000);

    // Should show the path navigator
    const hasHome = await page.locator('button').first().isVisible();
    expect(hasHome).toBeTruthy();
  });

  // ===== 对话页面 =====
  test('对话页面加载 + 新建会话', async ({ page }) => {
    await page.goto(BASE_URL + '/chat', { waitUntil: 'networkidle' });
    await page.waitForTimeout(2000);

    const hasNewAgent = await page.getByText('新建智能体').isVisible().catch(() => false);
    const hasAgentSection = await page.getByText('智能体').isVisible().catch(() => false);
    const hasProjectFiles = await page.getByText('项目文件').isVisible().catch(() => false);
    expect(hasNewAgent || hasAgentSection || hasProjectFiles).toBeTruthy();
  });

  test('设置页面加载', async ({ page }) => {
    await page.goto(BASE_URL + '/settings', { waitUntil: 'networkidle' });
    await page.waitForTimeout(2000);

    // Sidebar categories
    await expect(page.getByRole('button', { name: '通用', exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: '模型提供商', exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: '智能体默认值', exact: true })).toBeVisible();
    // Default active panel
    await expect(page.getByRole('heading', { name: '通用设置', exact: true })).toBeVisible();
  });

  // ===== 暗色主题 =====
  test('暗色主题 CSS 变量正确', async ({ page }) => {
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });

    // Theme variables hold RGB triplets consumed as `rgb(var(--x))`.
    const bgColor = await page.evaluate(() =>
      getComputedStyle(document.documentElement).getPropertyValue('--background').trim());
    expect(bgColor).toBe('26 26 30');

    const primary = await page.evaluate(() =>
      getComputedStyle(document.documentElement).getPropertyValue('--primary').trim());
    expect(primary).toBe('43 155 255');
  });

  // ===== 中性双模式主题 =====
  test('玄墨 / 素白主题的 CSS 变量正确', async ({ page }) => {
    const themes = [
      { preset: 'ink-dark', bg: '16 17 19', primary: '252 252 252', fg: '16 18 22', sidebar: '21 25 33', indicator: '2 133 255', avatar: '0.15', scheme: 'dark' },
      { preset: 'ink-light', bg: '254 255 255', primary: '26 28 31', fg: '255 255 255', sidebar: '247 249 252', indicator: '1 105 204', avatar: '0.15', scheme: 'light' },
    ];

    for (const theme of themes) {
      await page.addInitScript((preset) => {
        try { localStorage.setItem('siku-theme', JSON.stringify({ preset, overrides: null })); } catch { /* ignore */ }
      }, theme.preset);
      await page.goto(BASE_URL, { waitUntil: 'networkidle' });
      const actual = await page.evaluate(() => {
        const style = getComputedStyle(document.documentElement);
        const vars = ['background', 'sidebar', 'primary', 'primary-foreground', 'chat-indicator', 'avatar-saturation'];
        return {
          ...Object.fromEntries(vars.map((name) => [name, style.getPropertyValue(`--${name}`).trim()])),
          scheme: style.colorScheme,
        };
      });
      expect(actual.background).toBe(theme.bg);
      expect(actual.sidebar).toBe(theme.sidebar);
      expect(actual.primary).toBe(theme.primary);
      expect(actual['primary-foreground']).toBe(theme.fg);
      expect(actual['chat-indicator']).toBe(theme.indicator);
      expect(actual['avatar-saturation']).toBe(theme.avatar);
      expect(actual.scheme).toBe(theme.scheme);
    }
  });

  test('护眼绿 / 深蓝浅色变体的 CSS 变量正确', async ({ page }) => {
    const themes = [
      { preset: 'eye-care-light', bg: '242 248 243', primary: '21 128 61', fg: '255 255 255', sidebar: '230 241 233' },
      { preset: 'ocean-light', bg: '243 248 255', primary: '3 105 161', fg: '255 255 255', sidebar: '231 241 252' },
    ];
    for (const theme of themes) {
      await page.addInitScript((preset) => {
        try { localStorage.setItem('siku-theme', JSON.stringify({ preset, overrides: null, mode: 'light' })); } catch { /* ignore */ }
      }, theme.preset);
      await page.goto(BASE_URL, { waitUntil: 'networkidle' });
      const actual = await page.evaluate(() => {
        const style = getComputedStyle(document.documentElement);
        const vars = ['background', 'sidebar', 'primary', 'primary-foreground'];
        return {
          ...Object.fromEntries(vars.map((name) => [name, style.getPropertyValue(`--${name}`).trim()])),
          scheme: style.colorScheme,
        };
      });
      expect(actual.background).toBe(theme.bg);
      expect(actual.sidebar).toBe(theme.sidebar);
      expect(actual.primary).toBe(theme.primary);
      expect(actual['primary-foreground']).toBe(theme.fg);
      expect(actual.scheme).toBe('light');
    }
  });

  test('深蓝主题使用独立青蓝主色', async ({ page }) => {
    await page.addInitScript(() => {
      try { localStorage.setItem('siku-theme', JSON.stringify({ preset: 'ocean', mode: 'dark', overrides: null })); } catch { /* ignore */ }
    });
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });
    const actual = await page.evaluate(() => {
      const style = getComputedStyle(document.documentElement);
      const vars = ['background', 'primary', 'primary-hover', 'primary-foreground', 'focus'];
      return Object.fromEntries(vars.map((name) => [name, style.getPropertyValue(`--${name}`).trim()]));
    });
    expect(actual.background).toBe('15 23 42');
    expect(actual.primary).toBe('56 189 248');
    expect(actual['primary-hover']).toBe('125 211 252');
    expect(actual['primary-foreground']).toBe('11 18 32');
    expect(actual.focus).toBe('56 189 248');
  });

  // ===== 外观模式 / 主色派生 =====
  test('外观模式切换主题变体，主色覆盖自动派生前景', async ({ page }) => {
    await page.addInitScript(() => {
      try {
        localStorage.setItem('siku-theme', JSON.stringify({
          preset: 'ink-dark',
          mode: 'light',
          overrides: { primary_brand: '#facc15' },
        }));
      } catch { /* ignore */ }
    });
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });
    const actual = await page.evaluate(() => {
      const style = getComputedStyle(document.documentElement);
      return {
        background: style.getPropertyValue('--background').trim(),
        primary: style.getPropertyValue('--primary').trim(),
        foreground: style.getPropertyValue('--primary-foreground').trim(),
        focus: style.getPropertyValue('--focus').trim(),
        sidebar: style.getPropertyValue('--sidebar').trim(),
      };
    });
    expect(actual.background).toBe('254 255 255');
    expect(actual.primary).toBe('250 204 21');
    expect(actual.foreground).toBe('11 13 16');
    expect(actual.focus).toBe('1 105 204');
    expect(actual.sidebar).toBe('247 249 252');
  });

  test('旧 accent 覆盖迁移为主色', async ({ page }) => {
    await page.addInitScript(() => {
      try {
        localStorage.setItem('siku-theme', JSON.stringify({
          preset: 'ink-light',
          mode: 'light',
          overrides: { accent: '#c21984', accent_hover: '#a0006a' },
        }));
      } catch { /* ignore */ }
    });
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });
    const actual = await page.evaluate(() => {
      const style = getComputedStyle(document.documentElement);
      return {
        primary: style.getPropertyValue('--primary').trim(),
        hover: style.getPropertyValue('--primary-hover').trim(),
        foreground: style.getPropertyValue('--primary-foreground').trim(),
      };
    });
    expect(actual.primary).toBe('194 25 132');
    expect(actual.hover).toBe('160 0 106');
    expect(actual.foreground).toBe('255 255 255');
  });

  test('跟随系统模式会监听系统深浅色变化', async ({ page }) => {
    await page.emulateMedia({ colorScheme: 'light' });
    await page.addInitScript(() => {
      try {
        localStorage.setItem('siku-theme', JSON.stringify({ preset: 'ink-dark', overrides: null, mode: 'system' }));
      } catch { /* ignore */ }
    });
    await page.goto(BASE_URL, { waitUntil: 'networkidle' });
    const background = () => page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--background').trim());
    expect(await background()).toBe('254 255 255');

    await page.emulateMedia({ colorScheme: 'dark' });
    await page.waitForFunction(() => getComputedStyle(document.documentElement).getPropertyValue('--background').trim() === '16 17 19');
    expect(await background()).toBe('16 17 19');
  });

  test('玄墨主题启用开关滑块使用主色前景', async ({ page }) => {
    await page.addInitScript(() => {
      try { localStorage.setItem('siku-theme', JSON.stringify({ preset: 'ink-dark', mode: 'dark', overrides: null })); } catch { /* ignore */ }
    });
    await page.goto(BASE_URL + '/settings', { waitUntil: 'networkidle' });
    await page.waitForTimeout(1200);
    const switchThumb = page.locator('[role="switch"] span').first();
    await expect(switchThumb).toBeVisible();
    const color = await switchThumb.evaluate((el) => getComputedStyle(el).backgroundColor);
    expect(color).toBe('rgb(16, 18, 22)');
  });

  test('宠物球与宠物预览使用主题渐变', async ({ page }) => {
    await page.addInitScript(() => {
      try { localStorage.setItem('siku-theme', JSON.stringify({ preset: 'ink-dark', mode: 'dark', overrides: null })); } catch { /* ignore */ }
    });
    await page.goto(BASE_URL + '/settings', { waitUntil: 'networkidle' });
    await page.waitForTimeout(1000);
    const ball = page.locator('[data-pet-ball-preview]');
    await expect(ball).toBeVisible();
    const backgroundImage = await ball.evaluate((el) => getComputedStyle(el).backgroundImage);
    expect(backgroundImage).toContain('rgb(2, 133, 255)');
    expect(backgroundImage).toContain('rgb(252, 252, 252)');
  });

  // ===== 截图 =====
  test('各页面截图', async ({ page }) => {
    const pages = ['/library', '/chat', '/knowledge', '/notes', '/graph', '/files', '/settings'];
    for (const path of pages) {
      await page.goto(BASE_URL + path, { waitUntil: 'networkidle' });
        await page.waitForTimeout(1500);
      await page.screenshot({
        path: `tests/screenshots/${path.replace(/\//g, '_')}.png`,
        fullPage: true,
      });
    }
  });
});
