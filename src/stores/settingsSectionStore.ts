import { create } from 'zustand';

/** Last selected settings section; survives settings page remounts. */
interface SettingsSectionState {
  active: string | null;
  select: (key: string) => void;
}

export const useSettingsSectionStore = create<SettingsSectionState>((set) => ({
  active: null,
  select: (active) => set({ active }),
}));
