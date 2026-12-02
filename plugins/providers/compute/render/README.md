# Connect Render to TokenCraft

Render.com can host your workload’s HTTP service or the connector that calls it. Render’s published service plans provide CPU and RAM. For GPU-backed workloads, run the GPU code on a GPU host and deploy its API or connector on Render. [Render compute plans](https://render.com/docs/compute-plans)

1. Deploy your repository or container as a Render **Web Service**. Bind to `0.0.0.0` on the configured `PORT` and set a health check path. Use the service’s HTTPS `onrender.com` URL or a custom domain. [Render web services](https://render.com/docs/web-services)
2. Require an application bearer token on the service. Put the token in the service’s secret environment and supply a matching value to TokenCraft. Keep any GPU backend credentials in Render’s service environment. [Render environment variables](https://render.com/docs/configure-environment-variables)
3. Use `--provider render` and your service origin with the [binding command](../README.md#connect-a-catalog-offer). For chat, supply the applicable placement region and export `TOKENCRAFT_LOCAL_CHAT_KEY_RENDER`. For queued jobs, export `TOKENCRAFT_CONNECTOR_TOKEN_RENDER` with the token accepted by your service.
