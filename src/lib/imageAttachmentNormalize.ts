/** Normalize images at the UI entry.
 *
 * One logical image attachment stays one attachment. Ordinary images are
 * downscaled to a safe edge; tall screenshots keep their vertical resolution
 * (bounded by the maximum model tile budget) so the chat UI can show one long
 * image and the Rust request builder can derive vision tiles only when it
 * talks to the model. This keeps the UI, history and remote-image paths
 * consistent instead of persisting six separate "duplicate" attachments.
 */

export const MAX_IMAGE_EDGE = 2048;
/** 6 vision tiles of 2048px with 128px overlap. */
const MAX_TALL_IMAGE_HEIGHT = 11648;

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

export async function normalizeImageAttachment(input: NormalizeImageInput): Promise<NormalizedImage> {
  const name = input.name || 'image';
  const mime = input.mime || 'image/png';
  const dataUrl = `data:${mime};base64,${input.base64}`;
  const base = { name, path: input.path };

  let loaded: LoadedImage;
  try {
    loaded = await loadImage(dataUrl);
  } catch {
    return { ...base, mime, base64: input.base64, previewUrl: dataUrl };
  }

  const { image, width, height } = loaded;
  const safeMime = SAFE_MIME.has(mime);
  const isTall = height > width * 2 && height > MAX_IMAGE_EDGE;

  let targetWidth = width;
  let targetHeight = height;
  if (isTall) {
    // Preserve the long-image shape; only bound width and the height needed
    // by the request builder's maximum tile count.
    if (targetWidth > MAX_IMAGE_EDGE) {
      const factor = MAX_IMAGE_EDGE / targetWidth;
      targetWidth = MAX_IMAGE_EDGE;
      targetHeight = Math.max(1, Math.round(targetHeight * factor));
    }
    if (targetHeight > MAX_TALL_IMAGE_HEIGHT) {
      const factor = MAX_TALL_IMAGE_HEIGHT / targetHeight;
      targetHeight = MAX_TALL_IMAGE_HEIGHT;
      targetWidth = Math.max(1, Math.round(targetWidth * factor));
    }
  } else {
    const factor = Math.min(1, MAX_IMAGE_EDGE / Math.max(targetWidth, targetHeight));
    targetWidth = Math.max(1, Math.round(targetWidth * factor));
    targetHeight = Math.max(1, Math.round(targetHeight * factor));
  }

  if (safeMime && targetWidth === width && targetHeight === height) {
    return { ...base, mime, base64: input.base64, previewUrl: dataUrl };
  }

  const canvas = makeCanvas(targetWidth, targetHeight);
  canvas.ctx.drawImage(image, 0, 0, targetWidth, targetHeight);
  const encoded = encodeCanvas(canvas.canvas);
  return {
    ...base,
    mime: 'image/png',
    base64: encoded.base64,
    previewUrl: encoded.previewUrl,
  };
}
