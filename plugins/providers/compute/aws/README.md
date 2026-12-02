# Connect AWS to TokenCraft

Use `--provider aws` with your workload’s HTTPS service URL. Amazon ECS on GPU-backed EC2 is one way to run your own container when you want control over GPU instance type and placement. [ECS GPU workloads](https://docs.aws.amazon.com/AmazonECS/latest/developerguide/ecs-gpu.html)

1. Run your container as an ECS service backed by GPU instances. Declare the GPU count in the task definition and expose the container’s HTTP port. [ECS GPU task definitions](https://docs.aws.amazon.com/AmazonECS/latest/developerguide/ecs-gpu.html)
2. Route traffic to the container through an Application Load Balancer using an HTTPS listener, a certificate matching your service hostname, and a target group with a readiness check. Choose a listener reachable from the gateway’s network. Require an application bearer token on the workload or at its ingress. [Application Load Balancer HTTPS listener](https://docs.aws.amazon.com/elasticloadbalancing/latest/application/create-https-listener.html)
3. Use the [binding command](../README.md#connect-a-catalog-offer) with the service origin. For chat, set `--region` to the workload’s AWS Region and supply `TOKENCRAFT_LOCAL_CHAT_KEY_AWS`. For queued jobs, supply `TOKENCRAFT_CONNECTOR_TOKEN_AWS`.
