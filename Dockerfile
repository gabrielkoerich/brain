# Trixie slim, not musl: ONNX Runtime prebuilts need glibc and libstdc++.so.6, so the runtime stage installs libstdc++6
# On amd64 brain links Microsoft's CUDA 13 build of ONNX Runtime with CUDA 13.2, which needs NVIDIA driver 580 or newer on the host.
# Other architectures build for the CPU with ort's download, as before.
# VARIANT=cpu builds for the CPU on every architecture and never fetches the CUDA libraries
ARG VARIANT=gpu

FROM debian:trixie-slim AS gpu
ARG TARGETARCH
# ONNX Runtime from NuGet, since microsoft/onnxruntime and its GitHub releases went missing in November 2026. The
# package ships no libonnxruntime.so.1 link, the runtime stage's ldconfig makes it from the SONAME
ARG ORT=https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.gpu.linux/1.31.0/microsoft.ml.onnxruntime.gpu.linux.1.31.0.nupkg
ARG ORT_SHA256=7cd256a2b6a0713a55bbb7f60b175ff004d462d56a07572a15a2ed07456514d7
# NVIDIA's redist archives, not its apt repo: Trixie's apt rejects the SHA-1 binding on the Debian 12 repo's key
ARG REDIST=https://developer.download.nvidia.com/compute
RUN mkdir -p /opt/gpu/lib \
 && if [ "$TARGETARCH" = amd64 ]; then \
      apt-get update \
      && apt-get install -y --no-install-recommends ca-certificates curl unzip xz-utils \
      && curl -fsSL -o /tmp/ort.nupkg "$ORT" \
      && echo "$ORT_SHA256  /tmp/ort.nupkg" | sha256sum -c - \
      && mkdir -p /tmp/x/lib \
      && unzip -j -q /tmp/ort.nupkg 'runtimes/linux-x64/native/*.so' -d /tmp/x/lib \
      && rm /tmp/ort.nupkg \
      && fetch() { \
           curl -fsSL -o /tmp/archive "$1" \
           && echo "$2  /tmp/archive" | sha256sum -c - \
           && mkdir -p /tmp/x \
           && tar -xf /tmp/archive -C /tmp/x --strip-components=1 --wildcards '*/lib/*.so*' \
           && rm /tmp/archive; \
         } \
      && fetch "$REDIST/cuda/redist/cuda_cudart/linux-x86_64/cuda_cudart-linux-x86_64-13.2.86-archive.tar.xz" d6be2b3546fa93e5dec9e3d118d31f9540d0b7af5319ee3c6726f202dfc5b5d4 \
      && fetch "$REDIST/cuda/redist/libcublas/linux-x86_64/libcublas-linux-x86_64-13.4.1.3-archive.tar.xz" 2ae4563b6f49f29c65cd550146a7acc9b12633e11c2c9d748545ca7fc5cfcd74 \
      && fetch "$REDIST/cuda/redist/libcufft/linux-x86_64/libcufft-linux-x86_64-12.2.0.57-archive.tar.xz" 2bc1d6a45ee85bb2ab79bb3d534a924d121988179b7c5ffbf7a4bae2579d1f17 \
      && fetch "$REDIST/cuda/redist/libcurand/linux-x86_64/libcurand-linux-x86_64-10.4.2.66-archive.tar.xz" f682166d50b81d3f1833c1d5a29cfe06871ec8e48991ffdeac367ba6430cf6a7 \
      && fetch "$REDIST/cudnn/redist/cudnn/linux-x86_64/cudnn-linux-x86_64-9.26.1.1_cuda13-archive.tar.xz" e95a9b26b32dd11acfac00c9d68315b86a495167166a28fde1f6295f8b96b3e6 \
      && rm -f /tmp/x/lib/libonnxruntime_providers_tensorrt.so \
      && cp -a /tmp/x/lib/*.so* /opt/gpu/lib/; \
    fi

FROM rust:1.99-trixie AS build-cpu
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY SKILL.md ./
COPY src src
COPY migrations migrations
RUN cargo build --release --locked --bin brain

FROM rust:1.99-trixie AS build-gpu
ARG TARGETARCH
COPY --from=gpu /opt/gpu/lib /opt/gpu/lib
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY SKILL.md ./
COPY src src
COPY migrations migrations
RUN if [ "$TARGETARCH" = amd64 ]; then \
      ORT_LIB_LOCATION=/opt/gpu/lib ORT_PREFER_DYNAMIC_LINK=1 cargo build --release --locked --features cuda --bin brain; \
    else \
      cargo build --release --locked --bin brain; \
    fi

FROM debian:trixie-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git libgomp1 libstdc++6 poppler-utils ripgrep \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 1000 brain \
 && useradd --uid 1000 --gid 1000 --no-create-home --home /srv/data/brain brain

FROM runtime AS runtime-cpu

FROM runtime AS runtime-gpu
ARG TARGETARCH
COPY --from=gpu /opt/gpu/lib /opt/gpu/lib
# The CUDA provider must find every library it links, or ONNX Runtime falls back to the CPU at run time.
# libcuda.so.1 is the driver's, which the NVIDIA runtime mounts
RUN echo /opt/gpu/lib > /etc/ld.so.conf.d/gpu.conf \
 && ldconfig \
 && if [ "$TARGETARCH" = amd64 ] && ldd /opt/gpu/lib/libonnxruntime_providers_cuda.so /opt/gpu/lib/libcudnn.so.9 | grep -v libcuda.so | grep 'not found'; then exit 1; fi
# The NVIDIA runtime mounts the driver, libcuda and nvidia-smi only into a container that asks for them
ENV NVIDIA_VISIBLE_DEVICES=all NVIDIA_DRIVER_CAPABILITIES=compute,utility

# BuildKit builds only the stages the chosen variant reaches
FROM build-${VARIANT} AS build

FROM runtime-${VARIANT}
COPY --from=build /src/target/release/brain /usr/local/bin/brain
RUN if ldd /usr/local/bin/brain | grep 'not found'; then exit 1; fi
COPY brain.toml.example /etc/brain/brain.toml
USER 1000:1000
ENV HOME=/srv/data/brain
ENV BRAIN_CONFIG=/etc/brain/brain.toml
WORKDIR /srv/data/brain
# The MCP registry checks that this label names the image's server.json entry
LABEL io.modelcontextprotocol.server.name="io.github.gabrielkoerich/brain"
ENTRYPOINT ["brain"]
# No acl.toml in the image: every valid token has full access until one is mounted at /etc/brain/acl.toml
CMD ["--config", "/etc/brain/brain.toml", "serve", "--listen", "0.0.0.0:8787"]
