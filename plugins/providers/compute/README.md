# Compute plugins

Compute providers host the service that runs a TokenCraft catalog offer. Choose the container, model, runtime, and hardware in your deployment. TokenCraft connects to the service using the adapter selected by your catalog.

## Supported plugins

| Plugin | Service | Deployment |
| --- | --- | --- |
| [Amazon Web Services](aws/README.md) | Compatible chat or queued jobs | Run your container on ECS with GPU-backed EC2 and HTTPS ingress. |
| [Microsoft Azure](azure/README.md) | Compatible chat or queued jobs | Run your container on an Azure Container Apps GPU workload profile. |
| [Google Cloud](google_cloud/README.md) | Compatible chat or queued jobs | Run your container on a GPU-enabled Cloud Run service. |
| [RunPod](runpod/README.md) | Compatible chat or queued jobs | Deploy your workload container on a GPU Pod or Serverless load balancing endpoint. |
| [Render](render/README.md) | Compatible chat or queued jobs | Deploy a web service for CPU workloads or a connector to an external GPU service. |
| [Qwen3 with vLLM](qwen3-vllm/README.md) | Qwen3-4B-Instruct-2507 | Connect an existing compatible server or deploy the optional NVIDIA profile. |
| [Z-Image-Turbo](z-image-turbo/README.md) | Text to image | Serve a single PNG per job with the shared Diffusers connector. |
| [Wan2.1 T2V 1.3B](wan2-1-t2v/README.md) | Text to video | Serve a five-second 480p MP4 per job with the shared Diffusers connector. |

The [compute plugin catalog](catalog.json) records independently versioned providers and optional workload profiles. TokenCraft ships their guides and profiles in native packages and checks their bindings with the packaged gateway.

## Connect a catalog offer

