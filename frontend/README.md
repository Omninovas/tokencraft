# TokenCraft web console

Start the gateway and synthetic connector with the [local setup](../docs/setup.md).

## Run locally

From `frontend/`, run the development server.

```sh
npm ci --ignore-scripts
npm run dev -- --host 127.0.0.1 --port 3000 --strictPort
```

Open `http://localhost:3000`. The default gateway is `http://localhost:4000`. Set `VITE_API_BASE_URL` to use a different gateway. A plain `npm run build` produces a console that sends API requests to its own origin. See the [ingress setup](../docs/deployment.md#run-behind-an-https-ingress).

Set `VITE_TOKENCRAFT_PACKAGED=true` for a native launcher build, `VITE_TOKENCRAFT_FIXTURES=true` to use fixture data, or `VITE_TOKENCRAFT_LEGAL_DRAFTS=true` to review the draft policies.

## Design system

Pages are built from the tokens and component kit described in the [design system](design-system.md).

## Sign-in tests

Run the sign-in browser tests against the production console build with a fixture identity provider.

```sh
npm run build
npx playwright install --only-shell chromium
npm run test:auth
```

## Shared example prompts

Use the exact prompt and settings from the [image suite](content/benchmark-suites/image-1.json) or the [video, mesh, and world suites](src/lib/model-examples.ts). Confirm the request, model, provider, and output before publishing approved media. Create a new suite revision when a prompt or comparison setting changes.

Publish media under `/cdn/benchmarks/{suite}/{scenario}/{model}/`, then serve the model's result array as `application/json` at `/cdn/benchmarks/{suite}/{model}/results.json`. For a local deployment, put both under `public/cdn/benchmarks/`. The Examples tab reads the index without a frontend rebuild. To bundle a result instead, add its record as a JSON file under `content/benchmarks/`.

```json
[
  {
    "suite": "image-1",
    "scenario": "product-label",
    "model": "google_nano_banana_2",
    "prompt": "Replace with the exact product-label prompt from the image suite",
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
]
```

Each scenario needs a single record with the matching model, prompt, settings, and artifact path. Images and videos must match the suite dimensions. Videos must be within 0.15 seconds of the suite duration. The comparison's placeholder video is [MDN's CC0 flower clip](https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4).

## Prompt Gallery (curated per-model examples)

Add a Markdown file under `content/gallery/{model}/` using the [existing entries](content/gallery) as examples. Include the prompt, task, parameters, optional reference media, CDN asset key, and generation job ID when available. The file body describes how the result was made. The [gallery loader](src/lib/gallery.ts) reads the entries at build time and resolves asset keys under `/cdn/`.

## Ranking fixtures

Catalog usage figures and rankings use deterministic fixture data. See the [catalog statistics](src/lib/model-stats.ts) and [rankings data](src/lib/rankings.ts).

## API and usage

The searchable reference at `/docs/api` uses the [gateway OpenAPI contract](../contracts/openapi.json). For quote, submission, receipt recovery, and results, see the [API walkthrough](../docs/api-schema.md).
