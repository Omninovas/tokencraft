import { useEffect, useRef, useState } from "react";
import { Button, Input, Select } from "@/components/ui";
import type { ProjectScope } from "@/lib/gateway";
import { operationLabels, type AssetRole, type OperationAsset, type OperationCapability, type OperationKind, type OutputOptions } from "@/lib/operation";
import { comparisonApi, errorMessage } from "./api";

const labelClass = "block space-y-1.5 text-sm font-medium";

const roles: Record<AssetRole, string> = {
  text: "Text file", source_image: "Source image", mask: "Mask image", first_frame: "First frame", last_frame: "Last frame",
  reference_image: "Reference image", reference_audio: "Reference audio", reference_video: "Reference video", document: "Document",
};

export type AssetEntry = { id: string; slot: number };
export type AssetEntries = Partial<Record<AssetRole, AssetEntry[]>>;
const emptyAsset = { id: "", slot: 0 };

export function operationAssetReferences(capabilities: OperationCapability[], entries: AssetEntries): OperationAsset[] | null {
  const assets: OperationAsset[] = [];
  for (const kind of Object.keys(roles) as AssetRole[]) {
    for (const entry of entries[kind] ?? []) {
      if (!entry) continue;
      const { id: value, slot } = entry;
      const id = value.trim();
      if (!id) continue;
      if (/^asset_[0-9a-z]{26}$/.test(id)) {
        assets.push({ kind, source: { type: "upload", id } });
      } else if (/^req_[0-9a-z]{26}$/.test(id) && Number.isInteger(slot) && slot >= 0 && slot <= 7) {
        assets.push({ kind, source: { type: "artifact", request_id: id, slot } });
      } else {
        return null;
      }
    }
  }
  if (!capabilities.length) return assets.length ? null : [];
  const counts = new Map<AssetRole, number>();
  assets.forEach(({ kind }) => counts.set(kind, (counts.get(kind) ?? 0) + 1));
  return assets.length <= 16 && capabilities.some(({ inputs }) =>
    (Object.keys(roles) as AssetRole[]).every((role) => {
      const count = counts.get(role) ?? 0;
      return count >= (inputs?.[role]?.min_count ?? 0) && count <= (inputs?.[role]?.max_count ?? 0);
    })) ? assets : null;
}

function AssetField({ label, entry, types, maxBytes, sizes, required, onChange, scope, clientRef }: {
  label: string; entry: AssetEntry; types: string[]; maxBytes: number; sizes: string[]; required: boolean;
  onChange: (entry: AssetEntry) => void;
  scope: ProjectScope; clientRef?: string;
}) {
  const [status, setStatus] = useState("");
  const [failure, setFailure] = useState("");
  const controller = useRef<AbortController | null>(null);
  useEffect(() => () => controller.current?.abort(), [scope, clientRef]);

  async function upload(file: File | undefined) {
    if (!file) return;
    controller.current?.abort();
    setStatus("");
    setFailure("");
    if (!types.includes(file.type) || file.size === 0 || file.size > maxBytes) {
      setFailure(`Choose a supported file up to ${Math.round(maxBytes / 1024)} KiB.`);
      return;
    }
    const request = new AbortController();
    controller.current = request;
    setStatus("Uploading…");
    try {
      const asset = await comparisonApi.uploadAsset(scope, clientRef, file, request.signal);
      if (request.signal.aborted) return;
      onChange({ id: asset.id, slot: 0 });
      setStatus("Uploaded.");
    } catch (error) {
      if (!request.signal.aborted) {
        setStatus("");
        setFailure(errorMessage(error));
      }
    }
  }

  return <div className="space-y-2">
    <label className={labelClass}>{label}{required && <span className="ml-2 text-xs text-muted">Required</span>}
      <Input type="file" accept={types.join(",")} onChange={(event) => {
        const file = event.target.files?.[0];
        event.target.value = "";
        void upload(file);
      }} />
    </label>
    {sizes.length > 0 && <p className="text-xs text-muted">Accepted sizes {sizes.join(", ")}</p>}
    {status && <p className="text-xs text-muted" role="status">{status}</p>}
    {failure && <p className="text-sm text-rose-500" role="alert">{failure}</p>}
    <label className={labelClass}>Asset ID or prior request ID
      <Input value={entry.id} onChange={(event) => onChange({ ...entry, id: event.target.value })} placeholder="asset_… or req_…" />
    </label>
    {entry.id.startsWith("req_") && <label className={labelClass}>Artifact slot
      <Input type="number" min={0} max={7} value={entry.slot} onChange={(event) => onChange({ ...entry, slot: Number(event.target.value) })} />
    </label>}
  </div>;
}

