# ALFWorld text environment for the 2026-10-31 frozen protocol, rebuilt 2026-11-02 from its archived inputs:
# linux/amd64, Python 3.11, the pinned requirements (requirements.lock.txt, sha256 29a40e0c...), ALFWorld source at
# aaba6870f86c5be6a08a491f32a50b906227bc3e without version control (an editable install, as `pip freeze` recorded it),
# and the asset archives in assets.json, each checked by size and sha256, with every manifest game at /work/<path>.
#
#   docker build --platform linux/amd64 -t alfworld-eval:aaba687-py311 harness/alfworld/shared
#
# The original base image id (sha256:673719e0...) was a local id, not a pullable digest; this pins the amd64 manifest
# of python:3.11-slim as of 2026-10-28 (Python 3.11.18, Debian trixie).
FROM --platform=linux/amd64 python:3.11-slim@sha256:6d10e720318bd84cc3d88af92bb5a47189222e17620a2fd214da6445e4afb679

RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential cmake git ca-certificates \
 && rm -rf /var/lib/apt/lists/*

ARG ALFWORLD_REV=aaba6870f86c5be6a08a491f32a50b906227bc3e
WORKDIR /work
RUN git init -q /tmp/alfworld \
 && git -C /tmp/alfworld fetch -q --depth 1 https://github.com/alfworld/alfworld "$ALFWORLD_REV" \
 && git -C /tmp/alfworld checkout -q FETCH_HEAD \
 && test "$(git -C /tmp/alfworld rev-parse HEAD)" = "$ALFWORLD_REV" \
 && rm -rf /tmp/alfworld/.git \
 && mv /tmp/alfworld "/work/alfworld-$ALFWORLD_REV"

# Exactly the frozen package set: no dependency resolution, then `pip freeze` must equal the lock byte for byte.
COPY requirements.lock.txt /work/requirements.lock.txt
RUN grep -v -e '^#' -e '^-e ' /work/requirements.lock.txt > /tmp/requirements.txt \
 && pip install --no-cache-dir --no-deps -r /tmp/requirements.txt \
 && pip install --no-cache-dir --no-deps -e "/work/alfworld-$ALFWORLD_REV" \
 && pip check \
 && pip freeze > /tmp/freeze.txt \
 && diff /work/requirements.lock.txt /tmp/freeze.txt

# Frozen evaluation inputs, byte for byte from the frozen run (evaluation-v2/), then the assets. The published run's
# manifest.json (sha256 7bc39fa3...) also pinned private inputs; frozen-splits.json keeps its game cohorts and protocol
# settings, which are all the worker and fetch_assets.py read, and is installed at the same path.
COPY frozen-splits.json /work/evaluation-v2/manifest.json
COPY env_worker.py agent-prompt.txt /work/evaluation-v2/
COPY assets.json fetch_assets.py /work/
RUN echo "0d17d7c471890e9376f0b032da96296a585cc2f6b8af704e98216bfc8b6991fb  /work/evaluation-v2/manifest.json" | sha256sum -c - \
 && echo "d5236503c23b239b99d18e68dc55b597aff52cd92bbfb11e11bae35069f56f82  /work/evaluation-v2/env_worker.py" | sha256sum -c - \
 && echo "93afe0a8e2244e0d6e47dcd7d3fa0441c097b8ddf5b226b029760206f5086b3b  /work/evaluation-v2/agent-prompt.txt" | sha256sum -c - \
 && echo "66a0a4245cb7cd8f679c218bda1a6c84255b6f707d9ad0343d685cbc5f3a1d4a  /work/assets.json" | sha256sum -c - \
 && python /work/fetch_assets.py

CMD ["sleep", "infinity"]
