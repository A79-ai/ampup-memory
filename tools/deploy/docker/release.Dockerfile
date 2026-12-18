# The published image, ghcr.io/a79-ai/ampup-memory: a release's own Linux server binaries, packaged, not compiled
# (the release workflow's `docker` job builds it for linux/amd64 and linux/arm64). Context = a dir holding
#   bin/amd64/, bin/arm64/  the release's ampup-memory-cloud-<target>.tar.gz binary for each platform (the full build:
#                           ONNX Runtime linked in, nothing downloaded at run time), with `memstore`, its name before
#                           the rename, as a link to it
#   doc/                    the archive's LICENSE, NOTICE and THIRD-PARTY-NOTICES.txt
# A platform whose binary is missing fails the build. Locally, from one platform's archive:
#   mkdir -p ctx/bin/arm64 ctx/doc && tar -xzf ampup-memory-cloud-aarch64-unknown-linux-gnu.tar.gz -C ctx/doc
#   mv ctx/doc/ampup-memory ctx/bin/arm64/ && ln -s ampup-memory ctx/bin/arm64/memstore
#   docker buildx build --platform linux/arm64 --load -t ampup-memory:local -f tools/deploy/docker/release.Dockerfile ctx
# The base is glibc and CA certificates, no shell: the server needs glibc 2.39, so the image runs it on any Linux.

# The embedding model, fetched once on the build machine with its own platform's binary (no emulation) and baked in,
# so the image needs no egress to embed (hf-hub cache layout; -L turns its symlinks into files). The model is the
# same file for every platform.
FROM --platform=$BUILDPLATFORM cgr.dev/chainguard/glibc-dynamic:latest-dev AS model
ARG BUILDARCH
USER root
COPY bin/${BUILDARCH}/ampup-memory /tmp/ampup-memory
RUN AMPUP_MEMORY_MODEL_DIR=/fetch /tmp/ampup-memory embed warmup >/dev/null \
    && cp -rL /fetch /models && find /models -name '*.lock' -delete \
    && mkdir /data

FROM cgr.dev/chainguard/glibc-dynamic:latest
ARG TARGETARCH
COPY bin/${TARGETARCH}/ /usr/local/bin/
COPY --from=model /models /models
# The licenses of what the image holds: AmpUp Memory's, the crates and ONNX Runtime it links, and the model.
COPY doc/ /usr/share/doc/memstore/
# The store, owned by the user the server runs as, so a new named volume mounted here is writable.
COPY --from=model --chown=65532:65532 /data /data
ENV AMPUP_MEMORY_MODEL_DIR=/models
LABEL org.opencontainers.image.source="https://github.com/A79-ai/ampup-memory" \
      org.opencontainers.image.description="AmpUp Memory: the ampup-memory server and CLI" \
      org.opencontainers.image.licenses="Apache-2.0"
VOLUME /data
USER nonroot
ENTRYPOINT ["/usr/local/bin/ampup-memory"]
# One person's memory under /data, as `ampup-memory serve --local` on a laptop. It serves without sign-in, so it
# listens on 127.0.0.1 only and refuses any other address: run it with --network host (README, "Docker").
CMD ["serve", "--local", "/data"]
