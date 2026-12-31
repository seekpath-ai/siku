import { useEffect } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { EyeOff } from 'lucide-react';
import { settingsAppGet, settingsAppSave } from '@/lib/tauri';
import { placeAtPoint, placeNearBall } from './overlayPlacement';
import './pet-window.css';

/** The pet ball's right-click menu as its OWN ephemeral window. The ball
 *  window never resizes: a resized transparent window keeps swallowing mouse
 *  events over its enlarged invisible area (clicks right of the ball opened
 *  the panel), and the old in-window "click outside" listener could never
 *  fire for clicks on the desktop — leaving the oversized hit region stuck.
 *  This window closes on blur, which is exactly how a context menu should
 *  behave. */
export function PetMenuWindow() {
  // Anchor at the right-click cursor when coordinates were passed in the URL
  // when coordinates were supplied; otherwise fall back to the ball. Then show focused
  // (needed for blur/Esc semantics).
  useEffect(() => {
    (async () => {
      const self = getCurrentWindow();
      const params = new URLSearchParams(window.location.search);
      const px = Number(params.get('x'));
      const py = Number(params.get('y'));
      if (params.get('x') !== null && Number.isFinite(px) && Number.isFinite(py)) {
        await placeAtPoint(px, py).catch(() => null);
      } else {
        await placeNearBall().catch(() => null);
      }
      await self.show();
      await self.setFocus();
    })().catch(() => {});
  }, []);

  // A context menu dies when it loses focus (click anywhere else) or on Esc.
  useEffect(() => {
    const self = getCurrentWindow();
    let unlisten: (() => void) | undefined;
    self
      .onFocusChanged(({ payload: focused }) => {
        if (!focused) self.close().catch(() => {});
      })
      .then((fn) => {
        unlisten = fn;
      })
      .catch(() => {});
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') self.close().catch(() => {});
    };
    window.addEventListener('keydown', onKey);
    return () => {
      unlisten?.();
      window.removeEventListener('keydown', onKey);
    };
  }, []);

  const handleHide = async () => {
    try {
      const current = await settingsAppGet();
      // settings_app_save broadcasts app:settings_changed; the main window
      // reacts by closing the ball window.
      await settingsAppSave({ ...current, show_pet: false });
    } catch (err) {
      console.error('Failed to update pet setting:', err);
    }
    getCurrentWindow().close().catch(() => {});
  };

  return (
    <div className="p-1">
      <div className="min-w-[140px] py-1 bg-surface border border-surface-hover rounded-lg shadow-xl">
        <button
          onClick={handleHide}
          className="w-full flex items-center gap-2 px-3 py-2 text-xs text-text-primary hover:bg-surface-hover transition-colors"
        >
          <EyeOff size={13} className="text-text-secondary" />
          隐藏宠物球
        </button>
      </div>
    </div>
  );
}
