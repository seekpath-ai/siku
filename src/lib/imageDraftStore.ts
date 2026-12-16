/** Per-conversation staging draft storage for image attachments.
 *
 * localStorage is fine for text drafts, but normalized screenshots can be
 * several MB and will exceed its quota. IndexedDB keeps the draft alive when
 * the chat view unmounts on a feature/window switch without making the text
 * draft path heavier.
 */

const DB_NAME = 'siku-image-drafts';
const STORE_NAME = 'drafts';
const DB_VERSION = 1;

export interface StoredDraftImage {
  kind: 'image';
  id: string;
  name: string;
  mime: string;
  base64: string;
  path?: string;
}

function openDraftDb(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    if (typeof indexedDB === 'undefined') {
      reject(new Error('indexedDB unavailable'));
      return;
    }
    const request = indexedDB.open(DB_NAME, DB_VERSION);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(STORE_NAME)) {
        db.createObjectStore(STORE_NAME);
      }
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error ?? new Error('indexedDB open failed'));
  });
}

let writeChain: Promise<void> = Promise.resolve();

function requestResult<T>(request: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error ?? new Error('indexedDB request failed'));
  });
}

export async function loadImageDraft(key: string): Promise<StoredDraftImage[]> {
  try {
    // A remount can begin loading immediately after an unmount save was
    // queued; wait for earlier writes so the just-attached image is not read
    // from a stale snapshot.
    await writeChain;
    const db = await openDraftDb();
    try {
      const store = db.transaction(STORE_NAME, 'readonly').objectStore(STORE_NAME);
      const value = await requestResult(store.get(key));
      if (!Array.isArray(value)) return [];
      return value.filter((item): item is StoredDraftImage =>
        !!item &&
        item.kind === 'image' &&
        typeof item.id === 'string' &&
        typeof item.name === 'string' &&
        typeof item.mime === 'string' &&
        typeof item.base64 === 'string' &&
        item.base64.length > 0,
      );
    } finally {
      db.close();
    }
  } catch {
    return [];
  }
}

async function writeImageDraft(key: string, images: StoredDraftImage[]): Promise<void> {
  const db = await openDraftDb();
  try {
    const tx = db.transaction(STORE_NAME, 'readwrite');
    const store = tx.objectStore(STORE_NAME);
    if (images.length === 0) store.delete(key);
    else store.put(images, key);
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onerror = () => reject(tx.error ?? new Error('indexedDB write failed'));
      tx.onabort = () => reject(tx.error ?? new Error('indexedDB write aborted'));
    });
  } finally {
    db.close();
  }
}

export async function saveImageDraft(key: string, images: StoredDraftImage[]): Promise<void> {
  // Serialize writes: add/remove/clear can fire several saves in quick
  // succession, and IndexedDB transactions across separate opens are not
  // guaranteed to commit in call order.
  const next = writeChain.then(
    () => writeImageDraft(key, images).catch(() => {}),
    () => writeImageDraft(key, images).catch(() => {}),
  );
  writeChain = next;
  return next;
}

export async function clearImageDraft(key: string): Promise<void> {
  await saveImageDraft(key, []);
}
