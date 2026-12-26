import { create } from 'zustand';
import { listen } from '@/lib/events';

/** Progress for downloading the latest encrypted cloud snapshot on this device. */
export interface E2eeRestoreProgress {
  phase: 'preparing' | 'downloading' | 'applying' | 'done' | 'error';
  objects_done: number;
  objects_total: number;
  bytes_done: number;
  cache_hits: number;
}

interface E2eeRestoreState {
  progress: E2eeRestoreProgress | null;
  running: boolean;
}

/**
 * Global restore-task state. The Rust command runs independently of the
 * settings component; keeping the progress here means navigating away from
 * the E2EE page does not lose the task or its progress.
 */
export const useE2eeRestoreStore = create<E2eeRestoreState>(() => ({
  progress: null,
  running: false,
}));

let listenersReady = false;
let clearTimer: number | undefined;

function scheduleClear(delayMs: number) {
  if (typeof window === 'undefined') return;
  if (clearTimer !== undefined) window.clearTimeout(clearTimer);
  clearTimer = window.setTimeout(() => {
    clearTimer = undefined;
    const state = useE2eeRestoreStore.getState();
    if (state.progress && (state.progress.phase === 'done' || state.progress.phase === 'error')) {
      useE2eeRestoreStore.setState({ progress: null, running: false });
    }
  }, delayMs);
}

/** 安装恢复进度监听；TitleBar 与 E2EE 设置页都会调用，幂等。 */
export function ensureE2eeRestoreListeners() {
  if (listenersReady) return;
  listenersReady = true;
  listen<E2eeRestoreProgress>('e2ee:restore_progress', (event) => {
    const incoming = event.payload;
    if (clearTimer !== undefined && typeof window !== 'undefined') {
      window.clearTimeout(clearTimer);
      clearTimer = undefined;
    }
    const previous = useE2eeRestoreStore.getState().progress;
    if (incoming.phase === 'error') {
      const next: E2eeRestoreProgress = {
        ...incoming,
        objects_done: previous?.objects_done ?? incoming.objects_done,
        objects_total: previous?.objects_total ?? incoming.objects_total,
        bytes_done: previous?.bytes_done ?? incoming.bytes_done,
        cache_hits: previous?.cache_hits ?? incoming.cache_hits,
        phase: 'error',
      };
      useE2eeRestoreStore.setState({ progress: next, running: false });
      scheduleClear(30_000);
      return;
    }
    if (incoming.phase === 'done') {
      useE2eeRestoreStore.setState({ progress: incoming, running: false });
      scheduleClear(5_000);
      return;
    }
    useE2eeRestoreStore.setState({ progress: incoming, running: true });
  }).catch(() => {});
}
