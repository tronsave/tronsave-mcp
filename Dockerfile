# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
FROM --platform=$BUILDPLATFORM rust:1.100.1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS build
ARG TARGETARCH
RUN apt-get update \
 && apt-get install -y --no-install-recommends "crossbuild-essential-$TARGETARCH" \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
ARG JOBS=0 MCP_COMMIT=unknown
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    set -eu; [ "$JOBS" = 0 ] || export CARGO_BUILD_JOBS="$JOBS"; \
    case "$TARGETARCH" in amd64) cpu=x86_64 ;; arm64) cpu=aarch64 ;; *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; esac; \
    target=$cpu-unknown-linux-gnu; name=${cpu}_unknown_linux_gnu; \
    export "CC_$name=$cpu-linux-gnu-gcc" "CXX_$name=$cpu-linux-gnu-g++" "AR_$name=$cpu-linux-gnu-ar" \
           "CARGO_TARGET_$(echo "$name" | tr a-z A-Z)_LINKER=$cpu-linux-gnu-gcc"; \
    rustup target add "$target"; \
    MCP_COMMIT="$MCP_COMMIT" CARGO_TARGET_DIR=/build cargo build --release --locked --target "$target" --bin tronsave-mcp; \
    mkdir /out; cp "/build/$target/release/tronsave-mcp" /out/; rm -rf /build

FROM scratch AS binaries
COPY --from=build /out/ /

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG MCP_VERSION MCP_COMMIT MCP_SOURCE=https://github.com/tronsave/tronsave-mcp
LABEL org.opencontainers.image.title=tronsave-mcp \
      org.opencontainers.image.source=$MCP_SOURCE \
      org.opencontainers.image.licenses=MIT \
      org.opencontainers.image.version=$MCP_VERSION \
      org.opencontainers.image.revision=$MCP_COMMIT
COPY --from=build /out/ /usr/local/bin/
WORKDIR /app
ENV NODE_ENV=production
USER 65532:65532
EXPOSE 3000
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 CMD ["tronsave-mcp", "healthcheck"]
ENTRYPOINT ["tronsave-mcp"]
