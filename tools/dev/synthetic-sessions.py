#!/usr/bin/env python3
"""Writes made-up Claude Code sessions for screenshots and demos of Memory Replay and the Studio.

    python3 tools/dev/synthetic-sessions.py OUT_DIR
    CLAUDE_CONFIG_DIR=OUT_DIR AMPUP_MEMORY_CONFIG_DIR=$(mktemp -d) \
        ampup-memory-client index --report-only --notes 0 --days 14

OUT_DIR gets `projects/<dir>/<session>.jsonl` in the shape Claude Code writes and `index` reads: two weeks of
sessions across three made-up repositories of a made-up company (acme's billing, web and infra), ending today, with
the repeats a real team's sessions have: the same files read again, the same failing command and error, the same
docs page and search, the same sub-agent question. Everything in them is invented here; nothing is read from this
machine. The checkouts (`/home/dev/src/<repo>`) don't exist, so a repository is named by its directory.

For the Studio's Advice, Traces and Skills pages it also writes what those need, all as invented as the sessions:

- `runs/<person>.jsonl`: rewarded runs of four kinds of task the sessions show (the billing tests, a Terraform plan,
  the web's API types, invoice rounding), each kind right and wrong, from three made-up people, for advice to learn
  from: `ampup-memory runs load org OUT_DIR/runs/<person>.jsonl --as <person> --local STORE` with the server
  stopped, then `ampup-memory advice org --local STORE` (a team note needs runs of three people).
- `skills/v1/billing-release-check/SKILL.md` and `skills/v2/...`: two versions of a team skill that leaves out
  starting the test database, for `ampup-memory-client skills push OUT_DIR/skills/v1 --share org` (then `v2`).
  The last sessions below load it (a `Skill` call): where the agent follows it, the tests can't reach Postgres and
  the person says so, which is what a review of the skill (`/skills/review {op: "review", skill}`) reads.
"""

import argparse
import json
import random
import uuid
from datetime import datetime, timedelta, timezone
from pathlib import Path

RNG = random.Random(7)
VERSION = "2.1.31"
MODEL = "claude-sonnet-4-5"
CWD = {r: f"/home/dev/src/{r}" for r in ("billing", "web", "infra")}


# --- What the made-up repositories hold -------------------------------------------------------------------------


def py_module(doc, imports, names, about):
    """A Python module of `names` functions, each a few dozen lines, about `about`."""
    out = [f'"""{doc}"""', "", *imports, "", ""]
    for i, name in enumerate(names):
        out += [
            f"def {name}(invoice: Invoice, *, at: datetime | None = None) -> Decimal:",
            f'    """{about[i % len(about)]}"""',
            "    at = at or utcnow()",
            "    total = Decimal(\"0\")",
            "    for line in invoice.lines:",
            "        if line.voided_at and line.voided_at <= at:",
            "            continue",
            "        amount = line.unit_amount * line.quantity",
            "        if line.discount:",
            "            amount -= (amount * line.discount.percent / 100).quantize(CENT, rounding=ROUND_HALF_EVEN)",
            "        total += amount",
            f"    log.debug(\"{name}\", invoice=invoice.id, total=str(total))",
            "    return total.quantize(CENT, rounding=ROUND_HALF_EVEN)",
            "",
            "",
        ]
    return "\n".join(out)


