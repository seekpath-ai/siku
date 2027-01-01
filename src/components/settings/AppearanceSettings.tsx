import { useEffect, useState } from 'react';
import { Check, Monitor, Moon, RotateCcw, Sun } from 'lucide-react';
import { settingsAppGet } from '@/lib/tauri';
import {
  DEFAULT_THEME_ID,
  THEME_FAMILIES,
  applyTheme,
  getFamilyForPreset,
  getPreset,
  getPresetForMode,
  normalizeThemeOverrides,
  rgbTripletToHex,
  saveTheme,
  type AppearanceMode,
  type ThemeFamily,
  type ThemeOverrides,
  type ThemePreset,
} from '@/lib/theme';

const MODE_OPTIONS: { id: AppearanceMode; label: string; icon: typeof Monitor }[] = [
  { id: 'system', label: '跟随系统', icon: Monitor },
  { id: 'light', label: '浅色', icon: Sun },
  { id: 'dark', label: '深色', icon: Moon },
];

/** A compact mock of the app: sidebar, workspace, surface, primary action and success. */
function ThemePreview({ preset }: { preset: ThemePreset }) {
  const v = preset.vars;
  return (
    <span className="flex h-10 w-16 shrink-0 overflow-hidden rounded border border-surface-hover" aria-hidden>
      <span className="h-full w-1/4" style={{ background: `rgb(${v.sidebar ?? v['chat-bg']})` }} />
      <span className="flex h-full flex-1 flex-col">
        <span className="flex flex-1 flex-col justify-center gap-1 px-1.5" style={{ background: `rgb(${v['chat-bg']})` }}>
          <span className="block h-1.5 w-2/3 rounded-sm" style={{ background: `rgb(${v['chat-surface']})` }} />
          <span className="block h-1.5 w-1/2 rounded-sm" style={{ background: `rgb(${v['chat-hover']})` }} />
        </span>
        <span className="flex items-center gap-1 px-1.5 py-1" style={{ background: `rgb(${v.surface})` }}>
          <span className="h-1.5 w-4 rounded-sm" style={{ background: `rgb(${v.primary})` }} />
          <span className="h-1.5 w-1.5 rounded-full" style={{ background: `rgb(${v.success})` }} />
        </span>
      </span>
    </span>
  );
}

