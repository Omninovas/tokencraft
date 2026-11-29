import { useEffect, useId, useRef, useState } from "react";
import { Button, Input } from "@/components/ui";
import type { ImageEditSource } from "@/surfaces/comparison/modelSubmission";

const pngSignature = [137, 80, 78, 71, 13, 10, 26, 10];
const maxSourceBytes = 2 * 1024 * 1024;

async function readSource(file: File): Promise<ImageEditSource | null> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  if (!pngSignature.every((byte, index) => byte === bytes[index])) return null;
  const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  const sha256 = Array.from(hash, (byte) => byte.toString(16).padStart(2, "0")).join("");
  let binary = "";
  for (let index = 0; index < bytes.length; index += 8192) {
    binary += String.fromCharCode(...bytes.subarray(index, index + 8192));
  }
  return { sha256, base64: btoa(binary) };
}

export function ImageEditSourceField({ onChange }: { onChange: (source: ImageEditSource | null) => void }) {
  const id = useId();
  const selection = useRef(0);
  const [fileName, setFileName] = useState("");
  const [reading, setReading] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => () => { selection.current++; }, []);

  async function choose(file?: File) {
    const version = ++selection.current;
    onChange(null);
    setFileName("");
    setReading(false);
    setError("");
    if (!file) return;
    if (file.size < pngSignature.length || file.size > maxSourceBytes) {
      setError("Choose a PNG image up to 2 MiB.");
      return;
    }
    setReading(true);
    try {
      const source = await readSource(file);
      if (version !== selection.current) return;
      if (!source) {
        setError("Choose a PNG image.");
        return;
      }
      onChange(source);
      setFileName(file.name);
    } catch {
      if (version === selection.current) setError("Could not read the source image. Try selecting it again.");
    } finally {
      if (version === selection.current) setReading(false);
    }
  }

  return (
    <div className="min-w-0 space-y-1.5">
      <label htmlFor={id} className="block text-sm font-medium">Source image</label>
      <Input id={id} type="file" accept="image/png,.png" aria-describedby={`${id}-hint`}
        className="h-auto min-h-10 py-1.5 text-xs file:mr-2 file:rounded file:border-0 file:bg-brand/10 file:px-2 file:py-1 file:font-medium file:text-brand"
        onChange={(event) => {
          const file = event.target.files?.[0];
          event.target.value = "";
          if (file) void choose(file);
        }} />
      <p id={`${id}-hint`} className="text-xs text-muted">PNG up to 2 MiB. The selected provider receives the image when you run the edit.</p>
      {reading && <p role="status" className="text-xs text-muted">Reading image…</p>}
      {error && <p role="alert" className="text-xs text-rose-600 dark:text-rose-300">{error}</p>}
      {fileName && <div className="flex flex-wrap items-center gap-x-2">
        <span className="min-w-0 break-all text-xs text-muted">{fileName}</span>
        <Button type="button" variant="ghost" size="sm" onClick={() => void choose()}>Remove image</Button>
      </div>}
    </div>
  );
}
