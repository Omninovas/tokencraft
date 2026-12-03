import { useEffect, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { ArrowUpRight, Box, ChevronDown, Clapperboard, FileText, Image, Images } from "lucide-react";
import { ChoicePicker } from "@/components/ChoicePicker";
import { ModelIcon } from "@/components/ModelArt";
import { Card, Checkbox, Container, Popover, ToggleChips, selectTrigger } from "@/components/ui";
import { cn } from "@/lib/cn";
import { MODALITY_LABEL, type Model, type Modality } from "@/lib/catalog";
import {
  comparisonExamples, comparisonModalities, comparisonModelsFor, defaultComparisonModels,
  modelComparisonUrl, selectedComparisonModels,
  suggestedExample, type ComparisonExample,
} from "@/lib/model-comparison";
import { loadPublishedResults, resultForPrompt, type PublishedResults } from "@/lib/model-examples";

const modalityIcons = { image: Image, video: Clapperboard, "3d": Box, world: Box, chat: FileText };
const modalityLabels: Record<Modality, string> = { ...MODALITY_LABEL, "3d": "3D", world: "World", chat: "Text" };

export default function CompareModelsPage() {
  const [params, setParams] = useSearchParams();
  const selection = params.get("models") ?? "";
  const models = useMemo(() => {
    const selected = selectedComparisonModels(selection.split(","));
    return selected.length ? selected : defaultComparisonModels("image");
  }, [selection]);
  const modality = models[0].modality;
  const examples = useMemo(() => comparisonExamples(modality), [modality]);
  const requestedExample = params.get("example");
  const fallback = suggestedExample(models);
  const example = examples.find(({ id }) => id === requestedExample)
    ?? examples.find(({ id }) => id === fallback?.id) ?? examples[0];
  const choices = comparisonModelsFor(modality);
  const ExampleIcon = modalityIcons[modality];

  useEffect(() => {
    const title = document.title;
    document.title = "Compare models · TokenCraft";
    return () => { document.title = title; };
  }, []);

  function changeSelection(next: readonly Model[], nextExample?: ComparisonExample) {
    const search = modelComparisonUrl(next, nextExample).split("?")[1] ?? "";
    setParams(new URLSearchParams(search));
  }

  function toggleModel(model: Model) {
    const selected = models.some(({ slug }) => slug === model.slug);
    const next = selected ? models.filter(({ slug }) => slug !== model.slug) : [...models, model];
    if (!next.length || next.length > 3) return;
    changeSelection(next, example);
  }

  return (
    <Container className="space-y-6 pb-14 pt-7 sm:pt-10">
      <header className="space-y-2 border-b border-border pb-5">
        <h1 className="font-display text-4xl font-extrabold tracking-tighter sm:text-5xl">Compare models</h1>
        <p className="text-sm text-muted sm:text-base">Compare recorded outputs from the same input across models.</p>
      </header>

      <ToggleChips label="Comparison modality" value={modality} onValueChange={(item) => changeSelection(defaultComparisonModels(item))}
        items={comparisonModalities.map((item) => {
          const Icon = modalityIcons[item];
          return { value: item, label: <><Icon className="h-4 w-4" aria-hidden /> {modalityLabels[item]}</> };
        })} />

      <Card className="grid gap-4 p-4 sm:grid-cols-[minmax(0,1fr)_minmax(11rem,0.65fr)] sm:p-5">
        <ChoicePicker key={modality} label="Example" value={example.id}
          onChange={(id) => changeSelection(models, examples.find((item) => item.id === id))}
          options={examples.map(({ id, name, theme }) => ({
            value: id, label: name,
            icon: <span className="grid h-9 w-9 shrink-0 place-items-center rounded-lg border border-brand/15 bg-brand/10 text-brand" aria-hidden>
              <ExampleIcon className="h-4 w-4" />
            </span>,
            detail: <span className="rounded bg-brand/10 px-1.5 text-[11px] font-medium text-brand">{theme}</span>,
          }))} />
        <div className="min-w-0 space-y-1.5">
          <span className="block text-sm font-medium" id="compare-model-picker-label">Models</span>
          <Popover label="Choose up to three models" trigger={
            <button type="button" aria-labelledby="compare-model-picker-label compare-selection-count" className={cn(selectTrigger, "min-h-12")}>
              <span id="compare-selection-count" className="flex-1">{models.length} selected</span>
              <ChevronDown className="h-4 w-4 shrink-0 text-faint" aria-hidden />
            </button>
          }>
            <fieldset aria-label="Choose up to three models" className="grid max-h-80 gap-0.5 overflow-y-auto">
              {choices.map((model) => {
                const selected = models.some(({ slug }) => slug === model.slug);
                return <label key={model.slug} className="flex min-h-control cursor-pointer items-center gap-2 px-2 py-1.5 text-sm hover:bg-hover has-data-checked:bg-brand/10 has-data-disabled:cursor-default has-data-disabled:opacity-60">
                  <Checkbox checked={selected} disabled={selected ? models.length === 1 : models.length === 3} onCheckedChange={() => toggleModel(model)} />
                  <ModelIcon model={model} className="h-7 w-7" />
                  <span className="min-w-0 wrap-break-word">{model.name}</span>
                </label>;
              })}
            </fieldset>
          </Popover>
        </div>
      </Card>

      <section aria-labelledby="compare-input-title">
        <Card className="space-y-3 p-4 sm:p-5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h2 id="compare-input-title" className="text-base font-semibold">Shared input</h2>
            <span className="text-xs text-muted">{example.summary}</span>
          </div>
          <p className="rounded-lg bg-surface2/65 p-3.5 text-sm leading-6 sm:p-4">{example.prompt}</p>
          <p className="text-sm text-muted"><span className="font-semibold text-fg">What to look for</span> · {example.criteria}</p>
        </Card>
      </section>

      <ComparisonResults modelList={models} example={example} />
    </Container>
  );
}

type Records = { key: string; results: ReadonlyMap<string, PublishedResults | undefined> };

function ComparisonResults({ modelList, example }: { modelList: Model[]; example: ComparisonExample }) {
  const [records, setRecords] = useState<Records>();
  const key = `${example.id}/${modelList.map(({ slug }) => slug).join(",")}`;

  useEffect(() => {
    const suite = example.suite;
    if (!suite) return;
    const controller = new AbortController();
    Promise.all(modelList.map(async ({ slug }) => {
      const result = await loadPublishedResults(suite, slug, controller.signal).catch(() => undefined);
      return [slug, result] as const;
    })).then((results) => {
      if (!controller.signal.aborted) setRecords({ key, results: new Map(results) });
    });
    return () => controller.abort();
  }, [example, key, modelList]);

  const published = records?.key === key ? records.results : undefined;

  return (
    <section className="space-y-3" aria-labelledby="compare-results-title">
      <h2 id="compare-results-title" className="font-display text-xl font-bold">Model outputs</h2>
      <div className={`grid items-start gap-4 ${modelList.length > 1 ? "sm:grid-cols-2" : ""} ${modelList.length === 3 ? "lg:grid-cols-3" : ""}`}>
        {modelList.map((model) => {
          const asset = example.suite
            ? resultForPrompt(example.suite, example, model.slug, published?.get(model.slug))?.artifact
            : undefined;
          return <ModelResult key={model.slug} model={model} asset={asset}
            pending={!asset && Boolean(example.suite && !published)} />;
        })}
      </div>
    </section>
  );
}

function ModelResult({ model, asset, pending }: { model: Model; asset?: string; pending: boolean }) {
  return (
    <Card className="min-w-0 overflow-hidden">
      <div className="flex items-center gap-3 px-4 py-3.5">
        <ModelIcon model={model} />
        <div className="min-w-0 flex-1">
          <h3 className="font-semibold leading-tight">
            <Link className="hover:text-brand hover:underline" to={`/models/${model.slug}`}>{model.name}</Link>
          </h3>
          <p className="mt-0.5 truncate text-xs text-muted">{model.provider}</p>
        </div>
        <ArrowUpRight className="h-4 w-4 shrink-0 text-muted" aria-hidden />
      </div>
      {asset ? <OutputAsset key={asset} model={model} asset={asset} /> : <UnavailableOutput pending={pending} />}
    </Card>
  );
}

function UnavailableOutput({ pending, failed = false }: { pending?: boolean; failed?: boolean }) {
  return <div className="flex min-h-52 items-center justify-center gap-2 border-y border-border bg-surface2/50 p-4 text-center text-sm text-muted" role={pending ? "status" : undefined}>
    <Images className="h-4 w-4 shrink-0" aria-hidden />
    {pending ? "Checking for a recorded output…" : failed ? "Recorded output could not load." : "No recorded output for this example"}
  </div>;
}

function OutputAsset({ model, asset }: { model: Model; asset: string }) {
  const [failed, setFailed] = useState(false);
  if (failed) return <UnavailableOutput failed />;
  if (model.modality === "image") {
    return (
      <a className="flex aspect-square w-full items-center justify-center overflow-hidden border-y border-border bg-bg" href={asset} target="_blank" rel="noreferrer">
        <img className="h-full w-full object-contain" src={asset} loading="lazy" decoding="async" referrerPolicy="no-referrer"
          alt={`Recorded output from ${model.name}`} onError={() => setFailed(true)} />
      </a>
    );
  }
  if (model.modality === "video") return <video className="aspect-video w-full bg-black" src={asset} controls playsInline preload="metadata"
    aria-label={`Recorded output from ${model.name}`} onError={() => setFailed(true)} />;
  return (
    <div className="grid min-h-52 place-items-center border-y border-border bg-surface2/50 p-4">
      <a className="inline-flex items-center gap-2 rounded-lg border border-border bg-surface px-3 py-2 text-sm font-semibold hover:border-brand" href={asset}
        download>Download recorded output <ArrowUpRight className="h-4 w-4" aria-hidden /></a>
    </div>
  );
}
