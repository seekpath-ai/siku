/** Normalize images at the UI entry: downscale ordinary images and split tall
 * screenshots into readable tiles. The Rust request builder repeats these
 * limits as a last line of defence (and for remote/history images), but doing
 * it here keeps the persisted base64 small and the vision payload predictable.
 */

export const MAX_IMAGE_EDGE = 2048;
export const MAX_IMAGE_PARTS = 6;
const TILE_OVERLAP = 128;

export interface NormalizeImageInput {
  base64: string;
  mime: string;
  name?: string | null;
  path?: string;
}

export interface NormalizedImage {
  base64: string;
  mime: string;
  previewUrl: string;
  name: string;
  path?: string;
}

interface LoadedImage {
  image: HTMLImageElement;
  width: number;
  height: number;
}

function loadImage(src: string): Promise<LoadedImage> {
  return new Promise((resolve, reject) => {
    const image = new Image();
    image.onload = () => {
      const width = image.naturalWidth || image.width;
      const height = image.naturalHeight || image.height;
      if (!width || !height) {
        reject(new Error('image has no dimensions'));
        return;
      }
      resolve({ image, width, height });
    };
    image.onerror = () => reject(new Error('image decode failed'));
    image.src = src;
  });
}

function makeCanvas(width: number, height: number): { canvas: HTMLCanvasElement; ctx: CanvasRenderingContext2D } {
  const canvas = document.createElement('canvas');
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext('2d');
  if (!ctx) throw new Error('2d canvas unavailable');
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = 'high';
  return { canvas, ctx };
}

function encodeCanvas(canvas: HTMLCanvasElement): { base64: string; previewUrl: string } {
  const previewUrl = canvas.toDataURL('image/png');
  return { base64: previewUrl.split(',')[1] ?? '', previewUrl };
}

const SAFE_MIME = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/bmp']);

/**
 * Convert one image source into one or more model-safe attachments.
 * `maxParts` bounds how many images this source may contribute (also the
 * per-source share of the attachment UI's image limit).
 */
export async function normalizeImageAttachment(
  input: NormalizeImageInput,
  maxParts = MAX_IMAGE_PARTS,
): Promise<NormalizedImage[]> {
  const name = input.name || 'image';
  const mime = input.mime || 'image/png';
  const dataUrl = `data:${mime};base64,${input.base64}`;
  const base = {
    name,
    path: input.path,
  };

  let loaded: LoadedImage;
  try {
    loaded = await loadImage(dataUrl);
  } catch {
    // Let the provider/request sanitizer make the final call for an image the
    // WebView cannot decode.
    return [{ ...base, mime, base64: input.base64, previewUrl: dataUrl }];
  }

  const { image, width, height } = loaded;
  const safeMime = SAFE_MIME.has(mime);
  if (safeMime && width <= MAX_IMAGE_EDGE && height <= MAX_IMAGE_EDGE) {
    return [{ ...base, mime, base64: input.base64, previewUrl: dataUrl }];
  }

  // Scale width first when needed; preserve aspect ratio. Tall images are
  // then split at readable width rather than uniformly shrunk into a strip.
  let targetWidth = width;
  let targetHeight = height;
  if (targetWidth > MAX_IMAGE_EDGE) {
    const factor = MAX_IMAGE_EDGE / targetWidth;
    targetWidth = MAX_IMAGE_EDGE;
    targetHeight = Math.max(1, Math.round(targetHeight * factor));
  }

  const limitParts = Math.max(1, Math.min(maxParts, MAX_IMAGE_PARTS));
  const isTall = targetHeight > MAX_IMAGE_EDGE && targetHeight > targetWidth * 2;
  if (isTall) {
    const step = MAX_IMAGE_EDGE - TILE_OVERLAP;
    const countFor = (h: number) =>
      h <= MAX_IMAGE_EDGE
        ? 1
        : Math.max(1, Math.ceil((h - TILE_OVERLAP) / step));
    let count = countFor(targetHeight);
    if (count > limitParts) {
      const targetTotalHeight = limitParts * step + TILE_OVERLAP;
      const factor = targetTotalHeight / targetHeight;
      targetHeight = targetTotalHeight;
      targetWidth = Math.max(1, Math.round(targetWidth * factor));
      count = countFor(targetHeight);
    }

    const working = makeCanvas(targetWidth, targetHeight);
    working.ctx.drawImage(image, 0, 0, targetWidth, targetHeight);
    const out: NormalizedImage[] = [];
    for (let i = 0; i < count; i += 1) {
      const y = i * step;
      if (y >= targetHeight) break;
      const tileHeight = Math.min(MAX_IMAGE_EDGE, targetHeight - y);
      const tile = makeCanvas(targetWidth, tileHeight);
      tile.ctx.drawImage(working.canvas, 0, y, targetWidth, tileHeight, 0, 0, targetWidth, tileHeight);
      const encoded = encodeCanvas(tile.canvas);
      out.push({
        ...base,
        name: count > 1 ? `${name}#${i + 1}/${count}` : name,
        mime: 'image/png',
        base64: encoded.base64,
        previewUrl: encoded.previewUrl,
      });
    }
    if (out.length > 0) return out;
  }

  const factor = Math.min(
    1,
    MAX_IMAGE_EDGE / Math.max(targetWidth, targetHeight),
  );
  const outWidth = Math.max(1, Math.round(targetWidth * factor));
  const outHeight = Math.max(1, Math.round(targetHeight * factor));
  const canvas = makeCanvas(outWidth, outHeight);
  canvas.ctx.drawImage(image, 0, 0, outWidth, outHeight);
  const encoded = encodeCanvas(canvas.canvas);
  return [{
    ...base,
    mime: 'image/png',
    base64: encoded.base64,
    previewUrl: encoded.previewUrl,
  }];
}