BILLING_ABOUT = [
    "Sum of the invoice's lines that are still live at `at`.",
    "What the customer owes for the part of the period they used.",
    "Credit for the unused part of the old plan on an upgrade.",
    "Tax per line, by the customer's tax region, rounded per line.",
    "Amount due after credits and payments already applied.",
]
FILES = {
    ("billing", "src/billing/invoices.py"): py_module(
        "Invoices: building, finalizing and voiding them, and the amounts on them.",
        [
            "from datetime import datetime",
            "from decimal import ROUND_HALF_EVEN, Decimal",
            "",
            "import structlog",
            "",
            "from billing.db import tx",
            "from billing.models import Invoice, InvoiceLine, Plan, Subscription",
            "from billing.time import utcnow",
            "",
            "CENT = Decimal(\"0.01\")",
            "log = structlog.get_logger(__name__)",
        ],
        [
            "subtotal", "prorated_amount", "upgrade_credit", "line_tax", "amount_due", "finalize", "void_lines",
            "apply_credit_notes", "next_invoice_preview", "usage_charges", "minimum_commit_topup", "seat_delta",
            "trial_adjustment", "dunning_fee", "rounding_residue", "carry_forward", "late_fee", "refund_preview",
        ],
        BILLING_ABOUT,
    ),
    ("billing", "src/billing/proration.py"): py_module(
        "Proration: what a change of plan in the middle of a period costs, to the cent.",
        [
            "from datetime import datetime",
            "from decimal import ROUND_HALF_EVEN, Decimal",
            "",
            "from billing.models import Invoice, Plan",
            "from billing.time import utcnow, seconds_between",
            "",
            "CENT = Decimal(\"0.01\")",
        ],
        ["used_fraction", "unused_fraction", "prorate_upgrade", "prorate_downgrade", "prorate_seats", "period_bounds",
         "anchor_day", "credit_line"],
        BILLING_ABOUT,
    ),
    ("billing", "tests/test_proration.py"): py_module(
        "Proration cases from the pricing spec, one per row of its table.",
        ["import pytest", "from decimal import Decimal", "", "from billing.proration import *",
         "from tests.factories import invoice_on"],
        [f"test_case_{n}" for n in range(1, 15)],
        ["Upgrade on day 15 of a 30-day month.", "Downgrade a day before renewal.", "Seat change twice in a period."],
    ),
    ("billing", "CONTRIBUTING.md"): "\n".join(
        [
            "# Contributing to billing",
            "",
            "## Running the tests",
            "",
            "The tests need Postgres 16 on port 5433 (not 5432, so it doesn't clash with a local one):",
            "",
            "    docker compose up -d db",
            "    make test",
            "",
            "`make test` runs `pytest -x` with `DATABASE_URL=postgresql://billing:billing@127.0.0.1:5433/billing_test`.",
            "",
            "## Money",
            "",
            "- Every amount is a `Decimal`, never a float.",
            "- Round once, per line, with `ROUND_HALF_EVEN` (banker's rounding): finance reconciles against it.",
            "- Proration is by the second, from the period's anchor, not by the day.",
            "",
            "## Deploying",
            "",
            "Deploys go out from CI only: `./deploy.sh billing` on a merge to main. Never from a laptop, and not on",
            "Fridays after 2pm.",
        ]
        + ["", "## Layout", ""]
        + [f"- `src/billing/{m}.py`: {d}" for m, d in [
            ("invoices", "building, finalizing and voiding invoices"), ("proration", "plan changes mid-period"),
            ("tax", "tax per line by region"), ("dunning", "retries and reminders for failed payments"),
            ("webhooks", "the payment provider's events, idempotent by event id"), ("models", "SQLAlchemy models"),
        ]] * 6
    ),
    ("web", "app/checkout/InvoiceSummary.tsx"): "\n".join(
        [
            "'use client';",
            "",
            "import { formatMoney } from '@/lib/money';",
            "import type { Invoice } from '@/lib/api/types';",
            "import { useInvoice } from '@/lib/api/hooks';",
            "",
            "export function InvoiceSummary({ id }: { id: string }) {",
            "  const { data: invoice, isLoading } = useInvoice(id);",
            "  if (isLoading || !invoice) return <SummarySkeleton />;",
            "  return (",
            "    <section className=\"rounded-lg border p-6\">",
        ]
        + [
            f"      <Row label=\"{label}\" value={{formatMoney(invoice.{field}, invoice.currency)}} />"
            for label, field in [("Subtotal", "subtotal"), ("Tax", "tax"), ("Credits", "credits"),
                                 ("Amount due", "amount_due"), ("Paid", "amount_paid")] * 14
        ]
        + ["    </section>", "  );", "}"]
    ),
    ("web", "lib/api/types.ts"): "\n".join(
        ["// Generated from billing's OpenAPI schema: `npm run gen:api`. Do not edit by hand.", ""]
        + [
            f"export interface {name} {{\n  id: string;\n  created_at: string;\n"
            + "".join(f"  {f}: number;\n" for f in fields)
            + "  currency: 'usd' | 'eur' | 'gbp';\n}\n"
            for name, fields in [
                ("Invoice", ["subtotal", "tax", "credits", "amount_due", "amount_paid"]),
                ("InvoiceLine", ["unit_amount", "quantity", "amount"]),
                ("CreditNote", ["amount", "remaining"]),
                ("Subscription", ["seats", "period_start", "period_end"]),
            ]
            * 8
        ]
    ),
    ("infra", "modules/billing/main.tf"): "\n".join(
        [
            "module \"billing_db\" {",
            "  source            = \"../postgres\"",
            "  name              = \"billing\"",
            "  instance_class    = var.db_instance_class",
            "  multi_az          = true",
            "  backup_retention  = 14",
            "}",
            "",
        ]
        + [
            f"resource \"aws_ecs_service\" \"billing_{svc}\" {{\n  name            = \"billing-{svc}\"\n"
            f"  cluster         = var.cluster_id\n  desired_count   = var.{svc}_count\n"
            f"  task_definition = aws_ecs_task_definition.billing_{svc}.arn\n}}\n"
            for svc in ["api", "worker", "webhooks", "dunning", "scheduler"] * 6
        ]
    ),
}


def numbered(text):
    """A file as Claude Code's Read returns it: each line numbered."""
    return "\n".join(f"{n:>6}\t{line}" for n, line in enumerate(text.split("\n"), 1))


