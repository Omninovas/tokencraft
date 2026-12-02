/// <reference types="vite/client" />

declare const __TOKENCRAFT_SOURCE_REVISION__: string | null;

interface ImportMetaEnv {
  /** Explicit gateway URL or "/" for a same-origin API proxy. */
  readonly VITE_API_BASE_URL?: string;
  readonly VITE_TOKENCRAFT_PACKAGED?: "true";
  readonly VITE_TOKENCRAFT_STATIC_PREVIEW?: "true";
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
