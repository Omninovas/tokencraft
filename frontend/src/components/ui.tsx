import { Children, isValidElement, useId, type ComponentProps, type ReactElement, type ReactNode } from "react";
import { Link } from "react-router-dom";
import { Button as BButton } from "@base-ui/react/button";
import { Checkbox as BCheckbox } from "@base-ui/react/checkbox";
import { Dialog as BDialog } from "@base-ui/react/dialog";
import { Input as BInput } from "@base-ui/react/input";
import { Menu as BMenu } from "@base-ui/react/menu";
import { Popover as BPopover } from "@base-ui/react/popover";
import { Select as BSelect } from "@base-ui/react/select";
import { Slider as BSlider } from "@base-ui/react/slider";
import { Toggle as BToggle } from "@base-ui/react/toggle";
import { ToggleGroup as BToggleGroup } from "@base-ui/react/toggle-group";
import { Check, ChevronDown, Moon, Sun, X } from "lucide-react";
import { cn } from "@/lib/cn";
import { useTheme } from "@/lib/theme";

/* ── Brand mark ── */
const RAYS = "M5 16 32 5M5 16H32M5 16 32 27";
const DIAMOND = "M15 3.5 27.5 16 15 28.5 2.5 16Z";

/** The mark: a prism that splits one beam into three. Drawn in the brand colour, so it follows the theme. */
export function LogoMark({ className }: { className?: string }) {
  const id = useId();
  return (
    <svg viewBox="0 0 32 32" aria-hidden className={cn("shrink-0 text-brand", className)}>
      <mask id={`${id}rays`}><rect width="32" height="32" fill="#fff" /><path d={RAYS} stroke="#000" strokeWidth="2" /></mask>
      <clipPath id={`${id}outside`}><path clipRule="evenodd" d={`M0 0H32V32H0Z${DIAMOND}`} /></clipPath>
      <path d={DIAMOND} fill="currentColor" mask={`url(#${id}rays)`} />
      <path d={RAYS} stroke="currentColor" strokeWidth="2" fill="none" clipPath={`url(#${id}outside)`} />
    </svg>
  );
}

export function Logo({ className, withText = true }: { className?: string; withText?: boolean }) {
  return (
    <Link to="/" aria-label="TokenCraft home" className={cn("flex items-center gap-2 font-display font-extrabold", className)}>
      <LogoMark className="h-8 w-8" />
      {withText && <span className="text-lg tracking-tight">TokenCraft</span>}
    </Link>
  );
}

/* ── Buttons ── */
export type ButtonVariant = "primary" | "secondary" | "ghost" | "outline" | "danger";
export type ButtonSize = "sm" | "md" | "lg";

// Micro-label buttons: mono, uppercase, extra bold; 32px tall, 28px small, 44px large, at least 40px on touch screens.
const buttonBase =
  "inline-flex items-center justify-center gap-1.5 min-h-control px-3 py-1 border border-transparent font-mono text-xs/[1.25] font-extrabold tracking-[0.08em] uppercase text-center whitespace-nowrap transition-colors touch:min-h-control-touch disabled:cursor-not-allowed disabled:opacity-50 [&_svg]:shrink-0";
const buttonSizes: Record<ButtonSize, string> = {
  sm: "min-h-control-sm px-2.5 py-0.5",
  md: "",
  lg: "min-h-control-lg px-5 text-[0.8125rem]",
};
// Every button but the primary inverts under the pointer, as on the other Craft sites.
const buttonVariants: Record<ButtonVariant, string> = {
  primary: "bg-brand-fill text-brand-fg hover:not-disabled:bg-brand-hover",
  secondary: "border-border bg-surface2 text-fg hover:not-disabled:border-fg hover:not-disabled:bg-fg hover:not-disabled:text-bg",
  outline: "border-line-strong bg-transparent text-fg hover:not-disabled:border-fg hover:not-disabled:bg-fg hover:not-disabled:text-bg",
  ghost: "bg-transparent text-muted hover:not-disabled:bg-hover hover:not-disabled:text-fg",
  danger: "border-border bg-surface2 text-rose-600 dark:text-rose-400 hover:not-disabled:border-rose-600 hover:not-disabled:bg-rose-600 hover:not-disabled:text-white",
};