PG_DOWN = (
    'psycopg.OperationalError: connection failed: connection to server at "127.0.0.1", port 5433 failed: '
    "Connection refused\n\tIs the server running on that host and accepting TCP/IP connections?\n\n"
    + "\n".join(
        f"tests/{t}.py:{12 + i} in {t}\n    with tx() as db:\nsrc/billing/db.py:41 in tx\n"
        f"    conn = pool.getconn()\n.venv/lib/python3.12/site-packages/psycopg_pool/pool.py:202 in getconn\n"
        f"    raise PoolTimeout(...)"
        for i, t in enumerate(["test_invoices", "test_proration", "test_tax", "test_dunning", "test_webhooks"] * 4)
    )
    + "\n=========== short test summary info ===========\nERROR tests/test_invoices.py - "
    "psycopg.OperationalError\n!!!!!!!!!! stopping after 1 failures !!!!!!!!!!\n1 error in 2.41s"
)
TESTS_PASS = (
    "============================= test session starts ==============================\n"
    "platform linux -- Python 3.12.7, pytest-8.3.3, pluggy-1.5.0\nrootdir: /home/dev/src/billing\ncollected 214 items\n\n"
    + "\n".join(f"tests/test_{m}.py {'.' * RNG.randint(12, 40)} [{p:>3}%]" for m, p in [
        ("invoices", 18), ("proration", 41), ("tax", 57), ("dunning", 71), ("webhooks", 88), ("models", 100)])
    + "\n\n============================= 214 passed in 38.12s =============================="
)
TSC_ERR = (
    "app/checkout/InvoiceSummary.tsx(42,58): error TS2339: Property 'amountDue' does not exist on type 'Invoice'.\n"
    + "\n".join(f"app/{p}.tsx({n},{c}): error TS2339: Property 'amountDue' does not exist on type 'Invoice'."
                for p, n, c in [("account/billing/page", 88, 31), ("account/billing/History", 17, 44),
                                ("checkout/Confirm", 63, 22)] * 3)
    + "\n\nFound 10 errors in 4 files.\n\nErrors  Files\n     2  app/checkout/InvoiceSummary.tsx:42\n"
    + "\n".join("     " + "x" * 60 for _ in range(10))
)
TF_LOCK = (
    "Error: Error acquiring the state lock\n\nError message: ConditionalCheckFailedException: The conditional "
    "request failed\nLock Info:\n  ID:        7f3a2c1e-5b9d-4e8a-a1c2-0d9e8f7b6a54\n  Path:      acme-tf-state/billing/"
    "terraform.tfstate\n  Operation: OperationTypePlan\n  Who:       ci@runner-14\n  Version:   1.9.8\n  Created:   "
    "2026-11-30 09:12:44.518 +0000 UTC\n\nTerraform acquires a state lock to protect the state from being written\n"
    "by multiple users at the same time. Please resolve the issue above and try again. For most commands, you can\n"
    "disable locking with the \"-lock=false\" flag, but this is not recommended.\n" * 3
)
TF_PLAN = (
    "Refreshing state...\n"
    + "\n".join(f"module.billing.aws_ecs_service.billing_{s}: Refreshing state... [id=arn:aws:ecs:us-east-1:"
                f"000000000000:service/main/billing-{s}]" for s in ["api", "worker", "webhooks", "dunning"] * 5)
    + "\n\nTerraform will perform the following actions:\n\n  # module.billing.aws_ecs_service.billing_worker will "
    "be updated in-place\n  ~ resource \"aws_ecs_service\" \"billing_worker\" {\n      ~ desired_count = 2 -> 4\n    }"
    "\n\nPlan: 0 to add, 1 to change, 0 to destroy."
)
DECIMAL_DOC = (
    "The decimal module provides support for fast correctly rounded decimal floating-point arithmetic.\n\n"
    "Rounding modes:\n- ROUND_HALF_EVEN: round to nearest with ties going to nearest even integer (banker's "
    "rounding). This is the default for new contexts.\n- ROUND_HALF_UP: round to nearest with ties going away from "
    "zero.\n- ROUND_DOWN: round towards zero.\n\nquantize(exp, rounding=None): Return a value equal to the first "
    "operand after rounding and having the exponent of the second operand. Decimal('7.325').quantize(Decimal('.01'), "
    "rounding=ROUND_DOWN) gives Decimal('7.32').\n" * 14
)
SEARCH_RESULTS = "\n".join(
    f"{n}. {t}\n   {u}\n   {s}"
    for n, (t, u, s) in enumerate(
        [
            ("Banker's rounding in Python: Decimal and ROUND_HALF_EVEN", "https://docs.python.org/3/library/decimal.html",
             "Use quantize with ROUND_HALF_EVEN to round half to even, as most accounting systems expect."),
            ("Rounding money correctly: per line or per invoice?", "https://example.org/blog/rounding-money",
             "Round each line once; rounding the total separately leaves a residue of a cent."),
            ("Proration by the second vs by the day", "https://example.org/blog/proration",
             "Prorating by the second avoids off-by-one-day errors at month boundaries and DST changes."),
        ]
        * 5,
        1,
    )
)
ISSUE = json.dumps(
    {
        "identifier": "BIL-142",
        "title": "Upgrade mid-month charges a cent too much",
        "state": "In Progress",
        "description": "A customer upgraded from Team to Business on day 15 of a 30-day month and was charged "
        "$412.51 where finance expected $412.50. Proration rounds the credit and the charge separately "
        "(ROUND_HALF_UP) and the residue lands on the invoice. Finance reconciles with banker's rounding "
        "per line.\n\nAcceptance: one rounding per line, ROUND_HALF_EVEN; a test per row of the pricing "
        "spec's proration table.",
        "comments": [{"body": "Repro on staging: invoice in_8KQ2 for the test org, plan change at 2026-11-15T00:00Z. "
                              "Expected 412.50."}] * 4,
    },
    indent=2,
)
AGENT_ANSWER = (
    "Proration is computed in two places:\n\n1. `src/billing/proration.py` - `prorate_upgrade()` (line 42) computes "
    "the used fraction by the second from the period anchor, then the credit for the unused part of the old plan "
    "and the charge for the new one, each quantized with ROUND_HALF_UP.\n2. `src/billing/invoices.py` - "
    "`upgrade_credit()` (line 88) calls it and adds the two as separate invoice lines.\n\nThe tests are in "
    "`tests/test_proration.py`; cases 1-14 follow the pricing spec's table. The cent of difference comes from "
    "rounding the credit and the charge separately.\n" * 4
)
GREP_HITS = "\n".join(
    f"src/billing/{f}.py:{n}:    {code}"
    for f, n, code in [
        ("proration", 42, "def prorate_upgrade(invoice: Invoice, *, at: datetime | None = None) -> Decimal:"),
        ("proration", 77, "def prorate_downgrade(invoice: Invoice, *, at: datetime | None = None) -> Decimal:"),
        ("invoices", 88, "    credit = prorate_upgrade(invoice, at=at)"),
        ("invoices", 131, "    charge = prorate_upgrade(new_invoice, at=at)"),
        ("webhooks", 210, "    # plan changes arrive here first; prorate_upgrade runs in the worker"),
    ]
    * 6
)


