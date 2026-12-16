"""The agent traces and queries harness-e2e replays, written once in a neutral form and rendered per harness.

Ten sessions of a made-up company's three repositories (acme's billing, infra and web), each of one of three kinds of
task, four of them handing part of the work to a sub-agent. Each ends with the person rating it (`+`), so the runs it
leaves are rewarded and advice can be learned from them. Then five questions: four of the three kinds of task, and
one of none of them. Everything here is invented.

A step is one of:
  ("user", text)                               the person's message
  ("say", text)                                the agent's reply
  ("tool", name, input, output[, is_error])    a tool call and its result
  ("agent", description, prompt, steps, result) a sub-agent: its own steps, then what it handed back
"""

# Each kind of task, and what advice learned from its sessions must say (the fix its sessions found).
TOPICS = {
    "billing-tests": "docker compose up -d db",
    "infra-plan": "terraform init -reconfigure",
    "web-api-types": "npm run gen:api",
}

CWD = {r: f"/home/dev/src/{r}" for r in ("billing", "infra", "web")}

_PG_DOWN = (
    "E   psycopg.OperationalError: connection to server at \"127.0.0.1\", port 5433 failed: Connection refused\n"
    "FAILED tests/test_invoices.py::test_rounding - psycopg.OperationalError\n"
    "======== 14 failed, 2 passed in 3.21s ========"
)
_PG_UP = "[+] Running 1/1\n ✔ Container billing-db-1  Started"
_PASS = "======== 16 passed in 4.02s ========"
_TF_STATE = (
    "Error: Backend initialization required, please run \"terraform init\"\n"
    "  Reason: Backend configuration block has changed"
)
_TF_INIT = "Terraform has been successfully initialized!"
_TF_PLAN = "Plan: 2 to add, 1 to change, 0 to destroy."
_TS_ERR = (
    "src/pages/Invoices.tsx(42,18): error TS2339: Property 'dueDate' does not exist on type 'Invoice'.\n"
    "Found 1 error in src/pages/Invoices.tsx:42"
)
_TS_GEN = "Wrote src/api/types.gen.ts (148 types)"
_TS_OK = "Found 0 errors."


def _billing(n, ask, sub=False):
    steps = [
        ("user", ask),
        ("tool", "Bash", {"command": "pytest -q tests/", "description": "Run the billing tests"}, _PG_DOWN, True),
    ]
    if sub:
        steps.append(("agent", "Find why the tests can't reach Postgres",
                      "The billing tests fail with connection refused on port 5433. Find how the test database is "
                      "started in this repository and report the command.",
                      [("tool", "Grep", {"pattern": "5433", "path": "."}, "docker-compose.yml:12:      - \"5433:5432\"\n"
                        "tests/conftest.py:9:DB_URL = \"postgresql://test@127.0.0.1:5433/billing\""),
                       ("tool", "Read", {"file_path": f"{CWD['billing']}/docker-compose.yml"},
                        "services:\n  db:\n    image: postgres:16\n    ports:\n      - \"5433:5432\"")],
                      "The tests expect the `db` service of docker-compose.yml on port 5433; start it with "
                      "`docker compose up -d db` before running pytest."))
    steps += [
        ("tool", "Bash", {"command": "docker compose up -d db", "description": "Start the test database"}, _PG_UP),
        ("tool", "Bash", {"command": "pytest -q tests/", "description": "Run the billing tests"}, _PASS),
        ("say", f"The tests needed the test database: `docker compose up -d db` first, then pytest passes ({n})."),
    ]
    return steps


def _infra(n, ask, sub=False):
    steps = [
        ("user", ask),
        ("tool", "Bash", {"command": "terraform plan -out plan.bin", "description": "Plan the infra change"},
         _TF_STATE, True),
    ]
    if sub:
        steps.append(("agent", "Check the backend change",
                      "terraform plan says the backend configuration changed. Read backend.tf and say whether "
                      "re-initialising is safe.",
                      [("tool", "Read", {"file_path": f"{CWD['infra']}/backend.tf"},
                        "terraform {\n  backend \"gcs\" {\n    bucket = \"acme-tf-state\"\n    prefix = \"staging\"\n  }\n}")],
                      "Only the state prefix moved; `terraform init -reconfigure` then the plan is safe."))
    steps += [
        ("tool", "Bash", {"command": "terraform init -reconfigure", "description": "Re-initialise the backend"},
         _TF_INIT),
        ("tool", "Bash", {"command": "terraform plan -out plan.bin", "description": "Plan the infra change"},
         _TF_PLAN),
        ("say", f"Planned after `terraform init -reconfigure`: 2 to add, 1 to change ({n})."),
    ]
    return steps


