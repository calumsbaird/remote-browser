# Build image for the web client, usable with Podman or Docker.
#   scripts/container.sh ./scripts/build-client.sh
# Pins every tool the client build and deploy need, so a build here matches CI.

ARG RUST_VERSION=1.97
ARG NODE_VERSION=22

FROM docker.io/library/node:${NODE_VERSION}-bookworm-slim AS node

FROM docker.io/library/rust:${RUST_VERSION}-slim-bookworm

ARG WASM_BINDGEN_VERSION=0.2.130
ARG BINARYEN_VERSION=133
ARG WRANGLER_VERSION=4.173.1

# clang and llvm-ar: ring compiles C for wasm32, which gcc can't target.
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang llvm curl ca-certificates git \
 && rm -rf /var/lib/apt/lists/*

RUN rustup target add wasm32-unknown-unknown \
 && cargo install --locked wasm-bindgen-cli --version "${WASM_BINDGEN_VERSION}" \
 && rm -rf "${CARGO_HOME}/registry" "${CARGO_HOME}/git"

# wasm-opt, from binaryen's own release (Debian's is too old for current Rust output).
RUN set -eu; \
    arch="$(uname -m)"; \
    case "$arch" in \
      x86_64) sum=2dc9c7813f5375db93d96ead4b78222fcc3e2677bbb832297af4797782a37489 ;; \
      aarch64) sum=89c07ea56faf38d0fbecf36ca8ec0721756716185f265b568e133d427f299bf8 ;; \
      *) echo "no binaryen build for $arch" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /tmp/binaryen.tgz "https://github.com/WebAssembly/binaryen/releases/download/version_${BINARYEN_VERSION}/binaryen-version_${BINARYEN_VERSION}-${arch}-linux.tar.gz"; \
    echo "$sum  /tmp/binaryen.tgz" | sha256sum -c -; \
    tar xzf /tmp/binaryen.tgz -C /opt; \
    ln -s "/opt/binaryen-version_${BINARYEN_VERSION}/bin/wasm-opt" /usr/local/bin/wasm-opt; \
    rm /tmp/binaryen.tgz

# Node and wrangler, for deploying the site.
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
 && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
 && npm install -g "wrangler@${WRANGLER_VERSION}" \
 && npm cache clean --force

# Let any user id write the cargo registry, since scripts/container.sh runs as the caller.
RUN mkdir -p "${CARGO_HOME}/registry" "${CARGO_HOME}/git" && chmod -R a+rwX "${CARGO_HOME}"

WORKDIR /src
