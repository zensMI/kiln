FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive
ENV PATH=/root/.cargo/bin:$PATH

# i386 arch lets wine run 32-bit Windows binaries.
RUN dpkg --add-architecture i386 \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        git \
        curl \
        bash \
        jq \
        build-essential \
        pkg-config \
        mingw-w64 \
        llvm \
        clang \
        lld \
        # wine runs built Windows binaries for tests; compilation does not need it.
        wine \
        wine64 \
        wine32:i386 \
    && rm -rf /var/lib/apt/lists/*

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain stable \
    && rustup target add x86_64-pc-windows-msvc i686-pc-windows-msvc \
    && cargo install cargo-xwin --locked

WORKDIR /workspace