/** The shared button classes, also for a link that looks like a button. */
export const buttonClass = ({ variant = "primary", size = "md" }: { variant?: ButtonVariant; size?: ButtonSize } = {}, className?: string) =>
  cn(buttonBase, buttonSizes[size], buttonVariants[variant], className);

type ButtonProps = Omit<ComponentProps<typeof BButton>, "className"> & { variant?: ButtonVariant; size?: ButtonSize; className?: string };

/** A button in one of the shared styles. Like a native button it submits a surrounding form unless `type` says otherwise. */
export function Button({ variant, size, className, type = "submit", ...props }: ButtonProps) {
  return <BButton type={type} className={buttonClass({ variant, size }, className)} {...props} />;
}

/** A square icon button; name it with `aria-label`. */
export const iconButton =
  "inline-grid size-control shrink-0 place-items-center border border-border bg-surface text-muted transition-colors hover:not-disabled:border-fg hover:not-disabled:bg-fg hover:not-disabled:text-bg touch:size-control-touch disabled:cursor-not-allowed disabled:opacity-50";

/** The ✕ that closes a dialog or panel. */
export function CloseButton({ onClick, className }: { onClick: () => void; className?: string }) {
  return (
    <Button type="button" variant="ghost" aria-label="Close" title="Close" className={cn("size-control px-0", className)} onClick={onClick}>
      <X className="h-4 w-4" aria-hidden />
    </Button>
  );
}

/* ── Theme toggle (per-surface) ── */
export function ThemeToggle({ className }: { className?: string }) {
  const { mode, toggle } = useTheme();
  return (
    <BButton onClick={toggle} aria-label="Toggle day / night" className={cn(iconButton, className)}>
      {mode === "dark" ? <Sun className="h-4 w-4" aria-hidden /> : <Moon className="h-4 w-4" aria-hidden />}
    </BButton>
  );
}

/* ── Choice chips ── */
// One choice in a row of choices, as a separate chip or a segment of a bar. The current one takes the brand fill.
const chipBase = "inline-flex min-h-control-sm items-center justify-center gap-1.5 px-2.5 py-0.5 font-mono text-[0.6875rem]/4 font-semibold uppercase tracking-[0.08em] whitespace-nowrap transition-colors touch:min-h-control-touch disabled:cursor-not-allowed disabled:opacity-50 [&_svg]:shrink-0";
const chipLooks = {
  chips: "border border-border bg-surface2 text-muted hover:not-disabled:border-line-strong hover:not-disabled:text-fg",
  segmented: "border border-transparent text-muted hover:not-disabled:bg-hover hover:not-disabled:text-fg",
};
const chipOn = "border-brand-fill bg-brand-fill text-brand-fg hover:not-disabled:border-brand-hover hover:not-disabled:bg-brand-hover hover:not-disabled:text-brand-fg";

/** The chip look, also for a link in a row of chips; pass whether it is the current one. */
export const chipClass = (active: boolean, className?: string, look: keyof typeof chipLooks = "chips") =>
  cn(chipBase, chipLooks[look], active && chipOn, className);

/**
 * A row of mutually exclusive choices: separate chips, or one bordered bar of segments. Arrow keys move between them,
 * and each announces whether it is pressed.
 */
export function ToggleChips<T extends string>({ items, value, onValueChange, label, look = "chips", className }: {
  items: readonly { value: T; label: ReactNode; disabled?: boolean }[];
  value: T;
  onValueChange: (value: T) => void;
  /** Names the group for assistive technology. */
  label: string;
  look?: keyof typeof chipLooks;
  className?: string;
}) {
  return (
    <BToggleGroup aria-label={label} value={[value]} onValueChange={(next) => { if (next[0]) onValueChange(next[0] as T); }}
      className={cn(look === "chips" ? "flex flex-wrap gap-1.5" : "inline-flex flex-wrap gap-0.5 border border-border bg-surface p-0.5", className)}>
      {items.map((item) => (
        <BToggle key={item.value} value={item.value} disabled={item.disabled} className={chipClass(item.value === value, undefined, look)}>
          {item.label}
        </BToggle>
      ))}
    </BToggleGroup>
  );
}

/* ── Card ── */
export function Card({ className, children }: { className?: string; children: ReactNode }) {
  return <div className={cn("border border-border bg-surface", className)}>{children}</div>;
}