type Props = {
  capabilities: OperationCapability[];
  kind: OperationKind;
  onKind: (kind: OperationKind) => void;
  output: OutputOptions;
  onOutput: (options: OutputOptions) => void;
  entries: AssetEntries;
  onEntry: (role: AssetRole, index: number, entry: AssetEntry) => void;
  scope?: ProjectScope;
  clientRef?: string;
};

export function MediaOperationControls({ capabilities, kind, onKind, output, onOutput, entries, onEntry, scope, clientRef }: Props) {
  const operations = Array.from(new Set(capabilities.map((capability) => capability.kind)));
  const available = capabilities.filter((capability) => capability.kind === kind);
  const formats = Array.from(new Set(available.flatMap((capability) => capability.output.formats ?? [])));
  const qualities = Array.from(new Set(available.flatMap((capability) => capability.output.qualities ?? [])));
  const styles = Array.from(new Set(available.flatMap((capability) => capability.output.styles ?? [])));
  const dimensions = new Map(available.flatMap(({ output }) => output.dimensions ?? [])
    .map((size) => [`${size.width}x${size.height}`, size]));
  const assetLimits = (Object.keys(roles) as AssetRole[]).flatMap((role) => {
    const limits = available.flatMap(({ inputs }) => inputs?.[role] ? [inputs[role]] : []);
    if (!limits.length) return [];
    return [{
      role, types: [...new Set(limits.flatMap(({ media_types }) => media_types))],
      sizes: limits.every(({ dimensions }) => dimensions?.length)
        ? [...new Set(limits.flatMap(({ dimensions }) => dimensions?.map(({ width, height }) => `${width} × ${height}`) ?? []))]
        : [],
      maxBytes: Math.max(...limits.map(({ max_bytes }) => max_bytes)),
      maxCount: Math.max(...limits.map(({ max_count }) => max_count)),
      minCount: Math.min(...available.map(({ inputs }) => inputs?.[role]?.min_count ?? 0)),
    }];
  });

  return <>
    {operations.length > 1 && <label className={labelClass}>Operation
      <Select value={kind} onChange={(event) => onKind(event.target.value as OperationKind)}>
        {operations.map((operation) => <option key={operation} value={operation}>{operationLabels[operation]}</option>)}
      </Select>
    </label>}
    {scope && assetLimits.map(({ role, types, maxBytes, sizes, minCount, maxCount }) => {
      const fields = entries[role] ?? [];
      const shown = Math.max(1, minCount, fields.length);
      return <div key={`${kind}/${role}`} className="space-y-3">
        {Array.from({ length: shown }, (_, index) =>
          <AssetField key={index} label={maxCount === 1 ? roles[role] : `${roles[role]} ${index + 1}`}
            entry={fields[index] ?? emptyAsset} types={types} maxBytes={maxBytes} sizes={sizes} required={index < minCount}
            scope={scope} clientRef={clientRef}
            onChange={(entry) => onEntry(role, index, entry)} />)}
        {shown < maxCount && <Button type="button" size="sm" variant="outline"
          onClick={() => onEntry(role, shown, emptyAsset)}>Add {roles[role].toLowerCase()}</Button>}
      </div>;
    })}
    {(formats.length || qualities.length || styles.length || dimensions.size) > 0 &&
      <details className="rounded-md border border-border p-3">
        <summary className="cursor-pointer text-sm font-medium">Output settings</summary>
        <div className="mt-3 grid gap-3 sm:grid-cols-2">
          {formats.length > 0 && <label className={labelClass}>Format
            <Select value={output.format ?? ""} onChange={(event) => onOutput({ ...output, format: (event.target.value || undefined) as OutputOptions["format"] })}>
              <option value="">Use default</option>{formats.map((format) => <option key={format} value={format}>{format.toUpperCase()}</option>)}
            </Select>
          </label>}
          {qualities.length > 0 && <label className={labelClass}>Quality
            <Select value={output.quality ?? ""} onChange={(event) => onOutput({ ...output, quality: (event.target.value || undefined) as OutputOptions["quality"] })}>
              <option value="">Use default</option>{qualities.map((quality) => <option key={quality}>{quality}</option>)}
            </Select>
          </label>}
          {dimensions.size > 0 && <label className={labelClass}>Dimensions
            <Select value={output.dimensions ? `${output.dimensions.width}x${output.dimensions.height}` : ""}
              onChange={(event) => onOutput({ ...output, dimensions: dimensions.get(event.target.value) })}>
              <option value="">Use default</option>
              {[...dimensions].map(([size, { width, height }]) => <option key={size} value={size}>{width} × {height}</option>)}
            </Select>
          </label>}
          {styles.length > 0 && <label className={labelClass}>Style
            <Select value={output.style ?? ""} onChange={(event) => onOutput({ ...output, style: event.target.value || undefined })}>
              <option value="">Use default</option>{styles.map((style) => <option key={style} value={style}>{style.replaceAll("_", " ")}</option>)}
            </Select>
          </label>}
        </div>
      </details>}
  </>;
}
