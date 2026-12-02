# Connect Google Cloud to TokenCraft

Use `--provider google_cloud` with your workload’s HTTPS service URL. Cloud Run services can run your container with a GPU in a supported region. [Cloud Run GPU configuration](https://docs.cloud.google.com/run/docs/configuring/services/gpu)

1. Deploy your image as a Cloud Run **service** with the GPU and resources required by your workload. Listen on `0.0.0.0` and the port in `PORT`. [Cloud Run GPU configuration](https://docs.cloud.google.com/run/docs/configuring/services/gpu) · [Container runtime contract](https://docs.cloud.google.com/run/docs/container-contract)
2. Require an application bearer token at the workload or at its ingress. For a Cloud Run service protected by IAM, point the binding at an authenticated connector or proxy that obtains and renews a Google-signed ID token. A proxy can use `X-Serverless-Authorization` for that token and preserve `Authorization` for the application credential. [Cloud Run service-to-service authentication](https://docs.cloud.google.com/run/docs/authenticating/service-to-service)
3. Use the [binding command](../README.md#connect-a-catalog-offer) with the reachable service or proxy origin. For chat, set `--region` to the workload’s Google Cloud region and supply `TOKENCRAFT_LOCAL_CHAT_KEY_GOOGLE_CLOUD`. For queued jobs, supply `TOKENCRAFT_CONNECTOR_TOKEN_GOOGLE_CLOUD`.
