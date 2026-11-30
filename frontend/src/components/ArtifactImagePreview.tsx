import { useEffect, useRef, useState } from "react";
import { API_BASE_URL } from "@/lib/api";
import { readArtifact, type ArtifactReference, type ArtifactRetryReason } from "@/lib/artifacts";

type Preview = { progress: "loading" | ArtifactRetryReason } | { source: string } | { error: string };

export function ArtifactImagePreview({ path, reference, contentType, alt }: {
  path: string; reference: ArtifactReference; contentType: string; alt: string;
}) {
  const container = useRef<HTMLDivElement>(null);
  const [preview, setPreview] = useState<Preview>({ progress: "loading" });
  const [revision, setRevision] = useState(0);
  const { byte_length, sha256 } = reference;

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    let source: string | undefined;
    const observer = new IntersectionObserver((entries) => {
      if (signal.aborted || !entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      void readArtifact(API_BASE_URL + path, signal, (reason) => {
        if (!signal.aborted) setPreview({ progress: reason ?? "loading" });
      }, { byte_length, sha256 }, contentType).then((file) => {
        if (signal.aborted) return;
        source = URL.createObjectURL(file);
        setPreview({ source });
      }).catch((cause) => {
        if (signal.aborted) return;
        const error = cause instanceof DOMException && cause.name === "TimeoutError" ? "Reading the preview timed out."
          : cause instanceof Error && !(cause instanceof TypeError) ? cause.message
          : "Could not load the preview.";
        setPreview({ error });
      });
    }, { rootMargin: "1200px 0px" });
    if (container.current) observer.observe(container.current);
    return () => {
      observer.disconnect();
      controller.abort();
      if (source) URL.revokeObjectURL(source);
    };
  }, [path, byte_length, sha256, contentType, revision]);

  return <div ref={container} className="bg-surface2">
    {"source" in preview ? <img className="max-h-80 w-full object-contain" src={preview.source} alt={alt}
      onError={() => setPreview({ error: "The image could not be displayed." })} />
      : "error" in preview ? <div className="space-y-2 p-3 text-sm">
        <p className="text-rose-600 dark:text-rose-300" role="alert">{preview.error}</p>
        <button type="button" className="font-medium text-brand hover:underline" onClick={() => {
          setPreview({ progress: "loading" });
          setRevision((value) => value + 1);
        }}>Retry preview</button>
      </div> : <p className="p-3 text-sm text-muted" role="status">
        {preview.progress === "busy" ? "Preview is busy. Retrying…"
          : preview.progress === "interrupted" ? "Connection interrupted. Retrying preview…" : "Loading preview…"}
      </p>}
  </div>;
}