/* ── Badge ── */
export function Badge({ className, children, tone = "muted" }: { className?: string; children: ReactNode; tone?: "muted" | "brand" | "green" | "amber" | "red" }) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 px-1.5 py-0.5 font-mono text-[0.6875rem]/4 font-semibold uppercase tracking-[0.08em]",
        tone === "muted" && "bg-surface2 text-muted",
        tone === "brand" && "bg-brand/12 text-brand",
        tone === "green" && "bg-emerald-500/10 text-emerald-800 dark:text-emerald-300",
        tone === "amber" && "bg-amber-500/15 text-amber-800 dark:text-amber-300",
        tone === "red" && "bg-rose-500/15 text-rose-800 dark:text-rose-300",
        className,
      )}
    >
      {children}
    </span>
  );
}

/* ── Loading ── */
/** A block standing in for content that is loading; it pulses unless motion is reduced. */
export const skeleton = "bg-active motion-safe:animate-shimmer";

/* ── Form controls ── */
// Fields share one look: a sunken well with a strong border; focus gives a brand border and a soft ring.
const field = "border border-line-strong bg-sunken text-fg transition-[background-color,border-color,box-shadow] focus-visible:field-focus aria-invalid:border-rose-500";

/** The text field look, also for a field this kit does not wrap. */
export const inputClass = `w-full min-w-0 min-h-control px-2.5 py-1.5 ${field} text-sm placeholder:text-faint placeholder:opacity-100 disabled:cursor-not-allowed disabled:opacity-50 touch:min-h-control-touch`;

export function Label({ children, hint, htmlFor }: { children: ReactNode; hint?: string; htmlFor?: string }) {
  return (
    <label htmlFor={htmlFor} className="mb-1.5 flex items-center justify-between gap-3 text-sm font-[650] text-fg">
      <span>{children}</span>
      {hint && <span className="font-normal text-muted">{hint}</span>}
    </label>
  );
}

type InputProps = Omit<ComponentProps<typeof BInput>, "className"> & { className?: string };

export function Input({ className, ...props }: InputProps) {
  return <BInput className={cn(inputClass, className)} {...props} />;
}

type TextareaProps = Omit<ComponentProps<"textarea">, "className"> & { className?: string };

/** A multi-line field with the same look and behaviour as `Input`. */
export function Textarea({ className, ...props }: TextareaProps) {
  return <BInput render={<textarea />} className={cn(inputClass, "block resize-y py-2", className)} {...(props as InputProps)} />;
}

type CheckboxProps = Omit<ComponentProps<typeof BCheckbox.Root>, "className" | "children"> & { className?: string };

/** A checkbox; put it in a `<label>` with its text so the whole label is the hit area. */
export function Checkbox({ className, ...props }: CheckboxProps) {
  return (
    // A native button, so a surrounding `<fieldset disabled>` disables it like a native checkbox.
    <BCheckbox.Root
      nativeButton
      render={<button type="button" />}
      className={cn(
        `inline-grid size-4 shrink-0 cursor-pointer place-items-center p-0 ${field} text-brand-fg data-checked:border-brand-fill data-checked:bg-brand-fill disabled:cursor-not-allowed disabled:opacity-55 data-disabled:cursor-not-allowed data-disabled:opacity-55`,
        className,
      )}
      {...props}
    >
      <BCheckbox.Indicator className="inline-flex"><Check className="h-3 w-3" strokeWidth={3} aria-hidden /></BCheckbox.Indicator>
    </BCheckbox.Root>
  );
}

/* ── Select ── */
export type SelectOption = {
  value: string;
  label: string;
  disabled?: boolean;
  /** A second line under the label. */
  detail?: ReactNode;
  /** Shown before the label, such as a model's icon. */
  icon?: ReactNode;
  /** Shown at the end of the row, such as a price. */
  trailing?: ReactNode;
};

/** The select look, also for a trigger that opens a custom picker. */
export const selectTrigger = `inline-flex w-full min-w-0 min-h-control cursor-pointer items-center justify-between gap-2 px-2.5 ${field} text-start text-sm hover:bg-hover data-popup-open:bg-hover data-disabled:cursor-not-allowed data-disabled:opacity-50 touch:min-h-control-touch`;
/** A floating panel: one step lighter than cards, with the only shadow in the system. */
export const popup =
  "max-w-[calc(100vw-1.5rem)] border border-line-strong bg-raised text-fg shadow-pop outline-0 origin-(--transform-origin) transition-[opacity,scale] duration-base data-starting-style:scale-98 data-starting-style:opacity-0 data-ending-style:scale-98 data-ending-style:opacity-0";