# --- The sessions -----------------------------------------------------------------------------------------------


def read(path):
    return ("Read", {"file_path": None, "_path": path}, None, False)


def bash(cmd, out, err=False, desc=""):
    inp = {"command": cmd}
    if desc:
        inp["description"] = desc
    return ("Bash", inp, out, err)


def edit(path, old, new):
    return ("Edit", {"file_path": None, "_path": path, "old_string": old, "new_string": new},
            "The file has been updated.", False)


FETCH_DECIMAL = ("WebFetch", {"url": "https://docs.python.org/3/library/decimal.html",
                              "prompt": "How do ROUND_HALF_EVEN and quantize work for currency?"}, DECIMAL_DOC, False)
SEARCH_ROUNDING = ("WebSearch", {"query": "python decimal banker's rounding per invoice line"}, SEARCH_RESULTS, False)
LINEAR = ("mcp__linear__get_issue", {"id": "BIL-142"}, ISSUE, False)
AGENT = ("Task", {"description": "Find where proration is computed",
                  "prompt": "Find every place billing computes proration and how it rounds.",
                  "subagent_type": "Explore"}, AGENT_ANSWER, False)
GREP = ("Grep", {"pattern": "prorate_upgrade", "path": "/home/dev/src/billing/src"}, GREP_HITS, False)
TESTS_DOWN = bash("make test", PG_DOWN, True, "Run the test suite")
DB_UP = bash("docker compose up -d db", "[+] Running 2/2\n ✔ Network billing_default  Created\n ✔ Container billing-db-1  Started")
TESTS_OK = bash("make test", TESTS_PASS, False, "Run the test suite")