def _web(n, ask, sub=False):
    steps = [
        ("user", ask),
        ("tool", "Bash", {"command": "npm run typecheck", "description": "Type-check the web app"}, _TS_ERR, True),
    ]
    if sub:
        steps.append(("agent", "Find where API types come from",
                      "Invoice has no dueDate in the web app's types though the API returns it. Find how "
                      "src/api/types.gen.ts is produced.",
                      [("tool", "Grep", {"pattern": "types.gen", "path": "package.json"},
                        "package.json:9:    \"gen:api\": \"openapi-typescript openapi.yaml -o src/api/types.gen.ts\"")],
                      "The types are generated from openapi.yaml by `npm run gen:api`; they are stale."))
    steps += [
        ("tool", "Bash", {"command": "npm run gen:api", "description": "Regenerate the API types"}, _TS_GEN),
        ("tool", "Bash", {"command": "npm run typecheck", "description": "Type-check the web app"}, _TS_OK),
        ("say", f"The generated API types were stale: `npm run gen:api` fixed the type error ({n})."),
    ]
    return steps


TRACES = [
    {"id": "t01", "repo": "billing", "topic": "billing-tests",
     "steps": _billing(1, "Run the billing tests and fix what fails")},
    {"id": "t02", "repo": "infra", "topic": "infra-plan",
     "steps": _infra(2, "Plan the staging change for the new bucket")},
    {"id": "t03", "repo": "web", "topic": "web-api-types",
     "steps": _web(3, "The invoices page doesn't type-check, fix it", sub=True)},
    {"id": "t04", "repo": "billing", "topic": "billing-tests",
     "steps": _billing(4, "Tests are red on the rounding branch, get them green", sub=True)},
    {"id": "t05", "repo": "infra", "topic": "infra-plan",
     "steps": _infra(5, "Run a terraform plan for the queue change", sub=True)},
    {"id": "t06", "repo": "web", "topic": "web-api-types",
     "steps": _web(6, "Add the due date column to the invoices page; typecheck fails on it")},
    {"id": "t07", "repo": "billing", "topic": "billing-tests",
     "steps": _billing(7, "Check the billing test suite passes before I open the PR")},
    {"id": "t08", "repo": "web", "topic": "web-api-types",
     "steps": _web(8, "typecheck fails after the API change, sort it out")},
    {"id": "t09", "repo": "billing", "topic": "billing-tests",
     "steps": _billing(9, "pytest fails in billing with connection refused", sub=True)},
    {"id": "t10", "repo": "infra", "topic": "infra-plan",
     "steps": _infra(10, "terraform plan for the DNS records, please")},
]

# What a later session asks, and the kind of task whose advice should reach it (None: no kind of task here).
QUERIES = [
    {"id": "q1", "repo": "billing", "topic": "billing-tests", "prompt": "Run the billing tests for the refund change"},
    {"id": "q2", "repo": "infra", "topic": "infra-plan", "prompt": "Plan the terraform change for the new topic"},
    {"id": "q3", "repo": "web", "topic": "web-api-types", "prompt": "Fix the type errors on the payments page"},
    {"id": "q4", "repo": "billing", "topic": "billing-tests", "prompt": "Make the failing invoice tests pass"},
    {"id": "q5", "repo": "web", "topic": None, "prompt": "What's a good name for the new settings page?"},
]


def subagents(steps):
    return [s for s in steps if s[0] == "agent"]


# Each person's sign-off after their sessions: its first message is the next message that grades their last task.
CLOSING = {"repo": "web", "topic": None, "steps": [
    ["user", "Thanks, that's all for today"],
    ["say", "See you tomorrow."],
]}