const listPopup = `${popup} min-w-(--anchor-width) max-h-[min(20rem,var(--available-height))] overflow-y-auto p-1 [scrollbar-width:thin]`;
// A row inverts while highlighted, like the buttons.
const listItem =
  "flex w-full min-h-control cursor-pointer select-none items-center gap-2 px-2 py-1 text-start text-sm outline-0 touch:min-h-control-touch data-highlighted:bg-fg data-highlighted:text-bg data-disabled:cursor-not-allowed data-disabled:opacity-50";

function optionText(node: ReactNode): string {
  return Children.toArray(node).map((child) => (typeof child === "string" || typeof child === "number" ? String(child) : "")).join("");
}

/** Reads `<option>` children the way a native select does: the value defaults to the text. */
function childOptions(children: ReactNode): SelectOption[] {
  return Children.toArray(children).flatMap((child) => {
    if (!isValidElement<ComponentProps<"option">>(child) || child.type !== "option") return [];
    const label = optionText(child.props.children);
    const value = child.props.value === undefined ? label : String(child.props.value);
    return [{ value, label, disabled: child.props.disabled }];
  });
}

function OptionContent({ option }: { option: SelectOption }) {
  if (!option.icon && !option.detail && !option.trailing) return <span className="min-w-0 truncate">{option.label}</span>;
  return (
    <span className="flex min-w-0 flex-1 items-center gap-2">
      {option.icon}
      <span className="min-w-0 flex-1">
        <span className="block truncate font-semibold">{option.label}</span>
        {option.detail && <span className="block truncate text-xs opacity-75">{option.detail}</span>}
      </span>
      {option.trailing}
    </span>
  );
}

type SelectProps = {
  /** The choices; or pass `<option>` children as with a native select. */
  options?: readonly SelectOption[];
  children?: ReactNode;
  value?: string;
  defaultValue?: string;
  onValueChange?: (value: string) => void;
  /** Submits the chosen value with a surrounding form, like a native select. */
  name?: string;
  required?: boolean;
  disabled?: boolean;
  /** Shown while no option matches the value. */
  placeholder?: string;
  id?: string;
  className?: string;
  "aria-label"?: string;
  "aria-labelledby"?: string;
  "aria-describedby"?: string;
  "aria-invalid"?: boolean;
};

/** A single choice from a list. Name it with a `<label htmlFor>`, a wrapping label, or `aria-label`. */
export function Select({ options, children, value, defaultValue, onValueChange, name, required, disabled, placeholder = "Select…", className, ...trigger }: SelectProps) {
  const items = options ?? childOptions(children);
  return (
    <BSelect.Root
      items={items}
      value={value}
      defaultValue={defaultValue}
      onValueChange={(next) => { if (next != null) onValueChange?.(next as string); }}
      name={name}
      required={required}
      disabled={disabled || !items.length}
    >
      <BSelect.Trigger className={cn(selectTrigger, className)} {...trigger}>
        <BSelect.Value className="flex min-w-0 flex-1 py-1">
          {(current: string | null) => {
            const option = items.find((item) => item.value === current);
            return option ? <OptionContent option={option} /> : <span className="truncate text-faint">{placeholder}</span>;
          }}
        </BSelect.Value>
        <BSelect.Icon className="inline-flex shrink-0 text-faint"><ChevronDown className="h-4 w-4" aria-hidden /></BSelect.Icon>
      </BSelect.Trigger>
      <BSelect.Portal>
        <BSelect.Positioner className="z-60 outline-0" alignItemWithTrigger={false} align="start" sideOffset={6}>
          <BSelect.Popup className={listPopup}>
            {items.map((option) => (
              <BSelect.Item key={option.value} value={option.value} label={option.label} disabled={option.disabled} className={listItem}>
                <BSelect.ItemText className="flex min-w-0 flex-1"><OptionContent option={option} /></BSelect.ItemText>
                <BSelect.ItemIndicator className="ms-auto inline-flex">
                  <Check className="h-4 w-4" aria-hidden />
                </BSelect.ItemIndicator>
              </BSelect.Item>
            ))}
          </BSelect.Popup>
        </BSelect.Positioner>
      </BSelect.Portal>
    </BSelect.Root>
  );
}

