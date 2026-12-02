# Connect Microsoft Azure to TokenCraft

Use `--provider azure` with your workload’s HTTPS service URL. Azure Container Apps can run your container on a serverless GPU workload profile in a supported region. [Azure Container Apps serverless GPUs](https://learn.microsoft.com/en-us/azure/container-apps/gpu-serverless-overview)

1. Deploy your image into a Container Apps workload profiles environment. Choose a GPU profile and confirm regional quota. [Azure GPU workload profiles](https://learn.microsoft.com/en-us/azure/container-apps/gpu-serverless-overview)
2. Enable HTTPS ingress reachable from the gateway’s network and set the target port to your application’s HTTP port. Require an application bearer token at the workload or at an ingress proxy. Keep the token in the service’s secret environment. [Configure ingress](https://learn.microsoft.com/en-us/azure/container-apps/ingress-how-to) · [Manage Container Apps secrets](https://learn.microsoft.com/en-us/azure/container-apps/manage-secrets)
3. Use the [binding command](../README.md#connect-a-catalog-offer) with the application’s HTTPS origin. For chat, set `--region` to the workload’s Azure region and supply `TOKENCRAFT_LOCAL_CHAT_KEY_AZURE`. For queued jobs, supply `TOKENCRAFT_CONNECTOR_TOKEN_AZURE`.
