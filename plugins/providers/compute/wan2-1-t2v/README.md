# Wan2.1 T2V 1.3B

This text-to-video profile pins `Wan-AI/Wan2.1-T2V-1.3B-Diffusers` under Apache 2.0. It generates one five-second 16:9 MP4 at 480p. The connector encodes 80 frames at 16 fps and normalizes them to TokenCraft’s 852 × 480 delivery size. Start with the [shared Diffusers runner](../diffusers/README.md) using `model=wan2-1-t2v` and `port=4035`. [Pinned checkpoint](https://huggingface.co/Wan-AI/Wan2.1-T2V-1.3B-Diffusers/tree/0fad780a534b6463e45facd96134c9f345acfa5b)

With `TOKENCRAFT_PROJECT_KEY` in the environment, submit a synthetic prompt.

```sh
curl -fsS http://127.0.0.1:4000/v1/video \
  -H "Authorization: Bearer $TOKENCRAFT_PROJECT_KEY" \
  -H "Idempotency-Key: $(openssl rand -hex 16)" \
  -H 'Content-Type: application/json' \
  -d '{"model":"wan2-1-t2v","task":"text_to_video","prompt":"A paper sailboat drifting across a quiet pond","duration_seconds":5,"aspect_ratio":"16:9","resolution":"480p"}'
```

The [catalog](catalog.json) defines the clip duration, delivery size, and rate. The [binding](connector-bindings.json) points to the queue connector, and the [model configuration](model.json) pins the checkpoint and generation settings.
