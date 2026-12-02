# Run a Diffusers workload

One connector image serves either the [Z-Image-Turbo image profile](../z-image-turbo/README.md) or the [Wan2.1 video profile](../wan2-1-t2v/README.md). Each profile supplies a workload catalog, queue binding, and pinned model configuration. The connector uses TokenCraft’s [queued media protocol](../../../../docs/provider-connectors.md#queued-media-protocol-version-1) for durable receipts, job status, and raw artifact delivery.

## Start locally on a GPU host

Use Linux x86-64 with Docker, a BF16-capable NVIDIA GPU, a CUDA 12.8-compatible driver, and the NVIDIA Container Toolkit. Allow disk space for the container and weights and host RAM for model offload. The connector loads weights before it serves traffic. [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/install-guide.html)

From the repository or native package root, build the shared image.

```sh
docker build -f plugins/providers/compute/diffusers/Dockerfile -t tokencraft-diffusers:0.1.0 .
```

Set `model` and `port` to the values in the selected profile guide. Run the connector and launcher from the same shell so the gateway receives the matching credential.

```sh
profile="plugins/providers/compute/$model"
key_env=$(jq -er '.bindings[0].token_env' "$profile/connector-bindings.json")
export "$key_env=$(openssl rand -hex 32)"

TOKENCRAFT_MODEL_SERVICE_TOKEN="$(printenv "$key_env")" \
  docker run -d --name "tokencraft-$model" --gpus 1 \
  --env TOKENCRAFT_MODEL_SERVICE_TOKEN -p "127.0.0.1:$port:8080" \
  --volume "tokencraft-$model-state:/state" --volume tokencraft-diffusers-cache:/cache \
  tokencraft-diffusers:0.1.0 --profile "profiles/$model"

TOKENCRAFT_CONNECTORS="$profile/connector-bindings.json" \
  api-gateway catalog check-bindings --catalog "$profile/catalog.json"
```

Check `http://127.0.0.1:$port/ready` after the model loads. With PostgreSQL 17 and the TokenCraft binaries on `PATH`, start the reviewed profile.

```sh
tokencraft dev --profile "$profile" --state-dir "./.tokencraft-dev/$model"
```

The catalog quotes zero USD for a smoke test. Use a project key with `requests:submit` and `requests:read` for the example request in the profile guide. Follow its `status_url` and retrieve `status_url/result` when it succeeds. Set reviewed rates before serving live traffic. [Reviewed profiles](../../../../docs/setup.md#start-with-a-reviewed-catalog)

## Deploy on a compute provider

Deploy the same image with the selected `--profile` and a private persistent volume at `/state`. Run one connector process per state volume on a local filesystem that supports SQLite WAL and file locking. Expose an authenticated HTTPS origin to the gateway. Configure the connector’s `TOKENCRAFT_MODEL_SERVICE_TOKEN` and the gateway binding’s matching credential. Copy the sample binding and set its `origin` to that HTTPS endpoint. Keep `receipt_lookup` enabled so the gateway can recover a lost acknowledgment. [Compute provider guides](../README.md#supported-plugins) · [Queue receipts](../../../../docs/provider-connectors.md#recover-a-lost-submission-receipt)

Use a warm replica for generation requests and size the queue to finish accepted work within the gateway’s polling window. A runner executes one job at a time. The state volume keeps accepted handles and published artifacts across restarts.
