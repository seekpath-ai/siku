import { useState } from 'react';
import { X } from 'lucide-react';
import { ImageLightbox, type LightboxSlide } from './Modal';

/** A staged (pre-send) image attachment. The thumbnail opens a lightbox so the
 * user can verify the image before sending; the remove control is separate. */
export function StagedImageChip({
  name,
  previewUrl,
  onRemove,
  className = '',
  gallery,
  index = 0,
}: {
  name: string;
  previewUrl: string;
  onRemove: () => void;
  className?: string;
  gallery?: readonly LightboxSlide[];
  index?: number;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <span
        className={`inline-flex items-center gap-1 px-1.5 py-1 rounded-md bg-primary/10 text-primary text-[11px] ${className}`}
        title={name}
      >
        <button
          type="button"
          onClick={() => setOpen(true)}
          className="shrink-0 cursor-zoom-in"
          title="点击查看大图"
          aria-label={`查看图片 ${name}`}
        >
          <img src={previewUrl} alt={name} className="w-6 h-6 object-cover rounded" />
        </button>
        <span className="truncate">{name}</span>
        <button
          type="button"
          onClick={onRemove}
          className="hover:text-red-400 shrink-0"
          aria-label="移除图片"
        >
          <X size={11} />
        </button>
      </span>
      {open && (
        <ImageLightbox
          src={previewUrl}
          alt={name}
          slides={gallery}
          index={index}
          onClose={() => setOpen(false)}
        />
      )}
    </>
  );
}
