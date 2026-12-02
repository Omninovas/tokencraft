# Run Qwen3 with vLLM and TokenCraft

`qwen3-vllm` is a maintained TokenCraft compute plugin for text chat with `Qwen/Qwen3-4B-Instruct-2507`. Use the [gateway catalog](catalog.json) and [chat binding](chat-bindings.json) with an existing compatible endpoint, or run vLLM with the bundled model configuration and NVIDIA profile. TokenCraft ships the deployment files under its repository license. The checkpoint is available from Qwen under Apache 2.0. [Compute plugin catalog](../catalog.json) · [TokenCraft license](../../../../LICENSE) · [Pinned Qwen checkpoint](https://huggingface.co/Qwen/Qwen3-4B-Instruct-2507/tree/cdbee75f17c01a7cc42f958dc650907174af0554)

The plugin’s integration contract covers JSON and streaming chat completions with token usage. The NVIDIA profile has passed Compose configuration validation. Live GPU inference and performance verification are pending.

## Choose how to serve the model

### Connect a server you already run

Copy `catalog.json` and `chat-bindings.json` into a reviewed profile directory and set `profile` to that directory. Set the target’s endpoint, location, cell, and credential reference for your deployment. Export the referenced bearer key in the gateway’s environment. The endpoint should serve the pinned checkpoint and use `qwen3-4b-instruct-2507` as its upstream alias. If the server uses a different alias for that checkpoint, set only `upstream_model` to that alias. Verify model discovery and both chat response modes before routing traffic. Proceed to [Connect the gateway](#connect-the-gateway). [Compute placement](../README.md#configure-a-cell)

### Start vLLM on NVIDIA

The [NVIDIA overlay](compose.nvidia.yaml) pins a CUDA 13.0 image, reserves one GPU, and configures BF16 with an 8,192-token context and up to eight sequences per iteration. Use Linux with Docker Compose v2, an NVIDIA GPU that supports BF16, a compatible driver, and the NVIDIA Container Toolkit. The weights alone use about 7.5 GiB. Start testing on a 16 GiB or larger GPU and measure memory and latency with your own workloads. The initial downloads need network and local disk. The model cache volume survives container restarts. [vLLM image release](https://github.com/vllm-project/vllm/releases/tag/v0.32.0) · [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/install-guide.html) · [Docker Compose GPU setup](https://docs.docker.com/compose/how-tos/gpu-support/)

From the repository or native package root, use the same shell for the server and gateway so both receive the binding key.

```sh
profile=plugins/providers/compute/qwen3-vllm
export TOKENCRAFT_LOCAL_CHAT_KEY_QWEN3="$(openssl rand -hex 32)"
docker compose -f "$profile/compose.yaml" -f "$profile/compose.nvidia.yaml" \
  up -d --wait --wait-timeout 900
curl -fsS -H "Authorization: Bearer $TOKENCRAFT_LOCAL_CHAT_KEY_QWEN3" \
  http://127.0.0.1:4033/v1/models
```

The model list should contain `qwen3-4b-instruct-2507`. Use `logs vllm` with the same Compose files to diagnose startup, download, driver, or memory errors. If the service cannot reserve enough GPU memory for the configured context, lower `--max-model-len` in the overlay or move to a larger GPU. Use the loopback port for a gateway on the same host.

### Use another vLLM backend

Pair [compose.yaml](compose.yaml) with an overlay for your host. The base defines auth, local networking, cache, and health checks. An overlay supplies a pinned image with a `vllm serve` entrypoint, starts it with `--config /etc/vllm/model.yaml`, and sets device access, precision, context, and concurrency for the backend. The shared [model configuration](model.yaml) specifies the checkpoint, tokenizer, and served alias. Run `docker compose config --quiet` with both files to check composition, then verify startup and run the same chat checks from the gateway. vLLM publishes distinct images for CUDA, ROCm, XPU, and CPU. Validate your chosen combination on its host before relying on it. [Compose merge rules](https://docs.docker.com/compose/how-tos/multiple-compose-files/merge/) · [vLLM server configuration](https://docs.vllm.ai/en/v0.32.0/configuration/serve_args/#configuration-file) · [vLLM release images](https://github.com/vllm-project/vllm/releases/tag/v0.32.0)

## Connect the gateway

Run these commands with the TokenCraft binaries on `PATH` and PostgreSQL 17 tools available to the launcher. The bundled catalog exposes its offer in the local gateway and quotes zero USD for testing. [Reviewed local profiles](../../../../docs/setup.md#start-with-a-reviewed-catalog)

```sh
TOKENCRAFT_LOCAL_CHAT_BINDINGS="$profile/chat-bindings.json" \
  api-gateway catalog check-bindings --catalog "$profile/catalog.json"
tokencraft dev --profile "$profile" --state-dir ./.tokencraft-dev/qwen3-vllm
```

Use a project key with `requests:submit` and `requests:read`. If you need a key, start the local console with the launcher’s `--console-dir` option and create one under **Project settings → API keys**. From another terminal with the key in `TOKENCRAFT_PROJECT_KEY`, send a synthetic prompt through TokenCraft. [Local console setup](../../../../docs/setup.md#browser-console)

```sh
curl -fsS -i -N http://127.0.0.1:4000/v1/chat/completions \
  -H "Authorization: Bearer $TOKENCRAFT_PROJECT_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen3-4b-instruct-2507","messages":[{"role":"user","content":"Name two colors."}],"max_tokens":32,"stream":true,"stream_options":{"include_usage":true}}'
```

Look for text deltas, a final token usage event, and `[DONE]`. Use the `Location` response header to identify the request and check its trace for a successful outcome and a compute attempt on `primary`. Repeat with `stream` set to `false` and `stream_options` removed to verify the JSON response. [Chat API and authentication](../../../../docs/api-schema.md) · [Request diagnostics](../../../../docs/request-diagnostics.md)

## Deploy in a cell

Run a native gateway worker on the same host to use the loopback binding. For workers elsewhere, terminate TLS on private ingress and put the HTTPS `/v1/chat/completions` URL in the binding. Set actual cloud, region, and zone, configure an inference key per target, and keep health and metrics routes private. Scope the offer through `connection_access` for an organization pilot and set both billing rates before sending live traffic. Set a monitor probe for the model alias and configure a dedicated probe credential if your ingress requires one. [Compute placement](../README.md#configure-a-cell) · [Catalog scoping](../../../../docs/provider-connectors.md#curate-your-own-catalog) · [Operations monitoring](../../../../deploy/monitoring/README.md#import-a-deployed-compute-profile)
