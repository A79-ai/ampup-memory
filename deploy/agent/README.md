# The deployment agent

`memstore agent` keeps a customer's engine at the version our control plane wants and runs the few
actions the control plane may ask for. It is a process of its own: the engine never upgrades itself.
Like everything else a deployment does, it only calls out. Every 30 seconds, give or take a fifth, it
makes two signed requests. `GET /v1/desired` returns the generation to run: an image tag and digest,
feature flags, and the customer's policy. `GET /v1/actions` returns the actions waiting.

It acts only on what the control plane's own Ed25519 key signed. The key is pinned in the credential
when the deployment enrolls, or given as `MEMSTORE_CONTROL_PLANE_KEY`. With neither, the agent refuses to
start.

`--trust-control-plane-key-on-first-use` (`MEMSTORE_AGENT_TOFU=1`) is an opt-in for credentials
enrolled before the control plane gave its key. With it, the agent takes the key `/v1/whoami` gives and
keeps it in its state. It logs a warning with that key's SHA-256 fingerprint, which you should compare
with the one your control plane publishes. The kept key counts only while the opt-in stays on.

The agent compares whoami's key with the pinned one at start and about every 10 minutes. If they
differ, the agent logs both fingerprints and acts on nothing more.

A payload must also name this deployment and be at most 10 minutes old. A generation older than one the
agent already acted on is never applied.

## On Kubernetes

[`k8s/agent.yaml`](k8s/agent.yaml) has a ServiceAccount and a Role that allow `get` and `patch` on the
engine's one Deployment (`resourceNames`) and nothing else. It also has a small volume for the agent's
state and a one-replica agent Deployment. Change the namespace, names, image and repository to yours,
then `kubectl apply -f deploy/agent/k8s/agent.yaml`.

The agent runs as its own Deployment, not as a sidecar in the engine's pod. Upgrading the engine
replaces the engine's pods, and with a rolling update the old and new pods run side by side, so a
sidecar would be killed mid-rollout and would briefly run twice. Its strategy is `Recreate`, so two
agents never run at once.

| Setting | Meaning |
|---|---|
| `MEMSTORE_DEPLOYMENT_CREDENTIAL` | The credential `memstore deployment enroll` wrote (the engine's own, as a Secret) |
| `MEMSTORE_AGENT_IMAGE_REPOSITORY` (required) | The only repository the engine may run from. The control plane names a tag and a digest, and the agent sets `<repository>:<tag>@<digest>` |
| `MEMSTORE_AGENT_NAMESPACE`, `_DEPLOYMENT`, `_CONTAINER` | The engine's workload (default: the agent's namespace, `memstore`, `memstore`) |
| `MEMSTORE_AGENT_HEALTH_URL` | The engine's health (default `http://<deployment>.<namespace>.svc:8080/healthz`) |
| `MEMSTORE_AGENT_HEALTH_TOKEN_FILE` | An admin key: with the health URL set to the engine's `/telemetry`, the state the exporter would send must say `ok` |
| `MEMSTORE_CONTROL_PLANE_KEY` | The control plane's key (base64), when the credential doesn't pin one |
| `MEMSTORE_AGENT_TOFU` | `1`: with no key pinned, trust whoami's on first use (see above) |
| `MEMSTORE_AGENT_STATE` | The agent's state (default: `agent.state.json` beside the telemetry spool) |
| `MEMSTORE_TELEMETRY_MIRROR` | The engine's telemetry mirror on a volume the agent shares. This lets `drain_spool` and `clear_spool` act |
| `MEMSTORE_AGENT_POLL_SECONDS`, `_ROLLOUT_TIMEOUT_SECONDS`, `_HEALTH_TIMEOUT_SECONDS` | 30, 600, 120 |
| `MEMSTORE_AGENT_TARGET` | `kubernetes`. `cloud-run` and `snowflake` are not built yet |

## An upgrade

1. Outside the customer's windows (UTC, Sunday is day 0, and a window may run past midnight or into
   Sunday), the agent reports `waiting_window` and does nothing.
2. It reports `applying`. In one strategic merge patch it sets the engine container's image and its
   `MEMSTORE_FLAG_<NAME>=1|0` variables, and removes flag variables the generation no longer names.
3. It waits until the rollout is complete: `observedGeneration` has caught up, and every wanted replica
   is updated and available, with no old one left. Then the engine must answer healthy.
4. Then it reports `healthy`. If the rollout times out or stalls (`rollout_timeout`, `rollout_stalled`),
   or the engine isn't healthy (`health_failed`), it patches the previous image and flags back and
   reports `rolled_back` with that code. It doesn't try that generation again; each round it says
   `rolled_back` again until a newer generation comes.

The agent records an upgrade under way before it patches. An agent that restarts part way finishes it
or rolls it back.

## Actions

Only these run, each id at most once. A result that never reached the control plane is sent again,
and the action is not run again. Results are an outcome (`ok`, `failed`, `refused`), a code and counts.
They never include text.

| Kind | What the agent does |
|---|---|
| `restart` | Sets the `kubectl.kubernetes.io/restartedAt` annotation on the pod template |
| `reindex {scope}` | Refused, code `unsupported`: the engine has no admin endpoint for it yet |
| `drain_spool` | Sends the telemetry spool now (counts `sent`, `pending`). This needs `MEMSTORE_TELEMETRY_MIRROR`; without it the action is refused as `unsupported` |
| `clear_spool` | Drops what the spool holds; the mirror keeps its copy (count `cleared`). Same requirement |
| `rotate_key` | `memstore deployment rotate` on the credential. It needs a writable credential that the engine reads too. With a read-only Secret it fails with code `rotate_failed`; rotate by hand and update the Secret |
| `diagnostics` | Counts only: generation, health, remembered actions, replicas wanted, updated and available, and spool size |

The agent refuses any other kind, or arguments that don't match the kind (`unknown_kind`, `bad_args`). It
runs no actions while the customer's policy turns them off.