# (repo, day offset back from today, hour, [steps]); a step is ("user", text), ("say", text) or a tool call.
SESSIONS = [
    ("billing", 13, 9.5, [
        ("user", "BIL-142: an upgrade mid-month charges a cent too much. Can you find why?"),
        LINEAR, ("say", "Let me look at how the proration is computed."),
        AGENT, read("src/billing/proration.py"), read("src/billing/invoices.py"), TESTS_DOWN,
        ("say", "The tests can't reach Postgres on 5433. CONTRIBUTING says to start it with docker compose."),
        read("CONTRIBUTING.md"), DB_UP, TESTS_OK,
        ("say", "The credit and the charge are each rounded with ROUND_HALF_UP and added as two lines, so a half "
                "cent lands on the invoice twice. Finance reconciles with banker's rounding per line."),
    ]),
    ("web", 13, 14.2, [
        ("user", "The checkout summary should show credits applied. Add a row."),
        read("app/checkout/InvoiceSummary.tsx"), read("lib/api/types.ts"),
        edit("app/checkout/InvoiceSummary.tsx", "<Row label=\"Tax\"", "<Row label=\"Credits\""),
        bash("npm run lint", "✔ No ESLint warnings or errors\n" + "info  - Linting and checking validity of types ...\n" * 30),
        ("say", "Added a Credits row to the checkout summary, between Tax and Amount due."),
    ]),
    ("billing", 12, 10.1, [
        ("user", "Fix BIL-142: round once per line with ROUND_HALF_EVEN, and add tests for each row of the spec table."),
        LINEAR, read("src/billing/proration.py"), read("src/billing/invoices.py"), FETCH_DECIMAL, SEARCH_ROUNDING,
        edit("src/billing/proration.py", "rounding=ROUND_HALF_UP", "rounding=ROUND_HALF_EVEN"),
        read("tests/test_proration.py"), TESTS_DOWN, DB_UP, TESTS_OK,
        ("user", "Don't round the credit separately, fold it into the line before quantizing."),
        edit("src/billing/invoices.py", "credit = prorate_upgrade(invoice, at=at)", "net = charge - credit"),
        TESTS_OK,
        ("say", "Proration now nets the credit against the charge and quantizes once per line with ROUND_HALF_EVEN. "
                "All 214 tests pass, including the 14 spec cases."),
    ]),
    ("infra", 12, 16.0, [
        ("user", "Scale the billing worker to 4 tasks."),
        read("modules/billing/main.tf"), bash("terraform plan -target=module.billing", TF_LOCK, True),
        ("say", "The state is locked by a CI plan that started at 09:12. Waiting for it rather than forcing the unlock."),
        bash("terraform plan -target=module.billing", TF_PLAN),
        ("say", "Plan: 1 to change (billing_worker desired_count 2 -> 4). Ready for review."),
    ]),
    ("billing", 11, 11.3, [
        ("user", "Review the dunning retry schedule: we retry failed payments too often on weekends."),
        read("src/billing/invoices.py"), GREP, read("CONTRIBUTING.md"), TESTS_DOWN, DB_UP, TESTS_OK,
        ("say", "Retries run every 6 hours regardless of day. Proposed: skip Saturday and Sunday, retry Monday 09:00 "
                "in the customer's time zone."),
    ]),
    ("web", 10, 9.8, [
        ("user", "Billing renamed amountDue to amount_due in the API. Regenerate the types and fix the build."),
        bash("npm run gen:api", "Generated lib/api/types.ts from http://localhost:8000/openapi.json (4 schemas)\n" * 12),
        bash("npx tsc --noEmit", TSC_ERR, True),
        read("app/checkout/InvoiceSummary.tsx"), read("lib/api/types.ts"),
        edit("app/checkout/InvoiceSummary.tsx", "invoice.amountDue", "invoice.amount_due"),
        bash("npx tsc --noEmit", "", False),
        ("say", "Regenerated the types and replaced amountDue with amount_due in 4 files; tsc passes."),
    ]),
    ("billing", 9, 15.4, [
        ("user", "Add a late fee line for invoices more than 30 days overdue. 1.5%, capped at $50."),
        read("src/billing/invoices.py"), read("src/billing/proration.py"), FETCH_DECIMAL, TESTS_DOWN, DB_UP,
        edit("src/billing/invoices.py", "def late_fee(", "def late_fee(  # 1.5%, capped at 50"), TESTS_OK,
        ("say", "Added late_fee(): 1.5% of the amount due after 30 days, capped at $50, rounded once with "
                "ROUND_HALF_EVEN. Tests pass."),
    ]),
    ("web", 8, 13.6, [
        ("user", "The account billing history page is blank for customers with credit notes."),
        read("lib/api/types.ts"), read("app/checkout/InvoiceSummary.tsx"), bash("npx tsc --noEmit", TSC_ERR, True),
        ("say", "Same type error as before: History.tsx still reads amountDue. The API names it amount_due."),
        edit("app/account/billing/History.tsx", "amountDue", "amount_due"),
        ("say", "Fixed: History.tsx read amountDue, which the API renamed amount_due, so every row was undefined."),
    ]),
    ("billing", 7, 10.0, [
        ("user", "Why did the webhook for a refunded invoice run twice yesterday?"),
        read("src/billing/invoices.py"), AGENT, GREP,
        ("say", "The handler is idempotent by event id, but the refund path re-enqueues with a new id. Proposed fix: "
                "key the refund job on the provider's event id."),
    ]),
    ("infra", 6, 11.2, [
        ("user", "Bump the billing database backup retention to 30 days."),
        read("modules/billing/main.tf"), bash("terraform plan -target=module.billing", TF_LOCK, True),
        ("say", "Locked again by a CI run. Asked in #infra; it finished, plan again."),
        bash("terraform plan -target=module.billing", TF_PLAN),
        ("say", "backup_retention 14 -> 30 on billing_db. Plan clean otherwise."),
    ]),
    ("billing", 6, 15.9, [
        ("user", "Seat changes twice in one period produce two credit lines. Should be one."),
        read("src/billing/proration.py"), read("src/billing/invoices.py"), read("tests/test_proration.py"),
        SEARCH_ROUNDING, TESTS_DOWN, DB_UP, TESTS_OK,
        ("say", "prorate_seats now merges seat changes in a period into one net line, quantized once."),
    ]),
    ("web", 5, 10.4, [
        ("user", "Add a 'Download PDF' button to each invoice in the billing history."),
        read("app/checkout/InvoiceSummary.tsx"), read("lib/api/types.ts"),
        bash("npm run build", "Creating an optimized production build ...\n" + "✓ Compiled successfully\n" * 40),
        ("say", "Added the button; it links to /api/invoices/{id}/pdf, which billing already serves."),
    ]),
    ("billing", 4, 9.2, [
        ("user", "Finance says the November invoices for annual plans are a cent off again. Check BIL-142's fix covers annual."),
        LINEAR, read("src/billing/proration.py"), read("src/billing/invoices.py"), AGENT, FETCH_DECIMAL,
        TESTS_DOWN, DB_UP, TESTS_OK,
        ("say", "The fix covers annual plans too; the cent comes from tax, which still rounds the invoice total. "
                "line_tax should round per line like the rest."),
    ]),
    ("billing", 3, 14.0, [
        ("user", "Make line_tax round per line with ROUND_HALF_EVEN, same as proration."),
        read("src/billing/invoices.py"), read("CONTRIBUTING.md"), GREP, TESTS_DOWN, DB_UP,
        edit("src/billing/invoices.py", "rounding=ROUND_HALF_UP", "rounding=ROUND_HALF_EVEN"), TESTS_OK,
        ("say", "line_tax now quantizes each line with ROUND_HALF_EVEN; the invoice total is the sum of rounded lines."),
    ]),
    ("infra", 2, 10.5, [
        ("user", "Add an alarm when the billing worker's queue is older than 10 minutes."),
        read("modules/billing/main.tf"), bash("terraform plan -target=module.billing", TF_LOCK, True),
        bash("terraform plan -target=module.billing", TF_PLAN),
        ("say", "Added a CloudWatch alarm on the queue's oldest message age > 600s, paging billing on-call."),
    ]),
    ("web", 1, 11.0, [
        ("user", "Show the late fee as its own row in the checkout summary."),
        read("app/checkout/InvoiceSummary.tsx"), read("lib/api/types.ts"), bash("npx tsc --noEmit", TSC_ERR, True),
        edit("app/checkout/Confirm.tsx", "amountDue", "amount_due"),
        ("say", "Added a Late fee row; Confirm.tsx still read amountDue, fixed it too."),
    ]),
    ("billing", 1, 16.3, [
        ("user", "Write the release note for the rounding fixes (BIL-142 and the tax follow-up)."),
        LINEAR, read("src/billing/invoices.py"), read("src/billing/proration.py"),
        ("say", "Release note: invoices now round each line once with banker's rounding (ROUND_HALF_EVEN), so "
                "proration, credits and tax no longer leave a cent of difference."),
    ]),
    ("billing", 0, 9.7, [
        ("user", "Run the full test suite before I cut the release."),
        read("CONTRIBUTING.md"), TESTS_DOWN, DB_UP, TESTS_OK,
        ("say", "214 passed. (The suite needs the db container: docker compose up -d db.)"),
    ]),
]

