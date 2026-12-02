# Z-Image-Turbo

This text-to-image profile pins `Tongyi-MAI/Z-Image-Turbo` under Apache 2.0. It generates one 768 × 768 PNG for a prompt. Start with the [shared Diffusers runner](../diffusers/README.md) using `model=z-image-turbo` and `port=4034`. [Pinned checkpoint](https://huggingface.co/Tongyi-MAI/Z-Image-Turbo/tree/f332072aa78be7aecdf3ee76d5c247082da564a6)

With `TOKENCRAFT_PROJECT_KEY` in the environment, submit a synthetic prompt.

```sh
curl -fsS http://127.0.0.1:4000/v1/image \
  -H "Authorization: Bearer $TOKENCRAFT_PROJECT_KEY" \
  -H "Idempotency-Key: $(openssl rand -hex 16)" \
  -H 'Content-Type: application/json' \
  -d '{"model":"z-image-turbo","task":"text_to_image","prompt":"A blue ceramic bowl on a linen tablecloth","count":1,"aspect_ratio":"1:1"}'
```

The [catalog](catalog.json) defines the output shape and rate. The [binding](connector-bindings.json) points to the queue connector, and the [model configuration](model.json) pins the checkpoint and generation settings.
