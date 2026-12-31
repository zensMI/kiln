FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        git \
        curl \
        bash \
        jq \
        build-essential \
        pkg-config \
        minisign \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace
