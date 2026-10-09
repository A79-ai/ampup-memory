# Context = a dir holding only the stripped linux/amd64 binary (see deploy/native/patch.sh).
# Minimal base: glibc + CA certificates, no shell or package manager, runs as non-root (uid 65532).
FROM cgr.dev/chainguard/glibc-dynamic:latest
COPY memstore /usr/local/bin/memstore
USER nonroot
ENTRYPOINT ["/usr/local/bin/memstore"]
