export interface StructureOverlayRegion {
  pageIndex: number;
  type: string;
  xRatio: number;
  yRatio: number;
  widthRatio: number;
  heightRatio: number;
  visible: boolean;
  label?: string;
}

const COLORS: Record<string, string> = {
  heading: 'rgba(245, 158, 11, 0.85)',
  paragraph: 'rgba(59, 130, 246, 0.6)',
  list: 'rgba(14, 165, 233, 0.65)',
  abstract: 'rgba(16, 185, 129, 0.75)',
  caption: 'rgba(148, 163, 184, 0.7)',
  figure: 'rgba(236, 72, 153, 0.75)',
  table: 'rgba(139, 92, 246, 0.75)',
  formula: 'rgba(249, 115, 22, 0.75)',
  reference: 'rgba(100, 116, 139, 0.65)',
  metadata: 'rgba(148, 163, 184, 0.55)',
  'page-header': 'rgba(148, 163, 184, 0.45)',
  'page-footer': 'rgba(148, 163, 184, 0.45)',
};

export function createStructureOverlays(wrapper: HTMLElement, regions: StructureOverlayRegion[]): () => void {
  const groups: HTMLElement[] = [];
  const r = wrapper.getBoundingClientRect();
  for (const region of regions) {
    const color = COLORS[region.type] ?? 'rgba(148, 163, 184, 0.6)';
    const box = document.createElement('div');
    box.className = 'structure-overlay';
    box.style.cssText = `
      position: absolute;
      left: ${Math.max(0, (region.xRatio - region.widthRatio / 2) * r.width)}px;
      top: ${Math.max(0, (region.yRatio - region.heightRatio / 2) * r.height)}px;
      width: ${Math.max(4, region.widthRatio * r.width)}px;
      height: ${Math.max(4, region.heightRatio * r.height)}px;
      border: 1.5px ${region.visible ? 'solid' : 'dashed'} ${color};
      background: ${region.visible ? 'rgba(148, 163, 184, 0.05)' : 'transparent'};
      opacity: ${region.visible ? 0.95 : 0.45};
      border-radius: 3px;
      pointer-events: none;
      z-index: 1;
    `;
    box.dataset.type = region.type;
    box.title = region.type;
    const label = document.createElement('span');
    label.textContent = region.type;
    label.style.cssText = 'position:absolute;left:2px;top:1px;font:9px/1.2 monospace;color:' + color + ';opacity:.9;pointer-events:none;';
    box.appendChild(label);
    wrapper.appendChild(box);
    groups.push(box);
  }
  return () => groups.forEach((g) => g.remove());
}

export function cleanupStructureOverlays(wrapper: HTMLElement): void {
  wrapper.querySelectorAll('.structure-overlay').forEach((el) => el.remove());
}
