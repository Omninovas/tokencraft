import { createContext, useContext, useEffect, useState, type ReactNode } from "react";

type Mode = "light" | "dark";

/**
 * Per-surface theming. Each surface (marketing, dashboard, playground, …) wraps
 * its tree in <ThemeProvider surface="…"> and gets an independent light/dark
 * choice, persisted per surface. The wrapper toggles the `.dark` class locally,
 * so Tailwind `dark:` variants + the CSS token vars flip only within that surface
 * — this mirrors bt's "day/night option for each part of the website".
 */
const ThemeCtx = createContext<{ mode: Mode; toggle: () => void; set: (m: Mode) => void }>({
  mode: "light",
  toggle: () => {},
  set: () => {},
});

function initialMode(surface: string, defaultMode?: Mode): Mode {
  try {
    const stored = localStorage.getItem(`theme:${surface}`);
    if (stored === "light" || stored === "dark") return stored;
  } catch {
    // A browser can disable storage while the rest of the console still works.
  }
  return defaultMode ?? (window.matchMedia?.("(prefers-color-scheme: dark)").matches ? "dark" : "light");
}

export function ThemeProvider({
  surface,
  defaultMode,
  children,
}: {
  surface: string;
  defaultMode?: Mode;
  children: ReactNode;
}) {
  const [mode, setMode] = useState<Mode>(() => initialMode(surface, defaultMode));

  useEffect(() => {
    // Popups render at the end of the page, outside this wrapper, so the page root carries the theme too.
    document.documentElement.classList.toggle("dark", mode === "dark");
    try {
      localStorage.setItem(`theme:${surface}`, mode);
    } catch {
      // The selected theme remains active for the current page.
    }
  }, [surface, mode]);

  const set = (m: Mode) => setMode(m);
  const toggle = () => setMode((m) => (m === "dark" ? "light" : "dark"));

  return (
    <ThemeCtx.Provider value={{ mode, toggle, set }}>
      <div className={mode === "dark" ? "dark" : ""}>{children}</div>
    </ThemeCtx.Provider>
  );
}

export const useTheme = () => useContext(ThemeCtx);