/* ── Popover ── */
/** A floating panel under its trigger for content that is not a list of choices, such as a set of checkboxes. */
export function Popover({ trigger, children, className, label, align = "start" }: {
  trigger: ReactElement;
  children: ReactNode;
  className?: string;
  /** Names the panel when it has no visible heading. */
  label?: string;
  align?: "start" | "center" | "end";
}) {
  return (
    <BPopover.Root>
      <BPopover.Trigger render={trigger} />
      <BPopover.Portal>
        <BPopover.Positioner className="z-60 outline-0" align={align} sideOffset={6}>
          <BPopover.Popup aria-label={label} className={cn(popup, "min-w-(--anchor-width) p-1", className)}>{children}</BPopover.Popup>
        </BPopover.Positioner>
      </BPopover.Portal>
    </BPopover.Root>
  );
}

/* ── Menu ── */
/** A list of actions under its trigger; arrow keys move between them and a choice closes it. */
export function Menu({ trigger, children, className, align = "end" }: {
  trigger: ReactElement;
  children: ReactNode;
  className?: string;
  align?: "start" | "center" | "end";
}) {
  return (
    <BMenu.Root>
      <BMenu.Trigger render={trigger} />
      <BMenu.Portal>
        <BMenu.Positioner className="z-60 outline-0" align={align} sideOffset={6}>
          <BMenu.Popup className={cn(popup, "min-w-48 p-1", className)}>{children}</BMenu.Popup>
        </BMenu.Positioner>
      </BMenu.Portal>
    </BMenu.Root>
  );
}

type MenuItemProps = Omit<ComponentProps<typeof BMenu.Item>, "className"> & { className?: string };

/** One action in a `Menu`; pass `render={<Link to=… />}` for a page link. */
export function MenuItem({ className, ...props }: MenuItemProps) {
  return <BMenu.Item className={cn(listItem, className)} {...props} />;
}

export function MenuSeparator() {
  return <BMenu.Separator className="my-1 border-t border-border" />;
}

/* ── Slider ── */
export function Slider({ value, min, max, step, onChange, ...thumb }: { value: number; min: number; max: number; step?: number; onChange: (v: number) => void; "aria-label"?: string }) {
  return (
    <BSlider.Root value={value} min={min} max={max} step={step ?? 1} onValueChange={(next) => onChange(next as number)} className="w-full">
      <BSlider.Control className="flex h-5 w-full touch-none items-center">
        <BSlider.Track className="h-1 w-full bg-surface2">
          <BSlider.Indicator className="bg-brand-fill" />
          <BSlider.Thumb className="size-4 border-2 border-brand-fill bg-surface outline-0 focus-visible:field-focus" {...thumb} />
        </BSlider.Track>
      </BSlider.Control>
    </BSlider.Root>
  );
}

/* ── Layout container ── */
export function Container({ className, children }: { className?: string; children: ReactNode }) {
  return <div className={cn("container-page", className)}>{children}</div>;
}

/* ── Modal ── */
/** A modal dialog: scrim, focus kept inside, Escape or a click outside to close, focus returned on close. */
export function Modal({ open, onClose, children, className, label }: {
  open: boolean;
  onClose: () => void;
  children: ReactNode;
  className?: string;
  /** Names the dialog when its content has no `DialogTitle`. */
  label?: string;
}) {
  return (
    <BDialog.Root open={open} onOpenChange={(next) => { if (!next) onClose(); }}>
      <BDialog.Portal>
        <BDialog.Backdrop className="fixed inset-0 z-50 bg-scrim transition-opacity duration-slow data-ending-style:opacity-0 data-starting-style:opacity-0" />
        <BDialog.Popup
          aria-label={label}
          className={cn(
            "fixed left-1/2 top-1/2 z-50 max-h-[calc(100dvh-2rem)] w-[calc(100vw-2rem)] max-w-sm -translate-1/2 overflow-y-auto border border-line-strong bg-surface p-6 text-fg shadow-pop outline-0 transition-[opacity,scale] duration-slow data-ending-style:scale-98 data-ending-style:opacity-0 data-starting-style:scale-98 data-starting-style:opacity-0",
            className,
          )}
        >
          {children}
        </BDialog.Popup>
      </BDialog.Portal>
    </BDialog.Root>
  );
}
export const DialogTitle = BDialog.Title;
export const DialogClose = BDialog.Close;
