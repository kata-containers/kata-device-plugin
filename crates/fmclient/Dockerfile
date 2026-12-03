# The Fabric Manager SDK library, from NVIDIA's CUDA repository.  The build
# does not link it: fmclient loads it from the runtime image.  Its version
# must equal the version of Fabric Manager in the guest image.
FROM ubuntu:24.04 AS sdk

ARG FM_VERSION=590
# Set by BuildKit to the platform of the build.  NVIDIA's repository names
# arm64 "sbsa".
ARG TARGETARCH

# The library directory carries the architecture in its name, so the copy
# to /sdk gives the last stage one path for every architecture.
RUN case "${TARGETARCH}" in \
        amd64) repo=x86_64 ;; \
        arm64) repo=sbsa ;; \
        *) echo "TARGETARCH is '${TARGETARCH}', not amd64 or arm64: build with BuildKit, which sets it" >&2; exit 1 ;; \
    esac \
    && apt-get update && apt-get install -y --no-install-recommends \
        curl \
        ca-certificates \
    && curl -fsSLO "https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2404/${repo}/cuda-keyring_1.1-1_all.deb" \
    && dpkg -i cuda-keyring_1.1-1_all.deb \
    && rm cuda-keyring_1.1-1_all.deb \
    && apt-get update && apt-get install -y --no-install-recommends \
        nvidia-fabricmanager-dev-${FM_VERSION} \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir /sdk \
    && cp -a /usr/lib/$(uname -m)-linux-gnu/libnvfm* /sdk/

# The build context is the repository root, which holds the workspace lock
# file and the fabric-api crate.  The plugin's own sources are not copied:
# cargo builds fmclient from the two crates, and a plugin change then does
# not invalidate this layer.
FROM rust:1.94-slim AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/

RUN cargo build --release --locked -p fmclient

FROM ubuntu:24.04

COPY --from=builder /build/target/release/fmclient /usr/local/bin/fmclient
# /usr/local/lib is in the default search path of the loader.  The check
# fails the build when the SDK package stops shipping the soname fmclient
# loads.
COPY --from=sdk /sdk/ /usr/local/lib/
RUN ldconfig && ldconfig -p | grep -q 'libnvfm\.so\.1 '

ENTRYPOINT ["/bin/bash"]