/** Settings page section: appearance mode, theme family and primary color. */
export function AppearanceSettings() {
  const [presetId, setPresetId] = useState<string>(DEFAULT_THEME_ID);
  const [overrides, setOverrides] = useState<ThemeOverrides>({});
  const [mode, setMode] = useState<AppearanceMode>('dark');
  const [systemDark, setSystemDark] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(prefers-color-scheme: dark)').matches
      : false,
  );
  const [loaded, setLoaded] = useState(false);

  useEffect(() => {
    settingsAppGet()
      .then((s) => {
        const nextPreset = s.theme_preset ?? DEFAULT_THEME_ID;
        setPresetId(nextPreset);
        setOverrides(normalizeThemeOverrides(s.theme_overrides));
        setMode(s.appearance_mode ?? getPreset(nextPreset).appearance);
      })
      .catch(() => {})
      .finally(() => setLoaded(true));
  }, []);

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const update = () => setSystemDark(media.matches);
    update();
    if (typeof media.addEventListener === 'function') media.addEventListener('change', update);
    else media.addListener(update);
    return () => {
      if (typeof media.removeEventListener === 'function') media.removeEventListener('change', update);
      else media.removeListener(update);
    };
  }, []);

  const activeFamily = getFamilyForPreset(presetId);
  const activeVariant = getPresetForMode(activeFamily.id, mode);
  const currentPrimary = overrides.primary_brand ?? rgbTripletToHex(activeVariant.vars.primary) ?? '#2b9bff';

  const persist = (nextPreset: string, nextOverrides: ThemeOverrides, nextMode: AppearanceMode) => {
    setPresetId(nextPreset);
    setOverrides(nextOverrides);
    setMode(nextMode);
    void saveTheme(nextPreset, nextOverrides, nextMode);
  };

  const selectMode = (nextMode: AppearanceMode) => {
    const variant = getPresetForMode(activeFamily.id, nextMode);
    persist(variant.id, overrides, nextMode);
  };

  const selectFamily = (family: ThemeFamily) => {
    const variant = getPresetForMode(family.id, mode);
    persist(variant.id, overrides, mode);
  };

  const setPrimary = (hex: string) => {
    const next: ThemeOverrides = { ...overrides, primary_brand: hex };
    delete next.primary_hover;
    delete next.primary_foreground;
    persist(activeVariant.id, next, mode);
  };

  const clearPrimary = () => {
    const next = { ...overrides };
    delete next.primary_brand;
    delete next.primary_hover;
    delete next.primary_foreground;
    persist(activeVariant.id, next, mode);
  };

  const resetAll = () => {
    const variant = getPresetForMode('default', mode);
    persist(variant.id, {}, mode);
  };

  if (!loaded) return null;
  const isDefault = activeFamily.id === 'default' && Object.keys(overrides).length === 0;
  const effectiveDark = mode === 'dark' || (mode === 'system' && systemDark);

  return (
    <div className="space-y-8">
      <section>
        <h2 className="text-base font-medium text-text-primary mb-1">外观模式</h2>
        <p className="text-[12px] text-text-secondary mb-3">
          跟随系统会随操作系统的浅色/深色设置自动切换，无需重启。
        </p>
        <div className="inline-flex rounded-lg border border-surface-hover bg-surface p-1">
          {MODE_OPTIONS.map((option) => {
            const Icon = option.icon;
            const selected = mode === option.id;
            return (
              <button
                key={option.id}
                onClick={() => selectMode(option.id)}
                className={`flex items-center gap-1.5 rounded-md px-3 py-1.5 text-[12px] transition-colors ${
                  selected ? 'bg-primary/15 text-primary' : 'text-text-secondary hover:bg-surface-hover hover:text-text-primary'
                }`}
              >
                <Icon size={13} />
                {option.label}
              </button>
            );
          })}
        </div>
      </section>

      <section>
        <h2 className="text-base font-medium text-text-primary mb-1">主题</h2>
        <p className="text-[12px] text-text-secondary mb-4">
          每个主题族提供深色和浅色两套配色；当前{effectiveDark ? '深色' : '浅色'}变体。
        </p>
        <div className="grid grid-cols-2 gap-3">
          {THEME_FAMILIES.map((family) => {
            const variant = getPresetForMode(family.id, mode);
            const selected = family.id === activeFamily.id;
            return (
              <button
                key={family.id}
                onClick={() => selectFamily(family)}
                onMouseEnter={() => applyTheme(variant.id, overrides, mode)}
                onMouseLeave={() => applyTheme(presetId, overrides, mode)}
                className={`flex items-center gap-3 rounded-lg border p-3 text-left transition-colors ${
                  selected
                    ? 'border-primary bg-surface'
                    : 'border-surface-hover bg-surface hover:border-text-secondary'
                }`}
              >
                <ThemePreview preset={variant} />
                <span className="min-w-0 flex-1">
                  <span className="block truncate text-[13px] text-text-primary">{family.name}</span>
                  <span className="block truncate text-[11px] text-text-secondary">{variant.name}</span>
                </span>
                {selected && <Check size={14} className="shrink-0 text-primary" />}
              </button>
            );
          })}
        </div>
      </section>

      <section>
        <h2 className="text-base font-medium text-text-primary mb-1">主色</h2>
        <p className="text-[12px] text-text-secondary mb-3">
          作用于主按钮、选中态、开关和链接；悬停色与文字颜色会自动计算。
        </p>
        <div className="flex items-center gap-3">
          <input
            type="color"
            value={currentPrimary}
            onChange={(e) => setPrimary(e.target.value)}
            className="h-8 w-12 cursor-pointer rounded border border-surface-hover bg-surface p-0.5"
          />
          <span className="text-[12px] text-text-secondary">
            {overrides.primary_brand ? overrides.primary_brand.toUpperCase() : '跟随主题'}
          </span>
          {overrides.primary_brand && (
            <button
              onClick={clearPrimary}
              className="text-[12px] text-text-secondary hover:text-text-primary"
            >
              恢复主题主色
            </button>
          )}
        </div>
      </section>

      <section>
        <button
          onClick={resetAll}
          disabled={isDefault}
          className="flex items-center gap-2 rounded-lg border border-surface-hover bg-surface px-3 py-2 text-[13px] text-text-secondary transition-colors hover:text-text-primary disabled:opacity-40"
        >
          <RotateCcw size={14} />
          恢复默认主题
        </button>
      </section>
    </div>
  );
}
