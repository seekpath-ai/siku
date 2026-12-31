/**
 * Runtime UI theming.
 *
 * All palette colors are CSS variables holding RGB triplets (see :root in
 * index.css and tailwind.config.ts), so a theme switch is just rewriting
 * those variables — no rebuild, no reload. The choice persists in
 * AppSettings (`theme_preset` + `theme_overrides`) and is mirrored to
 * localStorage so the next launch applies it synchronously, before React
 * renders (no flash of the wrong theme).
 *
 * Two writers: the settings page (AppearanceSettings) and the agent's
 * `set_app_theme` tool. Both go through AppSettings; the frontend re-applies
 * on the `app:settings_changed` event the backend emits after every save.
 */
import { listen } from '@/lib/events';
import { settingsAppGet, settingsAppSave } from '@/lib/tauri';

function isTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

export interface ThemePreset {
  id: string;
  name: string;
  /** Native window/menu appearance for this palette. */
  appearance: 'light' | 'dark';
  /** CSS variable name (without --) → "R G B" triplet. */
  vars: Record<string, string>;
}

/** Default dark palette. */
const DEFAULT_DARK: ThemePreset = {
  id: 'default-dark',
  name: '深色（默认）',
  appearance: 'dark',
  vars: {
    'background': '26 26 30',
    'surface': '36 36 43',
    'surface-hover': '46 46 54',
    'composer': '26 26 30',
    'sidebar': '26 26 30',
    'primary-foreground': '255 255 255',
    'primary-hover': '41 142 233',
    'focus': '43 155 255',
    'primary': '43 155 255',
    'accent': '39 174 96',
    'text-primary': '245 245 245',
    'text-secondary': '156 163 175',
    'chat-bg': '13 13 13',
    'chat-surface': '20 20 20',
    'chat-hover': '26 26 26',
    'chat-border': '38 38 38',
    'chat-border-light': '51 51 51',
    'chat-primary': '245 245 245',
    'chat-secondary': '163 163 163',
    'chat-muted': '115 115 115',
    'chat-accent': '25 195 125',
    'chat-accent-hover': '21 167 106',
    'chat-indicator': '25 195 125',
    'avatar-saturation': '1',
    'warning': '245 158 11',
    'danger': '239 68 68',
    'chat-code': '10 10 10',
    'graph-paper': '96 165 250',
    'graph-note': '74 222 128',
    'graph-tag': '250 204 21',
    'graph-knowledge': '192 132 252',
  },
};

const LIGHT: ThemePreset = {
  id: 'light',
  name: '浅色',
  appearance: 'light',
  vars: {
    'background': '245 245 244',
    'surface': '255 255 255',
    'surface-hover': '231 229 228',
    'composer': '245 245 244',
    'sidebar': '245 245 244',
    'primary-foreground': '255 255 255',
    'primary-hover': '91 114 245',
    'focus': '74 99 245',
    'primary': '74 99 245',
    'accent': '22 163 74',
    'text-primary': '28 25 23',
    'text-secondary': '87 83 78',
    'chat-bg': '255 255 255',
    'chat-surface': '247 247 248',
    'chat-hover': '238 238 240',
    'chat-border': '228 228 231',
    'chat-border-light': '212 212 216',
    'chat-primary': '24 24 27',
    'chat-secondary': '82 82 91',
    'chat-muted': '113 113 122',
    'chat-accent': '16 163 127',
    'chat-accent-hover': '13 140 109',
    'chat-indicator': '16 163 127',
    'avatar-saturation': '1',
    'warning': '217 119 6',
    'danger': '220 38 38',
    'chat-code': '244 244 245',
    // Inline code: the default pink (#F0ABFC) is unreadable on white.
    'prose-code': '190 24 93',
    'graph-paper': '37 99 235',
    'graph-note': '21 128 61',
    'graph-tag': '161 98 7',
    'graph-knowledge': '126 34 206',
  },
};

const EYE_CARE: ThemePreset = {
  id: 'eye-care',
  name: '护眼绿',
  appearance: 'dark',
  vars: {
    'background': '30 38 32',
    'surface': '38 47 40',
    'surface-hover': '47 58 50',
    'composer': '30 38 32',
    'sidebar': '30 38 32',
    'primary-foreground': '255 255 255',
    'primary-hover': '42 143 233',
    'focus': '43 155 255',
    'primary': '43 155 255',
    'accent': '74 222 128',
    'text-primary': '232 240 233',
    'text-secondary': '160 175 163',
    'chat-bg': '22 29 24',
    'chat-surface': '28 36 30',
    'chat-hover': '34 44 37',
    'chat-border': '44 56 47',
    'chat-border-light': '56 70 59',
    'chat-primary': '228 237 230',
    'chat-secondary': '158 175 161',
    'chat-muted': '110 130 115',
    'chat-accent': '74 222 128',
    'chat-accent-hover': '56 189 110',
    'chat-indicator': '74 222 128',
    'avatar-saturation': '1',
    'warning': '245 158 11',
    'danger': '239 68 68',
    'chat-code': '18 24 20',
    'graph-paper': '96 165 250',
    'graph-note': '74 222 128',
    'graph-tag': '250 204 21',
    'graph-knowledge': '192 132 252',
  },
};