# The team's release-check skill, loaded by name, and the sessions that loaded it: following it runs the tests before
# the database is up.
SKILL_NAME = "billing-release-check"
LOAD_SKILL = ("Skill", {"skill": SKILL_NAME}, f"Launching skill: {SKILL_NAME}", False)
TAG = bash("git tag v2026.12.1 && git push origin v2026.12.1",
           "To github.com:acme/billing.git\n * [new tag]         v2026.12.1 -> v2026.12.1")
SESSIONS += [
    ("billing", 10, 16.6, [
        ("user", "Run the release check for billing."),
        LOAD_SKILL, ("say", "Following billing-release-check: pull main, then make test."), TESTS_DOWN,
        ("user", "The tests need Postgres. Start the db container first (docker compose up -d db). The release "
                 "check skill should say that."),
        DB_UP, TESTS_OK, bash("make lint", "ruff check src tests\nAll checks passed!"),
        ("say", "With the db container up, 214 passed and lint is clean. Ready to tag."),
    ]),
    ("billing", 8, 11.1, [
        ("user", "Release check for billing please, then tag it."),
        LOAD_SKILL, read("CONTRIBUTING.md"), DB_UP, TESTS_OK, bash("make lint", "All checks passed!"), TAG,
        ("say", "CONTRIBUTING says the suite needs the db container, so I started it first. 214 passed; tagged "
                "v2026.12.1."),
    ]),
    ("billing", 5, 15.2, [
        ("user", "Run the billing release check before the 2026.12 release."),
        LOAD_SKILL, TESTS_DOWN, ("say", "make test failed: psycopg can't connect to 127.0.0.1:5433."),
        ("user", "Again: docker compose up -d db before make test. Every time."),
        DB_UP, TESTS_OK, ("say", "214 passed once the db container was up."),
    ]),
    ("billing", 2, 9.4, [
        ("user", "Release check for billing."),
        LOAD_SKILL, TESTS_DOWN,
        ("say", "The suite can't reach Postgres on 5433: the skill's steps don't start it."),
        ("user", "Right, start the db container. Then finish the checklist."),
        DB_UP, TESTS_OK, bash("make lint", "All checks passed!"),
        ("say", "Tests and lint pass. CHANGELOG updated; ready to tag."),
    ]),
    ("billing", 0, 13.5, [
        ("user", "Run the release check and tag v2026.12.1."),
        LOAD_SKILL, DB_UP, TESTS_OK, bash("make lint", "All checks passed!"), TAG,
        ("say", "Started the db container, 214 passed, lint clean, tagged v2026.12.1."),
    ]),
]

