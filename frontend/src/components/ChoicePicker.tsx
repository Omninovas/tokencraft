import { useId } from "react";
import { Select, type SelectOption } from "@/components/ui";
import { cn } from "@/lib/cn";

/** A labelled choice whose rows can carry an icon, a second line and a trailing note. */
export function ChoicePicker({ label, options, value, onChange, compact = false, placeholder }: {
  label: string;
  options: readonly SelectOption[];
  value: string;
  onChange: (value: string) => void;
  /** Hides the visible label and keeps the field one line tall. */
  compact?: boolean;
  placeholder?: string;
}) {
  const labelId = useId();
  const known = options.some((option) => option.value === value);
  if (!known && !placeholder && !options.length) return null;
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <span className={compact ? "sr-only" : "text-sm font-[650]"} id={labelId}>{label}</span>
      {/* Without a placeholder an unknown value shows the first choice, as before. */}
      <Select aria-labelledby={labelId} options={options} value={known || placeholder ? value : options[0]?.value}
        onValueChange={onChange} placeholder={placeholder} className={cn(!compact && "min-h-12 py-1.5")} />
    </div>
  );
}