const OCEAN: ThemePreset = {
  id: 'ocean',
  name: '深蓝',
  appearance: 'dark',
  vars: {
    'background': '15 23 42',
    'surface': '30 41 59',
    'surface-hover': '51 65 85',
    'composer': '15 23 42',
    'sidebar': '15 23 42',
    'primary-foreground': '255 255 255',
    'primary-hover': '40 141 232',
    'focus': '43 155 255',
    'primary': '43 155 255',
    'accent': '56 189 248',
    'text-primary': '241 245 249',
    'text-secondary': '148 163 184',
    'chat-bg': '11 18 32',
    'chat-surface': '17 26 43',
    'chat-hover': '23 34 54',
    'chat-border': '35 48 72',
    'chat-border-light': '47 62 90',
    'chat-primary': '241 245 249',
    'chat-secondary': '148 163 184',
    'chat-muted': '100 116 139',
    'chat-accent': '56 189 248',
    'chat-accent-hover': '34 165 228',
    'chat-indicator': '56 189 248',
    'avatar-saturation': '1',
    'warning': '245 158 11',
    'danger': '239 68 68',
    'chat-code': '8 14 26',
    'graph-paper': '96 165 250',
    'graph-note': '74 222 128',
    'graph-tag': '250 204 21',
    'graph-knowledge': '192 132 252',
  },
};

/** Cool blue-gray light/dark pair: blue-black surfaces, inverted actions, blue focus. */
const INK_DARK: ThemePreset = {
  id: 'ink-dark',
  name: '玄墨',
  appearance: 'dark',
  vars: {
    'background': '16 17 19',
    'surface': '21 25 33',
    'surface-hover': '40 43 47',
    'composer': '46 47 50',
    'sidebar': '21 25 33',
    'primary': '252 252 252',
    'primary-foreground': '16 18 22',
    'primary-hover': '255 255 255',
    'focus': '2 133 255',
    'accent': '4 184 76',
    'text-primary': '252 252 252',
    'text-secondary': '168 172 179',
    'chat-bg': '16 17 19',
    'chat-surface': '21 25 33',
    'chat-hover': '40 43 47',
    'chat-border': '42 45 52',
    'chat-border-light': '58 63 72',
    'chat-primary': '252 252 252',
    'chat-secondary': '168 172 179',
    'chat-muted': '124 130 139',
    'chat-accent': '4 184 76',
    'chat-accent-hover': '3 161 67',
    'chat-indicator': '2 133 255',
    'avatar-saturation': '0.15',
    'warning': '255 133 73',
    'danger': '255 103 100',
    'chat-code': '13 15 18',
    'graph-paper': '153 206 255',
    'graph-note': '4 184 76',
    'graph-tag': '186 142 0',
    'graph-knowledge': '173 123 249',
  },
};

const INK_LIGHT: ThemePreset = {
  id: 'ink-light',
  name: '素白',
  appearance: 'light',
  vars: {
    'background': '254 255 255',
    'surface': '247 249 252',
    'surface-hover': '236 238 241',
    'composer': '247 249 252',
    'sidebar': '247 249 252',
    'primary': '26 28 31',
    'primary-foreground': '255 255 255',
    'primary-hover': '48 48 48',
    'focus': '1 105 204',
    'accent': '0 134 53',
    'text-primary': '26 28 31',
    'text-secondary': '106 107 109',
    'chat-bg': '254 255 255',
    'chat-surface': '247 249 252',
    'chat-hover': '236 238 241',
    'chat-border': '230 232 235',
    'chat-border-light': '218 221 225',
    'chat-primary': '26 28 31',
    'chat-secondary': '106 107 109',
    'chat-muted': '139 142 147',
    'chat-accent': '0 134 53',
    'chat-accent-hover': '0 112 44',
    'chat-indicator': '1 105 204',
    'avatar-saturation': '0.15',
    'warning': '226 85 7',
    'danger': '186 38 35',
    'chat-code': '244 245 247',
    'graph-paper': '0 79 153',
    'graph-note': '0 134 53',
    'graph-tag': '125 63 9',
    'graph-knowledge': '126 20 208',
  },
};

export const THEME_PRESETS: ThemePreset[] = [DEFAULT_DARK, LIGHT, EYE_CARE, OCEAN, INK_DARK, INK_LIGHT];
export const DEFAULT_THEME_ID = DEFAULT_DARK.id;

/**
 * Semantic override keys (used by AppSettings.theme_overrides and the
 * set_app_theme tool) mapped to the concrete CSS variables they drive.
 * One key can feed both palettes so e.g. "accent" recolors the whole app.
 */