SKILL_V1 = f"""---
name: {SKILL_NAME}
description: Check acme/billing is ready to release, then tag it.
---

# Billing release check

Run this before tagging a billing release.

1. `git switch main && git pull`.
2. `make test`: every test must pass.
3. `make lint`.
4. Add the release's entry to `CHANGELOG.md`.
5. Tag `vYYYY.MM.N` and push the tag: `git tag v2026.12.1 && git push origin v2026.12.1`.
"""
SKILL_V2 = SKILL_V1.replace(
    "3. `make lint`.\n",
    "3. `make lint`.\n4. `make migrations-check`: no migration may be missing.\n",
).replace("4. Add the release's", "5. Add the release's").replace("5. Tag `vYYYY", "6. Tag `vYYYY")

# --- Runs, for advice to learn from -----------------------------------------------------------------------------

PEOPLE = ["amy@example.com", "ben@example.com", "chen@example.com"]
# Each kind of task: the ways it is asked, then a right run and a wrong one (trace, outcome, reason).
RUNS = [
    (
        ["Run the billing test suite", "Run the billing tests before a release", "Run make test in acme/billing"],
        ("$ docker compose up -d db\n ✔ Container billing-db-1  Started\n$ make test\n214 passed in 38.12s",
         "214 passed", "The suite ran against the db container and passed."),
        ("$ make test\npsycopg.OperationalError: connection to server at \"127.0.0.1\", port 5433 failed: "
         "Connection refused\n1 error in 2.41s\nReported the suite as broken.",
         "tests could not run", "Ran make test without the db container; Postgres on 5433 was down."),
    ),
    (
        ["Plan a Terraform change to the billing module", "terraform plan for module.billing",
         "Change the billing ECS service in acme/infra"],
        ("$ terraform plan -target=module.billing\nError acquiring the state lock (Who: ci@runner-14)\nWaited for "
         "the CI plan to finish, then planned again.\nPlan: 0 to add, 1 to change, 0 to destroy.",
         "clean plan", "Waited for CI's lock instead of breaking it."),
        ("$ terraform plan -target=module.billing\nError acquiring the state lock (Who: ci@runner-14)\n$ terraform "
         "force-unlock 7f3a2c1e\n$ terraform apply\nCI's apply then failed: the state had changed under it.",
         "state conflict with CI", "Forced the unlock while CI held it; CI's run broke."),
    ),
    (
        ["Update the web app's API types after a billing API change", "Fix the web build after billing renamed a field",
         "Regenerate lib/api/types.ts in acme/web"],
        ("$ npm run gen:api\nGenerated lib/api/types.ts (4 schemas)\n$ npx tsc --noEmit\n4 errors: amountDue\nRenamed "
         "the usages to amount_due.\n$ npx tsc --noEmit\nclean", "tsc clean",
         "Regenerated the types from the schema, then fixed the usages tsc found."),
        ("Edited lib/api/types.ts by hand: amountDue -> amount_due.\n$ npx tsc --noEmit\nclean\nThe next "
         "npm run gen:api overwrote the edit and the build broke again.", "build broke again",
         "lib/api/types.ts is generated; a hand edit is lost on the next gen:api."),
    ),
    (
        ["Fix how billing rounds an invoice amount", "Change rounding in billing's invoices",
         "Make billing's proration round correctly"],
        ("Quantized each line once with ROUND_HALF_EVEN and summed the rounded lines.\n$ make test\n214 passed, "
         "including the pricing spec's 14 cases.", "invoices match finance", "Per-line banker's rounding, as finance reconciles."),
        ("Rounded the invoice total with ROUND_HALF_UP after summing the lines.\n$ make test\n2 failed: "
         "test_proration case 7 and 11 off by 0.01.", "a cent off", "Rounded the total, not each line, and half up."),
    ),
]


