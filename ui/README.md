# memstore UI

A browser for the GKE dev loop's memstores (`deploy/gke`): one per `memstore-*` namespace on the
`my-cluster` cluster. Pick a namespace and a scope, then:

- **Browse** what is remembered as file trees: `sources/` (episodes by where they came from, a source
  `slack:C09:1712.3` at `sources/slack/C09/1712.3`), `entities/` (facts by what they are about, `deal:42`
  at `entities/deal/42`) and, where the scope has compiled any, `skills/` (its routing index and each skill and
  when it applies; from a memstore that compiled per goal, a folder per goal). Open an episode to read its text and the facts drawn from it, an
  entity to see its facts over time and the episodes behind each, or a skill to read it with its AIP step
  graph. It reads memstore's `/browse` (see the repo README, "Browsing memory as a tree").
- **Branch**: what is read is a branch of the scope, main unless picked. A build may compile skills on a
  branch of its own (`memstore compile --branch`), so the picker counts each branch's skills, and on a branch
  with none the page says which have them. A memstore whose `/browse` predates `skills/` (an experiment's
  namespace pinned to an older build) shows them from its MCP `skills` tool instead; it can't list its
  branches, so the branch is typed.
- **Schema**: the memory's schema as cards: the source prefixes its `extract` section reads, the versions
  committed on the branch (with the prefixes each added or dropped), every type with its predicates, the guidance,
  and the raw JSON. It reads `/browse`'s `schema` op.
- **Tools**: call the memory's MCP tools (`search_memory`, `query_memory`, `get_entity`, `get_episode`, and
  any others the server offers) with JSON arguments, and see what an agent would get.

## Run

Needs `kubectl` with access to the cluster (`deploy/gke/setup.sh`) and Node 22.

```bash
cd ui
npm install
npm run dev -- -p 3100        # http://localhost:3100
```

The app's route handlers (`src/app/api/`) run `kubectl` with your credentials: they list the `memstore-*`
namespaces and port-forward to a namespace's `memstore-serve` when it is first read (`src/lib/gke.ts`). The
browser never talks to memstore, and nothing is exposed beyond this machine. You see the namespaces your own
GKE access allows.

| Variable | |
|---|---|
| `MEMSTORE_KUBE_CONTEXT` | the cluster's kubectl context (default `gke_my-project_us-central1_my-cluster`) |

A namespace shows something only while its `memstore-serve` runs a memstore with `/browse` (this branch, or
`main` once merged); one built before says so instead. The dev loop's serve identifies no one and reads any
scope in its catalog (`MEMSTORE_SERVE_ANY_SCOPE`), which the scope picker lists.

Links: `?ns=<namespace>&scope=<scope>&branch=<branch>`, then `#/f/<path>` a folder, `#/e/entities/<type>/<key>`
an entity, `#/s/skills/<slug>` a compiled skill (`…/index` the routing index), `#/x/<episode id>`
an episode, `#/q/<text>` a search, `#/t/<tool>` the Tools tab, `#/c` the Schema tab.

## Vercel

A Vercel project (Root Directory `ui/`) hosts the UI against one memstore, read as the
signed-in person (`MEMSTORE_URL`, `src/lib/auth.ts`). Only `main`
deploys on its own (`vercel.json`): pushes to other branches build nothing, so a PR neither waits on a Vercel
deployment nor reports one. For a preview, push a branch named `preview/<name>`, or run `vercel deploy` in `ui/`.
