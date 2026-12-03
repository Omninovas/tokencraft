import { clsx, type ClassValue } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

// Teach the merger the theme's custom names, so `p-card` overrides `p-4` and `min-h-control` overrides `min-h-control-sm`.
const twMerge = extendTailwindMerge({
  extend: {
    theme: {
      spacing: [
        "gutter",
        "page",
        "title",
        "section",
        "heading",
        "list",
        "card",
        "panel",
        "control",
        "control-sm",
        "control-lg",
        "control-touch",
      ],
      shadow: ["glow", "pop"],
      ease: ["standard"],
    },
  },
});

/** Merge Tailwind classes with conflict resolution. */
export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}