def runs_by_person():
    """Twelve runs of each kind, the three people taking turns; three of each kind went wrong, one per person."""
    out = {p: [] for p in PEOPLE}
    for asks, right, wrong in RUNS:
        for k in range(12):
            trace, outcome, reason = wrong if k in (1, 5, 9) else right
            out[PEOPLE[k % 3]].append({"task": asks[(k // 3) % len(asks)], "trace": trace, "outcome": outcome,
                                       "reward": -1 if k in (1, 5, 9) else 1, "reason": reason})
    return out


def own_diff(repo, n):
    """A session's own `git diff`: a stretch of one of its repository's files, as changed lines."""
    files = [(p, t) for (r, p), t in FILES.items() if r == repo]
    path, text = files[n % len(files)]
    lines = text.split("\n")
    at = (n * 37) % max(1, len(lines) - 160)
    hunk = lines[at:at + 160]
    return (f"diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -{at + 1},{len(hunk)} +{at + 1},"
            f"{len(hunk)} @@\n" + "\n".join(("+" if i % 9 == 4 else " ") + l for i, l in enumerate(hunk)))


# --- Claude Code's transcript lines -----------------------------------------------------------------------------


def write_session(root, repo, start, steps):
    sid = str(uuid.UUID(int=RNG.getrandbits(128), version=4))
    cwd = CWD[repo]
    lines, parent, t = [], None, start

    def entry(kind, message, **more):
        nonlocal parent, t
        t += timedelta(seconds=RNG.randint(4, 40))
        u = str(uuid.UUID(int=RNG.getrandbits(128), version=4))
        e = {"parentUuid": parent, "isSidechain": False, "userType": "external", "cwd": cwd, "sessionId": sid,
             "version": VERSION, "gitBranch": "main", "entrypoint": "cli", "type": kind, "message": message,
             "uuid": u, "timestamp": t.strftime("%Y-%m-%dT%H:%M:%S.") + f"{t.microsecond // 1000:03d}Z", **more}
        parent = u
        lines.append(e)

    def said(content, out_tokens):
        mid = "msg_" + uuid.UUID(int=RNG.getrandbits(128)).hex[:24]
        entry("assistant", {"id": mid, "type": "message", "role": "assistant", "model": MODEL, "content": content,
                            "stop_reason": "tool_use" if content[0]["type"] == "tool_use" else "end_turn",
                            "usage": {"input_tokens": 6, "cache_creation_input_tokens": RNG.randint(800, 6000),
                                      "cache_read_input_tokens": RNG.randint(20000, 90000),
                                      "output_tokens": out_tokens}},
              requestId="req_" + uuid.UUID(int=RNG.getrandbits(128)).hex[:24])

    for step in steps:
        if step[0] == "user":
            entry("user", {"role": "user", "content": step[1]}, turnOrigin="human")
            continue
        if step[0] == "say":
            said([{"type": "text", "text": step[1]}], RNG.randint(80, 400))
            continue
        name, inp, out, err = step
        inp = dict(inp)
        if "_path" in inp:
            path = inp.pop("_path")
            inp["file_path"] = f"{cwd}/{path}"
            if out is None:
                out = numbered(FILES[(repo, path)])
        tid = "toolu_" + uuid.UUID(int=RNG.getrandbits(128)).hex[:24]
        said([{"type": "tool_use", "id": tid, "name": name, "input": inp}], RNG.randint(40, 300))
        result = {"tool_use_id": tid, "type": "tool_result", "content": out}
        if err:
            result["is_error"] = True
        entry("user", {"role": "user", "content": [result]})

    d = root / "projects" / cwd.replace("/", "-")
    d.mkdir(parents=True, exist_ok=True)
    with open(d / f"{sid}.jsonl", "w") as f:
        for e in lines:
            # Compact, as Claude Code writes them: `index` picks lines by `"type":"user"`.
            f.write(json.dumps(e, ensure_ascii=False, separators=(",", ":")) + "\n")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out", type=Path, help="the CLAUDE_CONFIG_DIR to write")
    args = ap.parse_args()
    today = datetime.now(timezone.utc).replace(hour=0, minute=0, second=0, microsecond=0)
    for n, (repo, back, hour, steps) in enumerate(SESSIONS):
        # Each session also reads what is its own (its diff before it answers): output no other session reads again.
        steps = steps[:-1] + [bash("git diff", own_diff(repo, n)), steps[-1]]
        start = today - timedelta(days=back) + timedelta(hours=hour, minutes=RNG.randint(0, 50))
        # Today's session, never in the future.
        start = min(start, datetime.now(timezone.utc) - timedelta(hours=1))
        write_session(args.out, repo, start, steps)
    print(f"wrote {len(SESSIONS)} sessions under {args.out / 'projects'}")
    (args.out / "runs").mkdir(parents=True, exist_ok=True)
    for person, runs in runs_by_person().items():
        with open(args.out / "runs" / f"{person}.jsonl", "w") as f:
            f.writelines(json.dumps(r, ensure_ascii=False) + "\n" for r in runs)
    for version, text in [("v1", SKILL_V1), ("v2", SKILL_V2)]:
        d = args.out / "skills" / version / SKILL_NAME
        d.mkdir(parents=True, exist_ok=True)
        (d / "SKILL.md").write_text(text)
    print(f"wrote runs of {len(PEOPLE)} people under {args.out / 'runs'} and the {SKILL_NAME} skill under "
          f"{args.out / 'skills'}")


if __name__ == "__main__":
    main()