Deploy a service that implements the offer’s adapter. Use `openai_compatible_chat` for OpenAI-compatible JSON and streaming chat, or `connector_queue` for [queued jobs](../../../docs/provider-connectors.md#queued-media-protocol-version-1). The catalog defines which workload, capabilities, and rates TokenCraft exposes. Start with an existing offer or use the [catalog guide](../../../docs/provider-connectors.md#curate-your-own-catalog) to create one.

Pass the provider (`aws`, `azure`, `google_cloud`, `runpod`, or `render`), catalog, offer ID, and service URL to the gateway CLI. It uses the offer's `local_binding` and adapter to write the matching registry. If the underlying cloud API requires signed requests, short-lived cloud identity tokens, or a different protocol, expose a connector that performs that translation and give TokenCraft its service URL and bearer credential.

**Chat** uses a compute pool. Supply the service origin or its exact `/v1/chat/completions` URL, and use the region where the service can process requests.

```sh
api-gateway catalog prepare-compute-binding --provider runpod \
  --catalog catalog.json --offer my-chat-offer \
  --endpoint https://ENDPOINT_ID.api.runpod.ai --region YOUR_REGION \
  > chat-bindings.next.json
```

**Queued jobs** use the connector origin and a revision. Increase the revision when the connector’s request behavior changes.

```sh
api-gateway catalog prepare-compute-binding --provider render \
  --catalog catalog.json --offer my-queue-offer \
  --endpoint https://SERVICE.onrender.com --revision v1 \
  > connector-bindings.next.json
```

Use `--base` with an existing registry of the same adapter to preserve its bindings. To add a fallback to an existing chat pool, use the same offer, choose a distinct `--target` if the provider ID is already in the pool, and choose a higher `--priority` than the current primary. Queued jobs use a distinct binding name for each added connector. Chat uses `dev-cell` for a new registry unless you set `--cell`. Set `--key-env` to use a different secret reference. By default, chat uses `TOKENCRAFT_LOCAL_CHAT_KEY_<PROVIDER>` and queues use `TOKENCRAFT_CONNECTOR_TOKEN_<PROVIDER>`.

Supply the referenced credential through the gateway environment. Set `TOKENCRAFT_LOCAL_CHAT_BINDINGS` or `TOKENCRAFT_CONNECTORS` to the corresponding output, then run `api-gateway catalog check-bindings --catalog catalog.json`. Use both variables if the catalog uses both adapters. Run a test request through TokenCraft after deploying the reviewed registry to confirm service reachability and compatibility. [Binding preflight](../../../docs/provider-connectors.md#check-catalog-bindings) · [Reviewed local profiles](../../../docs/setup.md#start-with-a-reviewed-catalog)

## Maintain a plugin

Give each plugin a stable ID, its own version, and a directory named for that ID. Include a provider guide and register the supported adapters in the compute catalog. For a named hosting provider, use the same ID in the gateway's shared compute provider enum and the console's compute preview reference. For a workload profile, include the catalog and binding files. For a Compose deployment, declare the base file, referenced assets, and hardware overlays. CI checks each declared deployment with Docker Compose and verifies that the gateway can prepare new bindings and add a provider to an existing registry. List release files explicitly in `.dockerignore` so container builds can package them.

Document provider endpoint and authentication requirements. For workload profiles, document the supported model revision, deployment prerequisites, and verification status. Bump the plugin version when changing deployment behavior or operator-facing configuration.

See the [open-weight compute assessment](../../../docs/open-weight-compute.md) for the deployment and training design.

## Configure a cell

1. Start with the [sample catalog](examples/two-target-chat/catalog.json) and [chat bindings](examples/two-target-chat/chat-bindings.json). The sample points at two local chat endpoints on ports 4031 and 4032. Supply endpoints that serve the same upstream model and capabilities. Replace the example rates before handling live traffic.
2. Omit the profile's `cell` to use `dev-cell`, or set it to your deployment's cell ID. Use matching IDs if you [route organizations across cells](../../../docs/deployment.md#route-project-api-traffic-to-home-cells). Give each target a distinct ID and URL, and set its cloud, region, zone, and priority. A stack accepts up to four targets and four allowed cloud-region pairs. If the offer declares `data_handling.processing_regions`, include every eligible target region. Deploy the matching catalog and bindings to the API and worker replicas in that cell.
3. Use the exact `/v1/chat/completions` path. HTTP is supported on literal loopback addresses for local development. Remote targets require HTTPS and a `key_env` reference beginning with `TOKENCRAFT_LOCAL_CHAT_KEY_`. Supply the referenced bearer key through the process environment.
4. Run the following command from the repository root. It validates configuration using the gateway's loaders without connecting to the endpoints or database.

```sh
TOKENCRAFT_LOCAL_CHAT_BINDINGS=plugins/providers/compute/examples/two-target-chat/chat-bindings.json \
  api-gateway catalog check-bindings \
  --catalog plugins/providers/compute/examples/two-target-chat/catalog.json
```

Use the files with [a reviewed dev profile](../../../docs/setup.md#start-with-a-reviewed-catalog) or a [headless gateway deployment](../../../docs/provider-connectors.md#attach-an-implementation).

## Run live preflight

Run preflight when qualifying a deployed pool or changing its model, runtime, binding, or credential. Give each target a dedicated synthetic project. Pin that project to the single target in [compute placement settings](../../../docs/deployment.md#connect-existing-compute-endpoints). Issue a project key with `requests:submit` and `requests:read`. Use a scoped model ID with one offer for each tested provider. Both calls use normal gateway admission, budgets, usage and tracing. The app reference is `tokencraft-preflight` for filtering synthetic traffic.

Keep a reviewed manifest with the model and tokenizer revisions, chat template, runtime image digest, and any quantization or adapter. Hash the manifest's exact bytes with SHA-256 and set `deployment_manifest_sha256` on the corresponding target, or use `prepare-compute-binding --deployment-manifest-sha256 HEX`. Deploy the resulting registry to the API and workers before running the check. A manifest digest change creates a different binding revision. Follow the [rollout and drain check](../../../docs/deployment.md#check-a-connector-rollout) before removing older bindings.

Create a protected `preflight.json` file for the pool. This example assumes the deployed two-target chat profile and dedicated project credentials for both targets. Set the IDs and estimated per-call cap for your own deployment. Bump `revision` whenever you change the plan or rotate a credential that keeps its environment reference.

```json
{
  "version": 1,
  "revision": "chat-rollout-1",
  "gateway_origin": "https://gateway.example.com",
  "binding": "local-chat",
  "offer": "local_chat_sample",
  "max_cost_usd_nanos": 1000000,
  "require_runtime_identity": false,
  "targets": {
    "primary": "TOKENCRAFT_PREFLIGHT_KEY_PRIMARY",
    "standby": "TOKENCRAFT_PREFLIGHT_KEY_STANDBY"
  }
}
```

Run from the worker network with the deployed binding registries and referenced service and project credentials available in the process environment. The project key is sent to the configured gateway origin. Discovery uses the target's binding credential against the same origin as its completions endpoint. Use HTTPS for remote origins. Local fixtures can use literal loopback HTTP with an explicit port.

```sh
TOKENCRAFT_LOCAL_CHAT_BINDINGS=/etc/tokencraft/chat-bindings.json \
  api-gateway catalog preflight --catalog /etc/tokencraft/catalog.json \
  --config /etc/tokencraft/preflight.json > preflight-report.json
```

The command returns a versioned JSON report and exits nonzero on failure. It checks binding configuration before sending traffic, lists each target's expected alias, then sends one buffered and one streaming request per eligible target. It checks text, usage and the stream terminator, and verifies the serving target, binding and configured manifest against the completed request trace. Use each request ID to open its trace. Each call limits output to 32 tokens and uses the estimated cost cap in the plan. The report contains check outcomes, IDs, matching digests and token counts.

If a connection drops before the gateway replies, preflight checks for the original scoped receipt and includes its request ID when available. The failed delivery stays visible in the report and the command makes one submission for that mode.

For runtime identity, a trusted serving ingress can return `X-TokenCraft-Deployment-Manifest-Sha256` on model discovery and completion responses. Set it from the deployment that handles the request. When `require_runtime_identity` is true, both serving responses must confirm the configured digest. A mismatched serving digest fails preflight and the trace records the mismatch. A matching header is a deployment assertion from the serving endpoint. The trace separately records the reviewed digest from the worker's binding.

Run the CLI from deployment automation with one active job per pool and provider concurrency limits. Use a fresh run on changed revisions for any promotion gate. Keep serving health and capacity decisions on normal Operations telemetry. You can also [enable preflight in Operations](../../../deploy/monitoring/README.md#enable-compute-preflight) for explicit operator runs.

## Target selection and fallback

The worker tries lower priority numbers first and uses a stable order per request for equal priorities. A connection failure can move the same request to the next eligible target. Enable `retry_on_rate_limit` only for a target that guarantees its HTTP 429 means the request was rejected before execution. A timeout with unknown acceptance, an upstream 5xx, or an interrupted response stream ends that attempt without trying another target for the same request. Fallback keeps request state and ownership in the home cell.

Use the [request trace](../../../docs/request-diagnostics.md) to inspect the selected target and attempted compute path.

Point [TokenCraft Operations](../../../deploy/monitoring/README.md#import-a-deployed-compute-profile) at the same catalog and chat-binding files to track model availability, response timing and fallback outcomes for each compute target. Attach a compatible GPU exporter to report utilization, temperature and memory.
