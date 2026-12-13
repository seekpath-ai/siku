import {
  Children,
  Fragment,
  isValidElement,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type ReactNode,
} from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown } from 'lucide-react';

export interface SelectOption {
  value: string;
  label: string;
  disabled?: boolean;
}

interface SelectProps
  extends Omit<ButtonHTMLAttributes<HTMLButtonElement>, 'value' | 'onChange' | 'children'> {
  value: string | number;
  /** Same shape as a native select event so existing handlers keep working. */
  onChange: (event: { target: { value: string } }) => void;
  children: ReactNode;
}

function textOf(node: ReactNode): string {
  if (node === null || node === undefined || typeof node === 'boolean') return '';
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(textOf).join('');
  if (isValidElement(node)) return textOf((node.props as { children?: ReactNode }).children);
  return '';
}

function collectOptions(node: ReactNode, out: SelectOption[]): void {
  Children.forEach(node, (child) => {
    if (!isValidElement(child)) return;
    const props = child.props as {
      value?: string | number;
      disabled?: boolean;
      children?: ReactNode;
    };
    if (child.type === 'option') {
      const label = textOf(props.children);
      out.push({
        value: props.value !== undefined ? String(props.value) : label,
        label,
        disabled: !!props.disabled,
      });
      return;
    }
    // `optgroup` and fragments are transparent: the custom menu is flat.
    if (child.type === Fragment || child.type === 'optgroup') {
      collectOptions(props.children, out);
    }
  });
}

/**
 * App-styled replacement for the native <Select>.
 *
 * Native select popups are GTK/AppKit widgets: their background follows the
 * OS theme and cannot reliably be styled from CSS, which is why they showed
 * up white in an otherwise dark Linux/macOS window. This component keeps the
 * familiar `<option>` API (so call sites stay readable) but renders the menu
 * in a portal with the app's own theme-aware classes.
 */
export function Select({ value, onChange, children, className = '', disabled, title, ...rest }: SelectProps) {
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(-1);
  const [rect, setRect] = useState<{ left: number; top: number; width: number } | null>(null);
  const listId = useId();
  const options = useMemo(() => {
    const out: SelectOption[] = [];
    collectOptions(children, out);
    return out;
  }, [children]);
  const valueKey = String(value);
  const selected = options.find((o) => o.value === valueKey);
  const selectedIndex = options.findIndex((o) => o.value === valueKey);

  const position = () => {
    const el = triggerRef.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    const width = Math.max(r.width, 180);
    const maxLeft = Math.max(8, window.innerWidth - width - 8);
    setRect({
      left: Math.min(Math.max(8, r.left), maxLeft),
      top: r.bottom + 4,
      width: Math.min(width, window.innerWidth - 16),
    });
  };

  useLayoutEffect(() => {
    if (!open) return;
    position();
    setActive(selectedIndex >= 0 ? selectedIndex : options.findIndex((o) => !o.disabled));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, options.length]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (triggerRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        setOpen(false);
        triggerRef.current?.focus();
      }
    };
    const onViewport = () => {
      position();
    };
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('keydown', onKey, true);
    window.addEventListener('resize', onViewport);
    window.addEventListener('scroll', onViewport, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('keydown', onKey, true);
      window.removeEventListener('resize', onViewport);
      window.removeEventListener('scroll', onViewport, true);
    };
  }, [open]);

  const choose = (option: SelectOption) => {
    if (option.disabled) return;
    onChange({ target: { value: option.value } });
    setOpen(false);
    triggerRef.current?.focus();
  };

  const move = (delta: 1 | -1) => {
    if (!options.length) return;
    let next = active;
    for (let n = 0; n < options.length; n++) {
      next = (next + delta + options.length) % options.length;
      if (!options[next].disabled) {
        setActive(next);
        return;
      }
    }
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>) => {
    if (disabled) return;
    if (!open && (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === 'Enter' || e.key === ' ')) {
      e.preventDefault();
      setOpen(true);
      return;
    }
    if (!open) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      move(e.key === 'ArrowDown' ? 1 : -1);
    } else if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      if (active >= 0) choose(options[active]);
    } else if (e.key === 'Tab') {
      setOpen(false);
    }
  };

  return (
    <>
      <button
        {...rest}
        ref={triggerRef}
        type="button"
        disabled={disabled}
        title={title}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listId : undefined}
        className={`${className} relative flex items-center justify-between gap-2 text-left disabled:cursor-not-allowed disabled:opacity-50`}
        onClick={() => !disabled && setOpen((v) => !v)}
        onKeyDown={onKeyDown}
      >
        <span className="truncate">{selected?.label ?? (valueKey || '请选择')}</span>
        <ChevronDown size={13} className={`shrink-0 text-text-secondary transition-transform ${open ? 'rotate-180' : ''}`} />
      </button>
      {open && rect && createPortal(
        <div
          ref={menuRef}
          id={listId}
          role="listbox"
          tabIndex={-1}
          aria-activedescendant={active >= 0 ? `${listId}-${active}` : undefined}
          className="fixed z-[1200] max-h-72 overflow-y-auto rounded-lg border border-surface-hover bg-surface py-1 text-sm text-text-primary shadow-2xl"
          style={{ left: rect.left, top: rect.top, width: rect.width }}
        >
          {options.map((option, index) => (
            <button
              key={`${option.value}-${index}`}
              id={`${listId}-${index}`}
              type="button"
              role="option"
              aria-selected={option.value === valueKey}
              disabled={option.disabled}
              onMouseEnter={() => !option.disabled && setActive(index)}
              onClick={() => choose(option)}
              className={`flex w-full items-center gap-2 px-3 py-1.5 text-left ${
                index === active ? 'bg-surface-hover' : ''
              } ${option.value === valueKey ? 'text-primary' : ''} ${
                option.disabled ? 'cursor-not-allowed opacity-40' : 'hover:bg-surface-hover'
              }`}
            >
              <span className="min-w-0 flex-1 truncate">{option.label}</span>
              {option.value === valueKey && <Check size={13} className="shrink-0" />}
            </button>
          ))}
          {options.length === 0 && (
            <div className="px-3 py-2 text-xs text-text-secondary">无可选项</div>
          )}
        </div>,
        document.body,
      )}
    </>
  );
}
