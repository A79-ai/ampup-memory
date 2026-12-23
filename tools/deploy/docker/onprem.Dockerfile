# The on-prem image, us-docker.pkg.dev/devragapp/onprem/ampup-memory: AmpUp Memory for one VM, the release's server
# binary and embedding model (as release.Dockerfile), the same release's client, which an admin runs the server with
# (`docker exec -it <container> ampup-memory-client ...`: no console, nothing to install), plus a forwarder (socat) that
# lets other containers reach the server's API-key-only port on 8090, under tini. The release workflow's `onprem` jobs
# build it for linux/amd64 and linux/arm64, each on its own platform's runner (the final stage installs packages for the
# target platform).
# Context = a dir holding
#   bin/<arch>/             the release's ampup-memory-cloud-<target>.tar.gz binary, with `memstore` linked to it, and
#                           ampup-memory-client from its ampup-memory-<target>.tar.gz
#   doc/                    the archive's LICENSE, NOTICE and THIRD-PARTY-NOTICES.txt, and onprem-SOURCE-OFFER.txt
#   onprem-entrypoint.sh
# Locally, from one platform's archive:
#   mkdir -p ctx/bin/arm64 ctx/doc && tar -xzf ampup-memory-cloud-aarch64-unknown-linux-gnu.tar.gz -C ctx/doc
#   mv ctx/doc/ampup-memory ctx/bin/arm64/ && ln -s ampup-memory ctx/bin/arm64/memstore
#   tar -xzf ampup-memory-aarch64-unknown-linux-gnu.tar.gz -C ctx/bin/arm64 ampup-memory-client
#   cp tools/deploy/docker/onprem-entrypoint.sh ctx/ && cp tools/deploy/docker/onprem-SOURCE-OFFER.txt ctx/doc/
#   docker buildx build --platform linux/arm64 --load -t ampup-memory-onprem:local -f tools/deploy/docker/onprem.Dockerfile ctx
# Bases are pinned by digest, so a release is rebuilt from what it was first built from: move them on purpose.

FROM --platform=$BUILDPLATFORM cgr.dev/chainguard/glibc-dynamic:latest-dev@sha256:392959e0ab54741a15d22d4ffb262732d1e92e324f39a6268c74c7781c2f222d AS model
ARG BUILDARCH
USER root
COPY bin/${BUILDARCH}/ampup-memory /tmp/ampup-memory
RUN AMPUP_MEMORY_MODEL_DIR=/fetch /tmp/ampup-memory embed warmup >/dev/null \
    && cp -rL /fetch /models && find /models -name '*.lock' -delete && mkdir /data

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:08fde33c72c0d405d41a7176291e445d12572ce9adc8fe494aa0be6e92f826a5
ARG TARGETARCH
RUN apk add --no-cache socat tini libgcc libstdc++ ca-certificates-bundle
COPY bin/${TARGETARCH}/ /usr/local/bin/
COPY --from=model /models /models
# The licenses of what the image holds: AmpUp Memory's, the crates and ONNX Runtime it links, the model, and the
# written offer for the source of the image's GPL and LGPL packages, with the list of every package it installed
# (name, version, license), taken from the image itself.
COPY doc/ /usr/share/doc/memstore/
RUN apk list -I > /usr/share/doc/memstore/IMAGE-PACKAGES.txt
COPY --from=model --chown=65532:65532 /data /data
COPY onprem-entrypoint.sh /usr/local/bin/entrypoint.sh
# The client stays the version the server is, and never looks for another: a customer's container calls out to nothing
# but the model gateway it is given. HOME is the data folder, so a sign-in saved there outlives the container.
ENV AMPUP_MEMORY_MODEL_DIR=/models HOME=/data AMPUP_MEMORY_WRITER_LEASE=off AMPUP_MEMORY_CATALOG_REFRESH_SECS=60 \
    AMPUP_MEMORY_CLIENT_UPDATE=off
LABEL org.opencontainers.image.source="https://github.com/A79-ai/ampup-memory" \
      org.opencontainers.image.description="AmpUp Memory for one VM: server, admin CLI and forwarder in one container" \
      org.opencontainers.image.licenses="Apache-2.0"
VOLUME /data
EXPOSE 8090
USER 65532:65532
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]
CMD ["onprem"]