export const THEME_SEMANTIC_VARS: Record<string, string[]> = {
  accent: ['chat-accent', 'accent'],
  accent_hover: ['chat-accent-hover'],
  background: ['chat-bg', 'background'],
  surface: ['chat-surface', 'surface'],
  hover: ['chat-hover', 'surface-hover'],
  border: ['chat-border', 'chat-border-light'],
  text: ['chat-primary', 'text-primary'],
  text_secondary: ['chat-secondary', 'text-secondary'],
  muted: ['chat-muted'],
  primary_brand: ['primary'],
  warning: ['warning'],
  danger: ['danger'],
  code_bg: ['chat-code'],
};

export type ThemeOverrides = Record<string, string>;

const LS_KEY = 'siku-theme';

/** Last native window theme pushed to Tauri. Kept module-local so hover
 *  previews and repeated applyTheme calls don't churn the window appearance. */
let lastNativeTheme: 'light' | 'dark' | null = null;

function syncNativeTheme(theme: 'light' | 'dark'): void {
  if (lastNativeTheme === theme) return;
  lastNativeTheme = theme;
  if (!isTauri()) return;
  // WKWebView/AppKit popups (native <select> is being retired, but dialogs
  // still use AppKit menus) follow the window appearance, not CSS variables.
  void import('@tauri-apps/api/window')
    .then(({ getCurrentWindow }) => getCurrentWindow().setTheme(theme))
    .catch(() => {
      // Linux WebKitGTK may not implement window theming; CSS color-scheme
      // remains the fallback there.
      lastNativeTheme = null;
    });
}

export function hexToRgbTriplet(hex: string): string | null {
  const m = /^#?([0-9a-fA-F]{6})$/.exec(hex.trim());
  if (!m) return null;
  const n = parseInt(m[1], 16);
  return `${(n >> 16) & 255} ${(n >> 8) & 255} ${n & 255}`;
}

export function getPreset(id: string | null | undefined): ThemePreset {
  return THEME_PRESETS.find((p) => p.id === id) ?? DEFAULT_DARK;
}

/** Every variable any preset or override can set — used to undo the previous
 *  theme fully: an inline var left over from the last preset would otherwise
 *  survive a switch (e.g. light's --prose-code sticking on dark). */
const KNOWN_THEME_VARS: string[] = (() => {
  const set = new Set<string>();
  for (const preset of THEME_PRESETS) {
    for (const key of Object.keys(preset.vars)) set.add(key);
  }
  for (const vars of Object.values(THEME_SEMANTIC_VARS)) {
    for (const v of vars) set.add(v);
  }
  return [...set];
})();

/** Apply preset + overrides to the live document. */
export function applyTheme(presetId: string | null | undefined, overrides?: ThemeOverrides | null): void {
  const preset = getPreset(presetId);
  const root = document.documentElement;
  const nativeTheme = preset.appearance;
  // Keep native selects/scrollbars in the same light/dark mode as the app.
  root.style.colorScheme = nativeTheme;
  syncNativeTheme(nativeTheme);
  const next = new Set<string>();
  for (const [name, value] of Object.entries(preset.vars)) {
    root.style.setProperty(`--${name}`, value);
    next.add(name);
  }
  for (const [key, hex] of Object.entries(overrides ?? {})) {
    const triplet = hexToRgbTriplet(hex);
    if (!triplet) continue;
    for (const varName of THEME_SEMANTIC_VARS[key] ?? []) {
      root.style.setProperty(`--${varName}`, triplet);
      next.add(varName);
    }
  }
  for (const name of KNOWN_THEME_VARS) {
    if (!next.has(name)) root.style.removeProperty(`--${name}`);
  }
}

function cacheTheme(presetId: string | null | undefined, overrides?: ThemeOverrides | null): void {
  try {
    localStorage.setItem(LS_KEY, JSON.stringify({ preset: presetId ?? null, overrides: overrides ?? null }));
  } catch { /* private mode etc. — theming just won't survive restart */ }
}

/** Persist the theme choice and let the settings-changed event re-apply it. */
export async function saveTheme(presetId: string | null, overrides: ThemeOverrides | null): Promise<void> {
  cacheTheme(presetId, overrides);
  applyTheme(presetId, overrides);
  if (!isTauri()) return;
  const settings = await settingsAppGet();
  await settingsAppSave({ ...settings, theme_preset: presetId, theme_overrides: overrides });
}

let initialized = false;

/**
 * Apply the cached theme synchronously, then (in Tauri) load the persisted
 * theme and follow future changes. Call once before the first render.
 */
export function initTheme(): void {
  if (initialized) return;
  initialized = true;

  let cached: { preset: string | null; overrides: ThemeOverrides | null } | null = null;
  try {
    cached = JSON.parse(localStorage.getItem(LS_KEY) ?? 'null');
  } catch { /* ignore corrupt cache */ }
  applyTheme(cached?.preset, cached?.overrides);

  if (!isTauri()) return;
  const refresh = () => {
    settingsAppGet()
      .then((s) => {
        cacheTheme(s.theme_preset, s.theme_overrides);
        applyTheme(s.theme_preset, s.theme_overrides);
      })
      .catch(() => { /* backend not ready yet — cached theme stays */ });
  };
  refresh();
  void listen('app:settings_changed', refresh);
}
