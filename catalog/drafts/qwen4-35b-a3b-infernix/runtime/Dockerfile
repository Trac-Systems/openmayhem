# Infernix build+run env matching the README's tested host: Ubuntu 24.04, CUDA 13.0 (host driver = CUDA 13.0)
FROM nvidia/cuda:13.0.2-devel-ubuntu24.04@sha256:5dc1bca23d05bd37b011be68ec470c03b403a5da07ec3a86e41af9470e9d0cc6
ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install --yes --no-install-recommends \
      build-essential cmake ninja-build pkg-config git ca-certificates \
      libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
      libcurl4-openssl-dev libjpeg-turbo8-dev python3 python3-numpy \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
