import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export interface ReaderState {
  page: number;
  zoom: number;
  /** Whether the reader was left in Markdown immersive mode. */
  readingMode?: boolean;
  panel?: 'zhisi' | 'notes' | 'compare' | null;
  compareView?: 'text' | 'layout';
  leftSidebar?: 'outline' | 'thumbnails' | null;
  panelWidth?: number;
  leftSidebarWidth?: number;
  showStructure?: boolean;
  zoomMode?: 'fit-width' | 'fit-page' | 'actual' | 'custom';
}

interface ReaderStoreState {
  /** Per-paper reader state keyed by paper id. */
  states: Record<string, ReaderState>;
  setState: (paperId: string, patch: Partial<ReaderState>) => void;
  getState: (paperId: string) => ReaderState;
}

const DEFAULT_STATE: ReaderState = { page: 1, zoom: 1, readingMode: false };

export const useReaderStore = create<ReaderStoreState>()(
  persist(
    (set, get) => ({
      states: {},

      setState: (paperId, patch) => {
        set((s) => ({
          states: {
            ...s.states,
            [paperId]: { ...(s.states[paperId] ?? DEFAULT_STATE), ...patch },
          },
        }));
      },

      getState: (paperId) => {
        return get().states[paperId] ?? DEFAULT_STATE;
      },
    }),
    {
      name: 'siku.reader',
      version: 1,
      partialize: (state) => ({ states: state.states }),
    }
  )
);
