FROM pytorch/pytorch:2.9.1-cuda12.8-cudnn9-runtime@sha256:7b324d212a4450795b49edba9949b7cdc72429148a64e974334bfe5774d51385

RUN apt-get update \
    && apt-get install --no-install-recommends -y ffmpeg \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY plugins/providers/compute/diffusers/requirements.txt .
RUN python -m pip install --no-cache-dir -r requirements.txt

COPY plugins/tools/media/ media/
COPY plugins/providers/compute/diffusers/*.py .
COPY plugins/providers/compute/z-image-turbo/*.json profiles/z-image-turbo/
COPY plugins/providers/compute/wan2-1-t2v/*.json profiles/wan2-1-t2v/
ENV PYTHONPATH=/app/media PYTHONDONTWRITEBYTECODE=1 HF_HOME=/cache
EXPOSE 8080
ENTRYPOINT ["python", "connector.py", "--host", "0.0.0.0", "--state", "/state"]
