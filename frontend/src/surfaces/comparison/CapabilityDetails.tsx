import type { AssetRole, Dimensions, OperationCapability } from "@/lib/operation";

export const assetLabels: Record<AssetRole, string> = {
  text: "text file", source_image: "source image", mask: "mask image", first_frame: "first frame",
  last_frame: "last frame", reference_image: "reference image", reference_audio: "reference audio",
  reference_video: "reference video", document: "document",
};

function size({ width, height }: Dimensions) {
  return `${width} × ${height} px`;
}

function byteLimit(bytes: number) {
  const mib = 1024 * 1024;
  if (bytes % mib === 0) return `${bytes / mib} MiB`;
  if (bytes % 1024 === 0) return `${bytes / 1024} KiB`;
  return `${bytes.toLocaleString()} bytes`;
}

export function CapabilityDetails({ capability, compact = false }: {
  capability: OperationCapability;
  compact?: boolean;
}) {
  const assetRules = (Object.keys(capability.inputs ?? {}) as AssetRole[]).flatMap((role) => {
    const rule = capability.inputs?.[role];
    return rule ? [{ role, label: assetLabels[role] ?? role.replaceAll("_", " "), rule }] : [];
  });
  const required = assetRules.filter(({ rule }) => rule.min_count > 0).map(({ label, rule }) =>
    rule.min_count === 1 ? label : `${label} × ${rule.min_count}`);
  const optional = assetRules.filter(({ rule }) => rule.min_count === 0).map(({ label }) => label);
  const output = capability.output;
  const formats = (output.formats ?? []).map((format) => format.toUpperCase());
  const summary = [
    required.length > 0 ? `Requires ${required.join(" + ")}` : !compact ? "No required assets" : "",
    optional.length > 0 ? `Optional ${optional.join(", ")}` : "",
    formats.length > 0 ? `Outputs ${formats.join(", ")}` : "",
  ].filter(Boolean).join(" · ");
  const outputDetails: [string, readonly string[] | undefined][] = [
    ["Maximum images per request", capability.max_output_count === undefined ? undefined : [String(capability.max_output_count)]],
    ["Output dimensions", output.dimensions?.map(size)],
    ["Output quality", output.qualities],
    ["Output styles", output.styles],
    ["Features", capability.features?.map((feature) => feature.replaceAll("_", " "))],
  ];
  const listedOutputs = outputDetails.filter(([, values]) => values?.length);
  if (!assetRules.length && !listedOutputs.length) {
    return summary ? <p className="wrap-break-word">{summary}</p> : null;
  }
  return (
    <details>
      <summary className="cursor-pointer wrap-break-word rounded-sm hover:text-fg focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-brand">
        {summary || "Capability details"}
      </summary>
      <dl className="mt-2 space-y-1 border-l border-border pl-2 text-xs leading-relaxed">
        {assetRules.map(({ role, label, rule }) => {
          const count = rule.min_count === rule.max_count
            ? String(rule.max_count)
            : rule.min_count === 0 ? `Up to ${rule.max_count}` : `${rule.min_count}–${rule.max_count}`;
          const limits = [
            `${count} ${rule.max_count === 1 ? "file" : "files"}`,
            rule.media_types.join(", "),
            rule.dimensions?.map(size).join(", "),
            `Max ${byteLimit(rule.max_bytes)} per file`,
          ].filter(Boolean);
          return (
            <div key={role}>
              <dt className="inline font-medium capitalize text-fg">{label}</dt>{" "}
              <dd className="inline wrap-break-word">{limits.join(" · ")}</dd>
            </div>
          );
        })}
        {listedOutputs.map(([label, values]) => (
          <div key={label}>
            <dt className="inline font-medium text-fg">{label}</dt>{" "}
            <dd className="inline wrap-break-word">{values?.join(", ")}</dd>
          </div>
        ))}
      </dl>
    </details>
  );
}
