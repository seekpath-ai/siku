/**
 * Runtime UI theming.
 *
 * All palette colors are CSS variables holding RGB triplets (see :root in
 * index.css and tailwind.config.ts), so a theme switch is just rewriting
 * those variables — no rebuild, no reload. The choice persists in
 * AppSettings (`theme_preset` + `appearance_mode` + `theme_overrides`) and is
 * mirrored to localStorage so the next launch applies it synchronously, before React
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
  family: string;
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
  family: 'default',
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
    'success': '39 174 96',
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
  family: 'default',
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
    'success': '22 163 74',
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
  family: 'eye-care',
  appearance: 'dark',
  vars: {
    'background': '30 38 32',
    'surface': '38 47 40',
    'surface-hover': '47 58 50',
    'composer': '30 38 32',
    'sidebar': '30 38 32',
    'primary-foreground': '15 23 18',
    'primary-hover': '110 231 165',
    'focus': '74 222 128',
    'primary': '74 222 128',
    'success': '74 222 128',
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
  family: 'ocean',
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
    'success': '34 197 94',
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

const EYE_CARE_LIGHT: ThemePreset = {
  id: 'eye-care-light',
  name: '护眼绿（浅色）',
  family: 'eye-care',
  appearance: 'light',
  vars: {
    'background': '242 248 243',
    'surface': '255 255 255',
    'surface-hover': '222 235 225',
    'composer': '255 255 255',
    'sidebar': '230 241 233',
    'primary': '21 128 61',
    'primary-foreground': '255 255 255',
    'primary-hover': '22 101 52',
    'focus': '21 128 61',
    'success': '22 163 74',
    'text-primary': '23 33 26',
    'text-secondary': '95 111 98',
    'chat-bg': '242 248 243',
    'chat-surface': '255 255 255',
    'chat-hover': '226 237 228',
    'chat-border': '211 224 213',
    'chat-border-light': '191 208 194',
    'chat-primary': '23 33 26',
    'chat-secondary': '95 111 98',
    'chat-muted': '127 141 130',
    'chat-indicator': '21 128 61',
    'avatar-saturation': '1',
    'warning': '180 83 9',
    'danger': '185 28 28',
    'chat-code': '244 248 244',
    'prose-code': '190 24 93',
    'graph-paper': '37 99 235',
    'graph-note': '21 128 61',
    'graph-tag': '161 98 7',
    'graph-knowledge': '126 34 206',
  },
};

const OCEAN_LIGHT: ThemePreset = {
  id: 'ocean-light',
  name: '深蓝（浅色）',
  family: 'ocean',
  appearance: 'light',
  vars: {
    'background': '243 248 255',
    'surface': '255 255 255',
    'surface-hover': '219 232 247',
    'composer': '255 255 255',
    'sidebar': '231 241 252',
    'primary': '37 99 235',
    'primary-foreground': '255 255 255',
    'primary-hover': '29 78 216',
    'focus': '2 133 255',
    'success': '34 197 94',
    'text-primary': '15 23 42',
    'text-secondary': '100 116 139',
    'chat-bg': '243 248 255',
    'chat-surface': '255 255 255',
    'chat-hover': '223 235 249',
    'chat-border': '208 222 239',
    'chat-border-light': '185 203 224',
    'chat-primary': '15 23 42',
    'chat-secondary': '100 116 139',
    'chat-muted': '148 163 184',
    'chat-indicator': '37 99 235',
    'avatar-saturation': '1',
    'warning': '217 119 6',
    'danger': '220 38 38',
    'chat-code': '241 245 249',
    'prose-code': '190 24 93',
    'graph-paper': '37 99 235',
    'graph-note': '22 163 74',
    'graph-tag': '161 98 7',
    'graph-knowledge': '126 34 206',
  },
};

/** Cool blue-gray light/dark pair: blue-black surfaces, inverted actions, blue focus. */
const INK_DARK: ThemePreset = {
  id: 'ink-dark',
  name: '玄墨',
  family: 'ink',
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
    'success': '4 184 76',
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
  family: 'ink',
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
    'success': '0 134 53',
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

export const THEME_PRESETS: ThemePreset[] = [
  DEFAULT_DARK,
  LIGHT,
  EYE_CARE,
  EYE_CARE_LIGHT,
  OCEAN,
  OCEAN_LIGHT,
  INK_DARK,
  INK_LIGHT,
];
export const DEFAULT_THEME_ID = DEFAULT_DARK.id;
export const DEFAULT_FAMILY_ID = 'default';

export interface ThemeFamily {
  id: string;
  name: string;
  dark: string;
  light: string;
}

/** Logical theme families. The full palettes live in THEME_PRESETS above. */
export const THEME_FAMILIES: ThemeFamily[] = [
  { id: 'default', name: '默认', dark: 'default-dark', light: 'light' },
  { id: 'eye-care', name: '护眼绿', dark: 'eye-care', light: 'eye-care-light' },
  { id: 'ocean', name: '深蓝', dark: 'ocean', light: 'ocean-light' },
  { id: 'ink', name: '墨白', dark: 'ink-dark', light: 'ink-light' },
];

export type AppearanceMode = 'system' | 'light' | 'dark';
export type ThemeAppearance = 'light' | 'dark';

export type ThemeOverrides = Record<string, string>;

/**
 * Semantic override keys (used by AppSettings.theme_overrides and the
 * set_app_theme tool) mapped to concrete CSS variables. `primary_brand`
 * is the user-facing "primary color"; hover and foreground are derived when
 * they are not supplied explicitly. Success/warning/danger are semantic
 * colors, not brand/accent colors.
 */
export const THEME_SEMANTIC_VARS: Record<string, string[]> = {
  success: ['success'],
  background: ['chat-bg', 'background'],
  surface: ['chat-surface', 'surface'],
  hover: ['chat-hover', 'surface-hover'],
  border: ['chat-border', 'chat-border-light'],
  text: ['chat-primary', 'text-primary'],
  text_secondary: ['chat-secondary', 'text-secondary'],
  muted: ['chat-muted'],
  primary_brand: ['primary'],
  primary_hover: ['primary-hover'],
  primary_foreground: ['primary-foreground'],
  warning: ['warning'],
  danger: ['danger'],
  code_bg: ['chat-code'],
};

const LS_KEY = 'siku-theme';

/** Last native window theme pushed to Tauri. Kept module-local so hover
 *  previews and repeated applyTheme calls don't churn the window appearance. */
let lastNativeTheme: ThemeAppearance | null = null;

function syncNativeTheme(theme: ThemeAppearance): void {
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

type RGB = [number, number, number];

function hexToRgb(hex: string): RGB | null {
  const m = /^#?([0-9a-fA-F]{6})$/.exec(hex.trim());
  if (!m) return null;
  const n = parseInt(m[1], 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}

export function hexToRgbTriplet(hex: string): string | null {
  const rgb = hexToRgb(hex);
  return rgb ? rgb.join(' ') : null;
}

export function rgbTripletToHex(triplet: string): string | null {
  const m = /^(\d{1,3})\s+(\d{1,3})\s+(\d{1,3})$/.exec(triplet.trim());
  if (!m) return null;
  return `#${m.slice(1).map((v) => Math.max(0, Math.min(255, Number(v))).toString(16).padStart(2, '0')).join('')}`;
}

function srgbToLinear(c: number): number {
  const v = c / 255;
  return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
}

function luminance(rgb: RGB): number {
  return 0.2126 * srgbToLinear(rgb[0]) + 0.7152 * srgbToLinear(rgb[1]) + 0.0722 * srgbToLinear(rgb[2]);
}

function contrastRatio(a: RGB, b: RGB): number {
  const hi = Math.max(luminance(a), luminance(b));
  const lo = Math.min(luminance(a), luminance(b));
  return (hi + 0.05) / (lo + 0.05);
}

function mixRgb(a: RGB, b: RGB, t: number): RGB {
  return [
    Math.round(a[0] + (b[0] - a[0]) * t),
    Math.round(a[1] + (b[1] - a[1]) * t),
    Math.round(a[2] + (b[2] - a[2]) * t),
  ];
}

function rgbToHex(rgb: RGB): string {
  return `#${rgb.map((v) => v.toString(16).padStart(2, '0')).join('')}`;
}

/** Pick the foreground with the better contrast against a custom primary. */
function derivePrimaryForeground(hex: string): string | null {
  const rgb = hexToRgb(hex);
  if (!rgb) return null;
  const light = contrastRatio(rgb, [255, 255, 255]);
  const dark = contrastRatio(rgb, [11, 13, 16]);
  return light >= dark ? '#ffffff' : '#0b0d10';
}

/** Derive a hover companion that stays visible on the current appearance. */
function derivePrimaryHover(hex: string, appearance: ThemeAppearance): string | null {
  const rgb = hexToRgb(hex);
  if (!rgb) return null;
  const lum = luminance(rgb);
  if (appearance === 'dark') {
    return rgbToHex(mixRgb(rgb, lum > 0.82 ? [0, 0, 0] : [255, 255, 255], 0.12));
  }
  return rgbToHex(mixRgb(rgb, lum < 0.1 ? [255, 255, 255] : [0, 0, 0], 0.12));
}

export function systemAppearance(): ThemeAppearance {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }
  return 'dark';
}

export function getPreset(id: string | null | undefined): ThemePreset {
  return THEME_PRESETS.find((p) => p.id === id) ?? DEFAULT_DARK;
}

export function getFamilyForPreset(presetId: string | null | undefined): ThemeFamily {
  const direct = THEME_FAMILIES.find((f) => f.id === presetId);
  if (direct) return direct;
  const preset = getPreset(presetId);
  return THEME_FAMILIES.find((f) => f.id === preset.family) ?? THEME_FAMILIES[0];
}

/** Effective appearance shown in settings when older settings have no mode. */
export function getDisplayMode(
  mode: AppearanceMode | null | undefined,
  presetId: string | null | undefined,
): AppearanceMode {
  return mode ?? getPreset(presetId).appearance;
}

/**
 * Resolve a family/variant to the palette for a mode. Passing null keeps the
 * supplied variant (legacy settings without appearance_mode).
 */
export function resolveThemePreset(
  id: string | null | undefined,
  mode?: AppearanceMode | null,
): ThemePreset {
  const family = THEME_FAMILIES.find((f) => f.id === id) ?? getFamilyForPreset(id);
  if (!mode) {
    const variant = THEME_PRESETS.find((p) => p.id === id);
    return variant ?? getPreset(family.dark);
  }
  const appearance = mode === 'system' ? systemAppearance() : mode;
  return getPreset(family[appearance]);
}

export function getPresetForMode(
  id: string | null | undefined,
  mode: AppearanceMode,
): ThemePreset {
  return resolveThemePreset(id, mode);
}

/**
 * Tolerate/upgrade the legacy `accent` override. The old UI described that
 * picker as the main color, so it migrates to the primary override; its old
 * hover value is retained only as an optional explicit primary hover.
 */
export function normalizeThemeOverrides(overrides?: ThemeOverrides | null): ThemeOverrides {
  const next: ThemeOverrides = { ...(overrides ?? {}) };
  const legacyAccent = next.accent;
  const legacyHover = next.accent_hover;
  if (legacyAccent && !next.primary_brand) next.primary_brand = legacyAccent;
  if (legacyAccent && legacyHover && !next.primary_hover) next.primary_hover = legacyHover;
  delete next.accent;
  delete next.accent_hover;
  return next;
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

interface LiveThemeState {
  presetId: string | null;
  overrides: ThemeOverrides;
  mode: AppearanceMode | null;
}

let liveThemeState: LiveThemeState | null = null;

/** Apply preset + overrides to the live document. */
export function applyTheme(
  presetId: string | null | undefined,
  overrides?: ThemeOverrides | null,
  mode?: AppearanceMode | null,
): void {
  const normalized = normalizeThemeOverrides(overrides);
  const preset = resolveThemePreset(presetId, mode);
  const root = document.documentElement;
  const nativeTheme = preset.appearance;
  // Keep native selects/scrollbars in the same light/dark mode as the app.
  root.style.colorScheme = nativeTheme;
  syncNativeTheme(nativeTheme);
  const next = new Set<string>();
  const setVar = (name: string, value: string) => {
    root.style.setProperty(`--${name}`, value);
    next.add(name);
  };
  for (const [name, value] of Object.entries(preset.vars)) setVar(name, value);
  for (const [key, hex] of Object.entries(normalized)) {
    const triplet = hexToRgbTriplet(hex);
    if (!triplet) continue;
    for (const varName of THEME_SEMANTIC_VARS[key] ?? []) setVar(varName, triplet);
  }
  // A user-selected primary gets consistent hover/foreground companions.
  if (normalized.primary_brand) {
    if (!normalized.primary_foreground) {
      const foreground = derivePrimaryForeground(normalized.primary_brand);
      if (foreground) {
        const triplet = hexToRgbTriplet(foreground);
        if (triplet) setVar('primary-foreground', triplet);
      }
    }
    if (!normalized.primary_hover) {
      const hover = derivePrimaryHover(normalized.primary_brand, nativeTheme);
      if (hover) {
        const triplet = hexToRgbTriplet(hover);
        if (triplet) setVar('primary-hover', triplet);
      }
    }
  }
  for (const name of KNOWN_THEME_VARS) {
    if (!next.has(name)) root.style.removeProperty(`--${name}`);
  }
  liveThemeState = { presetId: presetId ?? null, overrides: normalized, mode: mode ?? null };
}

let systemListenerBound = false;

function bindSystemListener(): void {
  if (systemListenerBound || typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
  systemListenerBound = true;
  const media = window.matchMedia('(prefers-color-scheme: dark)');
  const onChange = () => {
    if (liveThemeState?.mode !== 'system') return;
    applyTheme(liveThemeState.presetId, liveThemeState.overrides, 'system');
  };
  if (typeof media.addEventListener === 'function') media.addEventListener('change', onChange);
  else media.addListener(onChange);
}

function cacheTheme(
  presetId: string | null | undefined,
  overrides?: ThemeOverrides | null,
  mode?: AppearanceMode | null,
): void {
  try {
    localStorage.setItem(LS_KEY, JSON.stringify({
      preset: presetId ?? null,
      overrides: normalizeThemeOverrides(overrides),
      mode: mode ?? null,
    }));
  } catch { /* private mode etc. — theming just won't survive restart */ }
}

/** Persist the theme choice and let the settings-changed event re-apply it. */
export async function saveTheme(
  presetId: string | null,
  overrides: ThemeOverrides | null,
  mode?: AppearanceMode | null,
): Promise<void> {
  const normalized = normalizeThemeOverrides(overrides);
  cacheTheme(presetId, normalized, mode);
  applyTheme(presetId, normalized, mode);
  if (!isTauri()) return;
  const settings = await settingsAppGet();
  await settingsAppSave({
    ...settings,
    theme_preset: presetId,
    theme_overrides: normalized,
    appearance_mode: mode ?? null,
  });
}

let initialized = false;

/**
 * Apply the cached theme synchronously, then (in Tauri) load the persisted
 * theme and follow future changes. Call once before the first render.
 */
export function initTheme(): void {
  if (initialized) return;
  initialized = true;
  bindSystemListener();

  let cached: {
    preset: string | null;
    overrides: ThemeOverrides | null;
    mode?: AppearanceMode | null;
  } | null = null;
  try {
    cached = JSON.parse(localStorage.getItem(LS_KEY) ?? 'null');
  } catch { /* ignore corrupt cache */ }
  const cachedOverrides = normalizeThemeOverrides(cached?.overrides);
  applyTheme(cached?.preset, cachedOverrides, cached?.mode ?? null);

  if (!isTauri()) return;
  const refresh = () => {
    settingsAppGet()
      .then((s) => {
        const presetId = s.theme_preset ?? null;
        const mode = (s.appearance_mode as AppearanceMode | null | undefined) ?? null;
        const overrides = normalizeThemeOverrides(s.theme_overrides);
        cacheTheme(presetId, overrides, mode);
        applyTheme(presetId, overrides, mode);
      })
      .catch(() => { /* backend not ready yet — cached theme stays */ });
  };
  refresh();
  void listen('app:settings_changed', refresh);
}
