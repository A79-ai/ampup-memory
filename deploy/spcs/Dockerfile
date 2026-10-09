# Context = a dir holding only the stripped linux/amd64 binary (see deploy/spcs/README.md).
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY memstore /usr/local/bin/memstore
ENTRYPOINT ["memstore"]
