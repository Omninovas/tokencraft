"""Load a pinned model and encode one catalog-shaped artifact per job."""

import json
import subprocess

from contract import MediaError
from engine import resolved_executable


class Profile:
    def __init__(self, directory):
        self.model = json.loads((directory / "model.json").read_text(encoding="utf-8"))
        catalog = json.loads((directory / "catalog.json").read_text(encoding="utf-8"))
        (offer,) = catalog["offers"]
        self.alias = offer["upstream_model"]
        self.pricing = offer["pricing"]
        self.kind = self.pricing["kind"]
        operation = {"image": "text_to_image", "video": "text_to_video"}.get(self.kind)
        if operation is None or offer["adapter"] != "connector_queue":
            raise ValueError("expected a queued text-to-image or text-to-video offer")
        (capability,) = offer["capabilities"]
        if capability["kind"] != operation or capability.get("inputs"):
            raise ValueError("the model profile requires a prompt-only capability")
        (self.format,) = capability["output"]["formats"]
        (self.size,) = capability["output"]["dimensions"]
        self.content_type, self.max_bytes = {
            "image": ("image/png", 2 * 1024 * 1024),
            "video": ("video/mp4", 8 * 1024 * 1024),
        }[self.kind]
        if self.format != self.content_type.split("/")[1]:
            raise ValueError("the output format does not match the model kind")
        if self.kind == "image" and capability.get("max_output_count") != 1:
            raise ValueError("the image profile must declare one PNG per request")

    def validate_input(self, alias, payload):
        required = {"kind", "prompt", "aspect_ratio"}
        required |= {"count"} if self.kind == "image" else {"duration_seconds", "resolution"}
        if (alias != self.alias or not isinstance(payload, dict)
                or not required <= payload.keys() <= required | {"output"}
                or payload["kind"] != self.kind
                or payload["aspect_ratio"] not in self.pricing["aspect_ratios"]):
            raise MediaError("unsupported model or input")
        prompt = payload["prompt"]
        prompt_limit = 4000 if self.kind == "image" else 2048
        if not isinstance(prompt, str) or not prompt.strip() or len(prompt.encode("utf-8")) > prompt_limit:
            raise MediaError("invalid prompt")
        output = payload.get("output", {})
        if (not isinstance(output, dict) or not output.keys() <= {"format", "dimensions"}
                or output.get("format", self.format) != self.format
                or output.get("dimensions", self.size) != self.size):
            raise MediaError("unsupported output settings")
        if self.kind == "image":
            if type(payload["count"]) is not int or payload["count"] != 1:
                raise MediaError("the image profile accepts one output")
        elif (type(payload["duration_seconds"]) is not int
              or payload["duration_seconds"] not in self.pricing["durations_seconds"]
              or payload["resolution"] != self.pricing["resolution"]):
            raise MediaError("unsupported clip duration or resolution")


class Diffusers:
    def __init__(self, profile, ffmpeg):
        import torch
        from diffusers import AutoencoderKLWan, DiffusionPipeline

        self.profile = profile
        self.ffmpeg = resolved_executable(ffmpeg) if profile.kind == "video" else ffmpeg
        if not torch.cuda.is_available() or not torch.cuda.is_bf16_supported():
            raise RuntimeError("the runtime requires a BF16-capable NVIDIA GPU")
        model = profile.model
        source = model["model"]
        options = {"revision": model["revision"], "use_safetensors": True}
        components = {}
        if profile.kind == "video":
            components["vae"] = AutoencoderKLWan.from_pretrained(
                source, subfolder="vae", torch_dtype=torch.float32, **options,
            )
        self.pipeline = DiffusionPipeline.from_pretrained(
            source, torch_dtype=torch.bfloat16, **options, **components,
        )
        if profile.kind == "video":
            scheduler = self.pipeline.scheduler
            self.pipeline.scheduler = type(scheduler).from_config(scheduler.config, flow_shift=model["flow_shift"])
        self.pipeline.enable_model_cpu_offload()
        self.pipeline.set_progress_bar_config(disable=True)

    def generate(self, payload, destination):
        profile = self.profile
        prompt = payload["prompt"]
        settings = profile.model["inference"]
        if profile.kind == "image":
            result = self.pipeline(prompt=prompt, **profile.size, **settings)
            result.images[0].convert("RGB").save(destination, format="PNG")
        else:
            frames = self.pipeline(prompt=prompt, output_type="np", **settings).frames[0]
            self.encode_video(frames, payload["duration_seconds"], destination)

    def encode_video(self, frames, seconds, destination):
        import numpy as np

        profile = self.profile
        fps = profile.model["frames_per_second"]
        count = seconds * fps
        if len(frames) < count:
            raise MediaError("the model returned too few frames")
        pixels = np.clip(np.rint(frames[:count] * 255), 0, 255).astype(np.uint8)
        height, width = profile.model["inference"]["height"], profile.model["inference"]["width"]
        if pixels.shape != (count, height, width, 3):
            raise MediaError("unexpected frame dimensions")
        # The pipeline emits 832×480. TokenCraft's 16:9 at 480p is 852×480.
        size = profile.size
        subprocess.run([
            self.ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "rawvideo", "-pixel_format", "rgb24", "-video_size", f"{width}x{height}",
            "-framerate", str(fps), "-i", "pipe:0", "-an",
            "-vf", f"scale={size['width']}:{size['height']},setsar=1",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-b:v", "5M", "-maxrate", "7M", "-bufsize", "7M",
            "-movflags", "+faststart", "-f", "mp4", str(destination),
        ], input=pixels.tobytes(), stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, check=True, timeout=60)
