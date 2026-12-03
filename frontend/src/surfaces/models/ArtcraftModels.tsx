import { useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { Container, Input, Select } from "@/components/ui";

const inventoryUrl = "/catalog/artcraft-models.json";
const kinds = { image: "Image", video: "Video", audio: "Audio", mesh: "3D mesh", splat: "Splat" };
const suppliers: Record<string, string> = { fal: "fal", kinovi_web: "Kinovi", xai: "xAI", world_labs: "World Labs" };
const usd = new Intl.NumberFormat("en-US", {
  style: "currency", currency: "USD", minimumFractionDigits: 2, maximumFractionDigits: 6,
});

type Estimate = {
  usd_cents_per_request?: number;
  status?: string;
  request: Record<string, string | number>;
};

type Inventory = {
  observed_at: string;
  models: {
    id: string;
    name: string;
    kind: keyof typeof kinds;
    supplier: { provider: string; source_url: string; rates: { usd_nanos: number; unit: string; terms?: string }[] };
    artcraft_estimates: Estimate[];
  }[];
};

function estimateLabel(estimate?: Estimate) {
  if (estimate?.status === "free_on_artcraft") return "Free";
  if (estimate?.usd_cents_per_request === undefined) return "Unavailable";
  return usd.format(estimate.usd_cents_per_request / 100);
}

function presetLabel(estimate?: Estimate) {
  const { duration_seconds, resolution, aspect_ratio, quality } = estimate?.request ?? {};
  return [typeof duration_seconds === "number" && `${duration_seconds}s`, resolution, aspect_ratio, quality]
    .filter(Boolean).join(" · ").replaceAll("_", " ");
}

export default function ArtcraftModels() {
  const [inventory, setInventory] = useState<Inventory>();
  const [failed, setFailed] = useState(false);
  const [query, setQuery] = useState("");
  const [kind, setKind] = useState("all");

  useEffect(() => {
    const controller = new AbortController();
    fetch(inventoryUrl, { signal: controller.signal })
      .then((response) => {
        if (!response.ok) throw new Error("ArtCraft inventory unavailable");
        return response.json() as Promise<Inventory>;
      })
      .then(setInventory)
      .catch(() => { if (!controller.signal.aborted) setFailed(true); });
    return () => controller.abort();
  }, []);

  const models = inventory?.models.filter((model) => (
    (kind === "all" || kind === model.kind) &&
    [model.name, model.id, suppliers[model.supplier.provider]].join(" ").toLowerCase().includes(query.trim().toLowerCase())
  ));

  return (
    <Container className="py-9 sm:py-12">
      <Link className="text-sm text-brand underline" to="/models">Model catalog</Link>
      <h1 className="mt-4 font-display text-4xl font-extrabold tracking-tight">ArtCraft models and pricing</h1>
      <p className="mt-2 max-w-2xl text-sm leading-6 text-muted">
        Compare supplier list rates with the price ArtCraft estimates for one request at its default settings.
        Use Playground to see the models available for TokenCraft inference.
      </p>
      {inventory && (
        <>
          <div className="mt-6 flex flex-wrap items-center gap-3">
            <Input aria-label="Search ArtCraft models" className="w-full sm:w-80" type="search" placeholder="Search model or supplier"
              value={query} onChange={(event) => setQuery(event.target.value)} />
            <Select aria-label="Output type" value={kind} onChange={(event) => setKind(event.target.value)}>
              <option value="all">All output types</option>
              {Object.entries(kinds).map(([id, label]) => <option key={id} value={id}>{label}</option>)}
            </Select>
            <a href={inventoryUrl} className="text-sm text-brand underline">Download JSON</a>
          </div>
          <p className="mt-4 text-sm text-muted" role="status">
            {models?.length ?? 0} of {inventory.models.length} models · Prices checked{" "}
            <time dateTime={inventory.observed_at}>{new Date(inventory.observed_at).toLocaleDateString()}</time>
          </p>
          {models?.length ? (
            <div className="mt-3 overflow-x-auto rounded-xl border border-border bg-surface">
              <table className="w-full min-w-[40rem] text-left text-sm">
                <thead className="border-b border-border bg-surface2">
                  <tr>{["Model", "Output", "Supplier list price", "ArtCraft estimate"].map((heading) => (
                    <th scope="col" key={heading} className="px-4 py-3 font-semibold">{heading}</th>
                  ))}</tr>
                </thead>
                <tbody className="divide-y divide-border">
                  {models.map((model) => (
                    <tr key={model.id}>
                      <th scope="row" className="px-4 py-3 font-medium">
                        {model.name}<div className="mt-1 font-mono text-xs font-normal text-muted">{model.id}</div>
                      </th>
                      <td className="px-4 py-3">{kinds[model.kind]}</td>
                      <td className="px-4 py-3">
                        <a className="text-brand underline" href={model.supplier.source_url}>{suppliers[model.supplier.provider]}</a>
                        <div className="mt-1 text-xs text-muted">
                          {model.supplier.rates.length
                            ? `${model.supplier.rates.length > 1 ? "From " : ""}${usd.format(
                              Math.min(...model.supplier.rates.map((rate) => rate.usd_nanos)) / 1_000_000_000,
                            )} / ${model.supplier.rates[0].unit}`
                            : "Rate unavailable"}
                        </div>
                      </td>
                      <td className="px-4 py-3">
                        {estimateLabel(model.artcraft_estimates[0])}
                        <div className="mt-1 text-xs text-muted">{presetLabel(model.artcraft_estimates[0])}</div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          ) : <p className="mt-6 text-sm text-muted">No models match your filters.</p>}
        </>
      )}
      {!inventory && <p className="mt-6 text-sm text-muted" role="status">
        {failed ? "Pricing could not be loaded. Try reloading the page." : "Loading ArtCraft models…"}
      </p>}
    </Container>
  );
}
