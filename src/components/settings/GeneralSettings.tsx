import { Select } from '@/components/ui/Select';
import { useState, useEffect, useCallback } from 'react';
import { Loader2, Cat, Check, Home, Camera, Compass } from 'lucide-react';
import { listen } from '@/lib/events';
import { settingsAppGet, settingsAppSave, screenshotHotkeySync } from '@/lib/tauri';
import { useTabStore } from '@/stores/tabStore';

const HOME_OPTIONS = [
  { value: '/library', label: '图书馆' },
  { value: '/chat', label: '对话' },
  { value: '/notes', label: '笔记' },
  { value: '/knowledge', label: '知识库' },
  { value: '/research', label: '科研追踪' },
  { value: '/graph', label: '知识图谱' },
  { value: '/bookmarks', label: '书签' },
  { value: '/timeline', label: '时间轴' },
  { value: '/files', label: '文件列表' },
  { value: '/settings', label: '设置' },
];

export function GeneralSettings() {
  const [showPet, setShowPet] = useState<boolean>(true);
  const [globalShot, setGlobalShot] = useState<boolean>(true);
  const [globalShotSaving, setGlobalShotSaving] = useState(false);
  const [homepage, setHomepage] = useState<string>('/library');
  const [homepageSaving, setHomepageSaving] = useState(false);
  const [homepageSaved, setHomepageSaved] = useState(false);
  const [loading, setLoading] = useState(true);
  const [petSaving, setPetSaving] = useState(false);
  const [petSaved, setPetSaved] = useState(false);

  const loadSettings = useCallback(() => {
    settingsAppGet()
      .then((settings) => {
        setShowPet(settings.show_pet ?? true);
        setGlobalShot(settings.global_screenshot_hotkey ?? true);
        setHomepage(settings.homepage || '/library');
      })
      .catch((err) => console.error('Failed to load general settings:', err))
      .finally(() => setLoading(false));
  }, []);

  useEffect(() => {
    loadSettings();
  }, [loadSettings]);

  // Keep the pet toggle in sync when it is changed from another webview (e.g. the pet ball's context menu).
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    const setup = async () => {
      unlisten = await listen('app:settings_changed', () => {
        settingsAppGet()
          .then((settings) => {
            setShowPet(settings.show_pet ?? true);
            setHomepage(settings.homepage || '/library');
          })
          .catch((err) => console.error('Failed to refresh settings:', err));
      });
    };
    setup();
    return () => unlisten?.();
  }, []);

  const saveGlobalShot = async (next: boolean) => {
    setGlobalShotSaving(true);
    try {
      const current = await settingsAppGet();
      await settingsAppSave({ ...current, global_screenshot_hotkey: next });
      // Apply (register/unregister) immediately.
      await screenshotHotkeySync();
    } catch (err) {
      console.error('Failed to save global hotkey setting:', err);
    } finally {
      setGlobalShotSaving(false);
    }
  };

  const savePetVisibility = async (next: boolean) => {    setPetSaving(true);
    try {
      const current = await settingsAppGet();
      await settingsAppSave({ ...current, show_pet: next });
      setPetSaved(true);
      window.setTimeout(() => setPetSaved(false), 2000);
    } catch (err) {
      console.error('Failed to save pet visibility:', err);
    } finally {
      setPetSaving(false);
    }
  };

  const saveHomepage = async (next: string) => {
    setHomepageSaving(true);
    try {
      const current = await settingsAppGet();
      await settingsAppSave({ ...current, homepage: next });
      useTabStore.getState().setHomeTab(next);
      setHomepageSaved(true);
      window.setTimeout(() => setHomepageSaved(false), 2000);
    } catch (err) {
      console.error('Failed to save homepage:', err);
    } finally {
      setHomepageSaving(false);
    }
  };

  return (
    <div className="space-y-6">
      <h2 className="text-lg font-semibold text-text-primary">通用设置</h2>

      {/* Homepage */}
      <div className="space-y-3">
        <div className="flex items-center gap-2 text-sm text-text-primary">
          <Home size={16} className="text-primary" />
          <span>启动页</span>
        </div>
        <p className="text-xs text-text-secondary">打开应用或点击首页时默认进入的页面。</p>
        {loading ? (
          <div className="flex items-center gap-2 text-sm text-text-secondary">
            <Loader2 size={14} className="animate-spin" />加载中...
          </div>
        ) : (
          <div className="flex items-center gap-3 px-4 py-3.5 bg-surface border border-surface-hover rounded-xl">
            <Select
              value={homepage}
              onChange={(e) => {
                const next = e.target.value;
                setHomepage(next);
                saveHomepage(next);
              }}
              disabled={homepageSaving}
              className="flex-1 min-w-0 px-3 py-2 bg-background border border-surface-hover rounded-lg text-xs text-text-primary focus:outline-none focus:border-focus disabled:opacity-50"
            >
              {HOME_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </Select>
            {homepageSaved && !homepageSaving && (
              <span className="flex items-center gap-1 text-xs text-success shrink-0">
                <Check size={12} /> 已保存
              </span>
            )}
          </div>
        )}
      </div>

      {/* Re-open onboarding */}
      <div className="space-y-3">
        <div className="flex items-center gap-2 text-sm text-text-primary">
          <Compass size={16} className="text-primary" />
          <span>新手引导</span>
        </div>
        <div className="flex items-center gap-3 px-4 py-3.5 bg-surface border border-surface-hover rounded-xl">
          <p className="flex-1 min-w-0 text-xs text-text-secondary">
            首次打开时的配置向导（模型、文献导入、笔记）。中途跳过的会在下次启动时再次出现。
          </p>
          <button
            onClick={async () => {
              try {
                const { emit } = await import('@tauri-apps/api/event');
                await emit('app:show-onboarding');
              } catch { /* outside Tauri */ }
            }}
            className="flex items-center gap-1.5 px-3 py-2 bg-background border border-surface-hover rounded-lg text-xs text-text-secondary hover:bg-surface-hover transition-colors shrink-0"
          >
            重新打开
          </button>
        </div>
      </div>

      {/* Pet visibility */}
      <div className="space-y-3">
        <div className="flex items-center gap-2 text-sm text-text-primary">
          <Cat size={16} className="text-primary" />
          <span>桌面宠物</span>
        </div>
        <div
          className={`flex items-center gap-4 px-4 py-3.5 bg-surface border rounded-xl transition-colors ${
            showPet ? 'border-primary/30' : 'border-surface-hover'
          }`}
        >
          {/* Pet ball preview */}
          <div
            data-pet-ball-preview
            className={`w-11 h-11 rounded-full bg-gradient-to-br from-chat-indicator to-primary flex items-center justify-center shadow-lg shrink-0 transition-opacity ${
              showPet ? 'opacity-100' : 'opacity-40'
            }`}
          >
            <div className="relative w-6 h-6">
              <div className="absolute top-1 left-0 w-2 h-2 rounded-full bg-background" />
              <div className="absolute top-1 right-0 w-2 h-2 rounded-full bg-background" />
              <div className="absolute bottom-0.5 left-1/2 -translate-x-1/2 w-3 h-1.5 rounded-b-full bg-background/80" />
            </div>
          </div>

          <div className="flex-1 min-w-0">
            <div className="text-sm font-medium text-text-primary">显示桌面宠物</div>
            <p className="text-xs text-text-secondary mt-0.5">
              关闭后桌面上的宠物球将被隐藏，可通过重新打开此开关恢复显示。
            </p>
          </div>

          <div className="flex items-center gap-2 shrink-0">
            {petSaving ? (
              <Loader2 size={14} className="animate-spin text-text-secondary" />
            ) : petSaved ? (
              <span className="flex items-center gap-1 text-[10px] text-success">
                <Check size={12} /> 已保存
              </span>
            ) : null}
            {/* Switch (matches the pet settings page) */}
            <button
              role="switch"
              aria-checked={showPet}
              disabled={petSaving}
              onClick={() => {
                const next = !showPet;
                setShowPet(next);
                savePetVisibility(next);
              }}
              className={`w-9 h-5 rounded-full transition-colors shrink-0 disabled:opacity-50 ${
                showPet ? 'bg-primary' : 'bg-surface-hover'
              }`}
            >
              <span
                className={`block w-4 h-4 rounded-full ${showPet ? 'bg-primary-foreground' : 'bg-white'} shadow transition-transform ${
                  showPet ? 'translate-x-[18px]' : 'translate-x-0.5'
                }`}
              />
            </button>
          </div>
        </div>
      </div>

      {/* Global screenshot hotkey */}
      <div className="space-y-3">
        <div className="flex items-center gap-2 text-sm text-text-primary">
          <Camera size={16} className="text-primary" />
          <span>全局截图快捷键</span>
        </div>
        <div
          className={`flex items-center gap-4 px-4 py-3.5 bg-surface border rounded-xl transition-colors ${
            globalShot ? 'border-primary/30' : 'border-surface-hover'
          }`}
        >
          <div className="flex-1 min-w-0">
            <div className="text-sm font-medium text-text-primary">
              Ctrl+Shift+S 系统级截图
            </div>
            <p className="text-xs text-text-secondary mt-0.5">
              开启后即使应用最小化也能唤起截图，截完自动附加到当前对话输入框。若与其他软件冲突可关闭。
            </p>
          </div>
          <div className="flex items-center gap-2 shrink-0">
            {globalShotSaving && <Loader2 size={14} className="animate-spin text-text-secondary" />}
            <button
              role="switch"
              aria-checked={globalShot}
              disabled={globalShotSaving}
              onClick={() => {
                const next = !globalShot;
                setGlobalShot(next);
                saveGlobalShot(next);
              }}
              className={`w-9 h-5 rounded-full transition-colors shrink-0 disabled:opacity-50 ${
                globalShot ? 'bg-primary' : 'bg-surface-hover'
              }`}
            >
              <span
                className={`block w-4 h-4 rounded-full ${globalShot ? 'bg-primary-foreground' : 'bg-white'} shadow transition-transform ${
                  globalShot ? 'translate-x-[18px]' : 'translate-x-0.5'
                }`}
              />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
