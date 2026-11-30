# TokenCraft web console

The web console connects to your TokenCraft gateway for sign-in, provider management, scoped requests, workflows, and usage. Start the gateway and its synthetic connector with the [local setup](../docs/setup.md). The console uses your gateway's configured providers and offers.

## Run locally

```sh
npm ci --ignore-scripts
npm run dev -- --host 127.0.0.1 --port 3000 --strictPort
```

Use `http://localhost:3000` with the default gateway at `http://localhost:4000`. Set `VITE_API_BASE_URL` for a different gateway. A plain `npm run build` generates a console that sends requests to its own origin. Route those requests to your gateway as described in [deployment](../docs/deployment.md#run-behind-an-https-ingress).

Build with `VITE_TOKENCRAFT_PACKAGED=true` for the native launcher. Use `VITE_TOKENCRAFT_FIXTURES=true` for the prototype screens or `VITE_TOKENCRAFT_LEGAL_DRAFTS=true` when reviewing the draft policies.

## Model page

- **URL-synced tabs** — Overview / Playground / API / Examples / Pricing / Changelog each live at a
  hash (`/models/:slug#api`), so tabs are linkable and use browser back/forward.
- **API section** — a **10-language** code switcher (cURL, JavaScript, Python, PHP, C#, Java, Go,
  Rust, Kotlin, Swift) with **theme-aware syntax highlighting** (Prism tokenizes; token colors are
  CSS variables that flip with light/dark), a copy button, the endpoint table, and a
  **Built-for-agents CTA** (llms.txt · MCP server · coding agents). Snippets are generated per
  model (`src/lib/codegen.ts`) — chat models hit `/v1/chat/completions`, others the model-specific
  `/generate`; each uses that language's idiomatic HTTP client + raw-string/heredoc JSON body.

## Catalog index (`/models`)

- **Grid and table views** use the model creator's mark. Generated previews appear in Examples, and playground outputs appear after generation.
- **Catalog search** matches model names, slugs, creators, and capabilities. Use `Ctrl+K` or `⌘ K` to focus search from the catalog.
- **Model Advisor** opens from the button beside search and recommends models from a job description. The local fixture uses catalog capabilities and sample estimates.
- **Rank + usage sparkline** on every model in both views.
- **Sort/rank selector**: Volume (generations), Volume (output), Volume (price-weighted), Cost
  (high→low), Cost (low→high), Trending (WoW), Newest.
- Backed by `src/lib/model-stats.ts` — the frontend stand-in for the design's **hot catalog data**
  (`model_rankings_and_reports.md` §3.3 / §5 `model_usage_summary`, served as `catalog_stats.json`),
  so sorting all models is an instant client-side re-sort over one payload. Numbers are
  deterministic from the slug (dummy data). Price-weighted "value" is list-price × volume — public,
  not revenue (privacy line preserved).

### AI web research

To enable web research on a non-fixture gateway, set `TOKENCRAFT_ADVISOR_OPENROUTER_KEY` and `TOKENCRAFT_ADVISOR_MODEL` in the gateway environment. Choose a model that supports OpenRouter server tools and JSON-object output. Signed-in developers can submit a job description and receive catalog recommendations with primary-source links. The advisor uses the catalog if web research is unavailable. The gateway allows up to three concurrent requests and 60 requests per hour per process. [OpenRouter web search](https://openrouter.ai/docs/guides/features/server-tools/web-search)

Creator marks are downloaded from the official sites for [Google](https://about.google/), [OpenAI](https://openai.com/brand/), [Anthropic](https://www.anthropic.com/), [Meta](https://www.meta.com/about/), [ByteDance](https://www.bytedance.com/), [Tencent](https://www.tencent.com/), and [World Labs](https://worldlabs.ai/).

## Shared example prompts

The Examples tab shows four fixed prompts for each comparable output type. Image, video, textured mesh, and Gaussian-splat worlds each have their own suite. Each suite fixes the input type, reference count, output count, and relevant output settings. Optional provider-specific tuning uses its default. Video starts muted for a visual comparison. Add separate suites for speech, music, and sound effects when the catalog supports those tasks, with the same source text or audio instructions and a fixed output format within each suite.

Image onboarding and the Examples tab share `content/benchmark-suites/image-1.json`. The other suites are in `src/lib/model-examples.ts`. Keep the first successful result that meets the suite settings. Confirm the request, model, provider, and output before staging a result. Create a new suite revision when a prompt or comparison setting changes. Use public test inputs and approved artifacts.

### Onboard an image model

Once the same slug has a working text-to-image route in the gateway catalog and an entry in the frontend catalog, run this from the repository root with a generation API key in `TOKENCRAFT_API_KEY`.

```bash
TOKENCRAFT_BASE_URL=https://your-gateway.example \
TOKENCRAFT_CDN_ORIGIN=https://your-generation-cdn.example \
node script/onboard-image-model.mjs --model YOUR_MODEL_SLUG --max-total-usd-micros 500000
```

The command estimates the full suite before submitting jobs. The example budget is $0.50 in USD micros. It submits the four exact prompts with one image per prompt, no references, and default provider tuning. The selected model must produce 1024 × 1024 images. `TOKENCRAFT_CDN_ORIGIN` defaults to the gateway origin for deployments that serve both there.

The command writes the verified images and then atomically publishes the model’s four-entry `results.json`. It defaults to `frontend/public/cdn`. Pass `--output` to target the directory served at `/cdn` in your deployment. For object storage, deploy the staged images first, then the index. The Examples tab picks up the index on its next load without a frontend rebuild.

The runner saves job IDs in `~/.local/state/tokencraft/image-onboarding` by default. Keep that directory across runs or pass a durable private `--state-dir`. Rerunning uses the saved jobs and skips a complete published suite. If the connection dropped during admission, find the accepted job in the generation account and pass `--resume-job SCENARIO=JOB_ID`. You can also use that flag to attach a matching replacement for a failed job. The runner verifies the job’s original prompt and settings before using it.

Publish approved media under `/cdn/benchmarks/{suite}/{scenario}/{model}/`, then write a JSON array of the model’s matched run objects to `/cdn/benchmarks/{suite}/{model}/results.json`. Serve the index as `application/json`. The Examples tab loads each selected model's index when opened and replaces the placeholder for each matched result. This works without a frontend rebuild. Local static deployments can use `public/cdn/benchmarks/`. The example below shows one item in the array.

```json
{
  "suite": "image-1",
  "scenario": "product-label",
  "model": "google_nano_banana_2",
  "prompt": "COPY THE EXACT PRODUCT LABEL PROMPT FROM THE SUITE",
  "effective_settings": {
    "task": "text_to_image",
    "reference_count": 0,
    "output_count": 1,
    "width": 1024,
    "height": 1024,
    "tuning": "provider_default"
  },
  "request_id": "REQUEST_ID_FROM_THE_TRACE",
  "provider": "PROVIDER_FROM_THE_TRACE",
  "artifact": "benchmarks/image-1/product-label/google_nano_banana_2/output.png"
}
```

The catalog displays a placeholder when an image or video lacks a matching record. Records must also pass the suite’s prompt, effective settings, model, and artifact checks. Images must match the target dimensions. Video must also be within 0.15 seconds of the suite duration. For bundled examples, the app can also read individual run objects from `content/benchmarks/` when a published index is unavailable.

### Comparison placeholder assets

The comparison uses one preview image per image prompt across all models, plus a [stock flower video from MDN](https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/video). The video is copied from [MDN's CC0 media directory](https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4), with a frame from the clip used as its poster. The four stills were created with the built-in ImageGen tool and are saved under `public/benchmarks/placeholders/`.

<details>
<summary>ImageGen prompts</summary>

- `product-label.webp` — Use case: product-mockup. Asset: one square TokenCraft examples preview image. A straight-on studio product photograph of one matte cobalt-blue water bottle standing on a pale stone plinth, with soft light from the left. Its white label reads ORBIT in large letters, with 500 ml beneath it. Use a warm off-white backdrop. No other objects or text. Single photograph, edge to edge, no frames, no UI, no watermark.
- `portrait.webp` — Use case: photorealistic-natural. Asset: one square TokenCraft examples preview image. An editorial waist-up portrait of an adult ceramic artist in a dark green apron, holding a small unglazed clay bowl in both hands. A workshop window lights the left side of their face. Include a softly blurred shelf in the background and keep the bowl and hands in focus. Single professional photograph, edge to edge, no text or watermark.
- `spatial-layout.webp` — Use case: photorealistic-natural. Asset: one square TokenCraft examples preview image. An overhead photograph of a cream table with exactly three objects: a red apple at the top left, a blue ceramic cup at the top right, and a single silver spoon below the apple. Leave the bottom right empty. Keep every object fully in frame. Single clean edge-to-edge photograph, no text or watermark.
- `illustration.webp` — Use case: illustration-story. Asset: one square TokenCraft examples preview image. A cut-paper illustration of a cyclist passing a small bus shelter in the rain. Use exactly four colors: navy, warm cream, muted orange, and slate blue. Show layered paper edges and a clear silhouette, with no lettering. Single edge-to-edge artwork, no frame or watermark.

</details>

## Prompt Gallery (curated per-model examples)

The model page's **Additional example prompts** section includes a **Prompt Gallery** of examples showing what a
model can do and *how each effect is achieved* (the `awesome-*-prompts` pattern, productized).

- **Content-as-code**: examples are markdown files in `content/gallery/{model}/*.md`
  (frontmatter — model, task, prompt, params, technique tags, CDN asset key, provenance
  `job_id` — plus a prose "how it's done" body). Loaded via `import.meta.glob` in
  `src/lib/gallery.ts`; in production this is the `gallery.json` compile step
  (`design/subsystems/prompt_gallery.md`).
- **Assets** are fake images (`ffmpeg`-generated abstract art) and short videos (mp4 + poster)
  under `public/cdn/samples/...`, referenced by CDN object key exactly as the design specifies.
- **Model-specific categories**: examples are grouped into sections that match how each model is
  used — Nano Banana: *Photorealistic · Stylized · Editing · Multi-reference composition · Text &
  branding*; Seedance: *Text-to-video · Image-to-video · Reference-to-video · Camera control*.
- **Reference images** (the Seedance-guide pattern): edits show the **input → result**,
  image-to-video shows the source still, and multi-reference composition shows each labeled
  reference (e.g. *Product* + *Scene*) → result. Cards carry an input-thumbnail strip; the
  lightbox lays out references → result.
- **UI**: technique filter, hover-to-play video previews, lightbox with full prompt/params/prose,
  **"Remix in playground"** (loads the example's params into the form), and deep-linkable SEO
  example pages at `/models/:slug/gallery/:exampleId`.
- Prototyped for **Nano Banana 2** (13 image examples inc. edits + composition) and **Seedance
  2.0** (9 video examples inc. i2v + reference-to-video). Assets are `ffmpeg`-generated, with
  before/after edit pairs derived via filters.

The playground also has a **request history** panel (like Fal): recent runs for the model with a
scope toggle — **My runs** vs **All account traffic** (everything that transited the account for
this model, including customers' end-users via `end_user`).

## Ranking fixtures

`/rankings` is a full generative-media usage index — our answer to (and a superset of)
OpenRouter's LLM Rankings. Eight **verticals**: Image and Video first-class, then Language
(LLM), Speech, Transcription, Music, 3D, World. Data lives in `src/lib/rankings.ts`, shaped
like the design's rollup **cubes** (`design/core/model_rankings_and_reports.md` §5) so wiring
to `/v1/public/rankings*` later is a data-source swap, not a rebuild. Every number is derived
deterministically from a seed hash (no `Math.random`) so it renders identically on every reload.

OpenRouter-grade visuals:

- **Weekly stacked-bar chart** (top models over ~16 weeks, hoverable per-week breakdown) — the
  signature hero on the overview and every vertical page, with a media/metric switcher.
- **Week-over-week %** delta column on every leaderboard row, plus a 14-day sparkline.
- **Stacked-area** day-by-day share-over-time; **donut** market share by model and by lab.

Pages:

- `/rankings` — overview; stacked-bar hero, image & video leaderboards front and center,
  market-share donuts, movers of the week, vertical quick-nav.
- `/rankings/:media` — per-vertical page with a metric switch (e.g. video: total duration /
  seconds / requests) and sub-tabs **Leaderboard · By task · By category · By language\* ·
  Market share · Trends**. Image tasks: generate / edit / infill / style / upscale / background.
  Video categories: dialogue scene / action scene / b-roll / … (\*language tab for LLM / Speech /
  Transcription — programming languages like **Rust** + natural languages).
- `/rankings/models/:slug` — model detail: rank, share, WoW, trend, top tasks, top content
  categories, top languages, top apps, success rate, p50/p95 latency.

## Theming

Each **surface** owns its own day/night choice (persisted per surface in
`localStorage`). `ThemeProvider surface="…"` toggles a local `.dark` class, and
the token variables in `index.css` flip only within that wrapper. So marketing
can be light while the dashboard is dark, independently.

## API and usage

The searchable console reference at `/docs/api` is built from the [gateway OpenAPI contract](../contracts/openapi.json). The [API walkthrough](../docs/api-schema.md) covers quote, submission, receipt recovery, and results. The signed-in workspace shows usage and request attribution within the active project. Provider-funded jobs use the configured credentials and report the provider cost in the workflow and request evidence.
