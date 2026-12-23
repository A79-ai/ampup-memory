#!/usr/bin/env python3
"""The repository's own rules, checked: what CLAUDE.md and CONTRIBUTING.md used to ask in prose.

    python3 .github/scripts/repo-rules.py      # from the checkout's root; CI's Lint job runs it

Each failure says what to do. The lists below are ratchets: they hold what the tree has today, so a new entry is a
choice a reviewer sees in the diff, never an accident.
"""

import hashlib
import pathlib
import re
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
# The server crate's integration tests, from ROOT.
TESTS = "crates/memstore/tests"

# Tests exist only for what can't be undone once it ships: memory reaching someone who must not read it, and memory
# that was deleted surviving. A change to one of those paths extends the module that covers it; nothing else gets a
# new module (no load, latency, CLI or feature tests) unless a maintainer asks for one. `deployment_agent` is the
# one a maintainer asked for: what a customer's install runs unattended (signed upgrades, rollback, cosign), run on
# its own by .github/workflows/deployment-agent.yml, never in the default suite.
TEST_MODULES = {
    "access_flow", "advice_files", "advice_fit", "advice_hold", "advice_never_blocks_agents", "advice_reads",
    "advice_versions", "agent_cells", "cache_budget", "cells", "compile_settings", "dream_jobs",
    "deployment_agent", "dream_prune", "error_leads", "facts_generation", "governance", "hooked_sessions", "hooks_never_block",
    "index_known_cap", "index_old_versions", "isolation", "kept_notes", "listing", "local_serve", "mcp_act_as",
    "merge_subjects", "note_subjects", "offboarding", "ontology", "org_retract", "overview_trends", "passage_dedupe",
    "personal_advice", "queued_records", "rest_catalog", "retention", "security_review",
    "session_end_keeps_everything", "train_log",
}

# Tests drive a user flow end to end (crates/memstore/tests/it), not a function in isolation: these files hold the
# in-module tests the tree has today, at most this many test attributes each. No other source file gets one.
UNIT_TESTS = {
    "crates/memstore-client/src/naming.rs": 6,
    "crates/memstore-core/src/lib.rs": 2,
    "crates/memstore-core/src/platform.rs": 3,
    "crates/memstore-core/src/query/schema.rs": 4,
    "crates/memstore-core/src/search/candidate_tests.rs": 2,
    "crates/memstore-core/src/search/mod.rs": 5,
    "crates/memstore-core/src/search/rows.rs": 5,
    "crates/memstore/src/agent/support.rs": 2,
    "crates/memstore/src/extract/goals.rs": 2,
    "crates/memstore/src/lessons.rs": 2,
    "crates/memstore/src/server/mod.rs": 8,
    "crates/memstore/src/sessions.rs": 7,
}

# The settings read outside the one reader (crates/memstore-client/src/settings.rs), by file: what the tree has today.
# This list only shrinks: a new setting goes in the reader's table, and one moved there or removed leaves this list
# (a name left here after its read is gone is no error, so that two changes at once don't fail each other). Each name
# is without its AMPUP_MEMORY_; one in {braces} is built where it is read.
SETTINGS = "crates/memstore-client/src/settings.rs"
SETTINGS_LEFT = {
    "crates/memstore/src/absence.rs": "ABSENCE_HOURS",
    "crates/memstore/src/advice.rs":
        "ADVICE_BACKED_RUNS ADVICE_BUDGET ADVICE_EDIT_IDLE_DAYS ADVICE_FORMAT ADVICE_MIN_RIGHT ADVICE_NOTE_MIN_NEW "
        "ADVICE_PERSONAL_RUNS ADVICE_REFLECT ADVICE_STATE_DAYS ADVICE_TEAM ADVICE_TRIALS ADVICE_TRIAL_DAYS "
        "ADVICE_TRIAL_RUNS",
    "crates/memstore/src/advice_curate.rs":
        "ADVICE_CURATION ADVICE_RETIRE_JUDGED ADVICE_RETIRE_MARGIN ADVICE_RETIRE_MIN",
    "crates/memstore/src/advice_generic.rs": "ADVICE_GENERIC_GATE",
    "crates/memstore/src/advice_loop.rs": "ADVICE_JUDGE ADVICE_JUDGE_AFTER_SECS ADVICE_JUDGE_MAX ADVICE_LEARN",
    "crates/memstore/src/advice_merge.rs": "ADVICE_MERGE",
    "crates/memstore/src/advice_recur.rs": "ADVICE_RECUR_MIN ADVICE_RECUR_SESSIONS",
    "crates/memstore/src/advice_requests.rs": "ADVICE_REQUESTS_SECS",
    "crates/memstore/src/advice_route.rs":
        "ADVICE_ARRIVAL_MIN ADVICE_DECIDE_KINDS ADVICE_DECIDE_WAIT_SECS ADVICE_FIT_MIN ADVICE_FIT_ORDERS "
        "ADVICE_FIT_WAIT_SECS ADVICE_ITEM_FILTER ADVICE_ITEM_MIN ADVICE_LINE_VECTORS_BYTES ADVICE_ROUTE_MIN "
        "ADVICE_ROUTE_SHORTLIST ADVICE_WHEN_MIN ADVICE_WITHHOLD_MIN",
    "crates/memstore/src/advice_traces.rs": "ADVICE_TRACES ADVICE_TRACES_PER_DAY",
    "crates/memstore/src/agent/support.rs":
        "ADMIN_KEY ALERTS_EVAL_SECS API_KEYS AUDIT_FLUSH_SECS CALLER_IDENTITY CATALOG_FRESH_SECS "
        "CATALOG_REFRESH_SECS EMBED EMBED_DIMS EMBED_KEY EMBED_KEY_FILE EMBED_MODEL FLAG_FAST FLAG_SLOW FN_SECRET "
        "GLUE_DATABASE_PREFIX HARD_STALENESS_MS INGEST_RATE_LIMIT JWT_SECRET MAX_STALENESS_MS METRICS_PORT "
        "MODEL_TIMEOUT_SECS OIDC_CLIENT_SECRET PLATFORM RATE_LIMIT SECRET_KEY SLOW_REQUEST_MS TELEMETRY "
        "TELEMETRY_INTERVAL_SECS TELEMETRY_INVENTORY_SECS",
    "crates/memstore/src/agent.rs": "EMBED EMBED_DIMS EMBED_MODEL FLAG_ FLAG_{}",
    "crates/memstore/src/alerts.rs": "WAREHOUSE",
    "crates/memstore/src/answer.rs": "ANSWER_AT",
    "crates/memstore/src/audit_sink.rs": "AUDIT_SINK",
    "crates/memstore/src/auto_review.rs": "AUTO_REVIEW_EVERY",
    "crates/memstore/src/brief.rs": "BRIEF_RECENT_DAYS",
    "crates/memstore/src/browse.rs": "WHOLE_LISTINGS",
    "crates/memstore/src/cloud_build.rs": "CLOUD_BIN CLOUD_URL PLATFORM TARGET",
    "crates/memstore/src/compile.rs":
        "AIP_MODEL COMPILE_BATCH COMPILE_BATCH_CHARS COMPILE_KIND COMPILE_MAX_TOKENS COMPILE_PARALLEL "
        "COMPILE_SOURCES",
    "crates/memstore/src/context_review.rs": "CONTEXT_REVIEW_SECS",
    "crates/memstore/src/decide.rs":
        "DECIDE DECIDE_KEY DECIDE_MODEL DECIDE_URL EXTRACT EXTRACT_KEY EXTRACT_KEY_FILE EXTRACT_URL",
    "crates/memstore/src/deployment.rs": "DEPLOYMENT_CREDENTIAL",
    "crates/memstore/src/digest.rs": "DIGEST DIGEST_HOUR EXPLORER_URL PUBLIC_URL",
    "crates/memstore/src/dream.rs":
        "DREAM_AUDIENCES DREAM_CALLS DREAM_CALLS_PER_DAY DREAM_CHECK DREAM_COMMIT_EVERY DREAM_COMMIT_SECS "
        "DREAM_FACTS DREAM_NAMES DREAM_ON DREAM_PARALLEL DREAM_SCHEDULER DREAM_SECS",
    "crates/memstore/src/dream_jobs/kubernetes.rs":
        "DREAM_JOB_API DREAM_JOB_NAMESPACE DREAM_JOB_TEMPLATE DREAM_LAUNCH_GRACE_SECS USAGE_PERSIST_SECS",
    "crates/memstore/src/dream_rules.rs": "DREAM_RULES",
    "crates/memstore/src/echo.rs": "ECHO_MINUTES",
    "crates/memstore/src/extract/batch.rs": "BATCH_GATHER_SECS BATCH_MAX_MB BATCH_MAX_REQUESTS",
    "crates/memstore/src/extract/cache.rs": "MODEL_CACHE",
    "crates/memstore/src/extract/calls.rs": "CALL_SETTLE_MINUTES",
    "crates/memstore/src/extract/command.rs": "LLM_PARALLEL",
    "crates/memstore/src/extract/llm.rs": "EXTRACT LLM LLM_COMMAND LLM_CONTEXT LLM_KEY LLM_MODEL LLM_URL",
    "crates/memstore/src/extract/mod.rs":
        "ADVICE ADVICE_MODEL ADVICE_ROUTE ADVICE_ROUTE_MODEL ANSWER ANSWER_MODEL CALL_BATCH COMPILE DIRECTORY "
        "DREAM EXTRACT EXTRACT_GOAL_BLIND EXTRACT_SESSIONS EXTRACT_THINKING EXTRACT_WHAT_HAPPENED GRADE "
        "GRADE_MODEL JUDGE JUDGE_MODEL LLM REPLAY",
    "crates/memstore/src/extract/train_log.rs": "TRAIN_LOG",
    "crates/memstore/src/extract/worth.rs": "DECIDE EXTRACT_JUDGE",
    "crates/memstore/src/harness/dataset.rs": "DATASETS",
    "crates/memstore/src/import/mod.rs": "LOCAL_INDEX_URI",
    "crates/memstore/src/keep.rs": "KEEP SHARE_END_ON_BASIS_LOSS SHARE_PEOPLE",
    "crates/memstore/src/learned_from.rs": "SOURCES_INDEX_BYTES SOURCES_ORACLE",
    "crates/memstore/src/mail.rs": "MAIL_FROM MAIL_URL",
    "crates/memstore/src/main.rs":
        "AGENT_ADMIN_KEY_FILE AGENT_ALLOW_UNSIGNED AGENT_ALSO_DEPLOYMENTS AGENT_CONTAINER AGENT_COSIGN_KEY "
        "AGENT_CREDENTIAL_SECRET AGENT_DEPLOYMENT AGENT_DRIFT_MODE AGENT_EMBED_PROVIDERS AGENT_ENGINE_URL "
        "AGENT_HEALTH_TIMEOUT_SECONDS AGENT_HEALTH_TOKEN_FILE AGENT_HEALTH_URL AGENT_IMAGE_REPOSITORY "
        "AGENT_KUBE_API AGENT_NAMESPACE AGENT_POLL_SECONDS AGENT_REGISTRY_AUTH AGENT_REGISTRY_URL "
        "AGENT_ROLLOUT_TIMEOUT_SECONDS AGENT_SIGNATURE_REPOSITORY AGENT_STATE AGENT_SUPPORT_POLL_SECONDS "
        "AGENT_TARGET AGENT_TOFU AGGREGATE_MODEL BACKFILL_REDO CLIENT_UPDATE CONTROL_PLANE_KEY CONTROL_PLANE_URL "
        "DREAM_SCHEDULE_TICK EVAL_GROUPS EXTRACT_PRICE KEYED_PORT LOCAL_INDEX_URI PLATFORM SERVE_BIND "
        "TELEMETRY_MIRROR TOKEN URL VERSION",
    "crates/memstore/src/note_facts.rs": "NOTE_FACTS_SECS",
    "crates/memstore/src/people/cli.rs": "ADMIN_KEY API_KEY API_KEYS OIDC_CLIENT_SECRET",
    "crates/memstore/src/profile.rs": "PROFILE_MODEL",
    "crates/memstore/src/provision.rs": "CALLER_IDENTITY INDEX_URI PLATFORM SERVE_BIND WHOAMI_FUNCTION",
    "crates/memstore/src/prune.rs": "PRUNE PRUNE_UNDO_SECS",
    "crates/memstore/src/public_capabilities.rs": "PUBLIC_CAPABILITIES",
    "crates/memstore/src/qa_log.rs": "RUNS_PER_DAY",
    "crates/memstore/src/runs.rs": "IMPORT_RUNS_PER_DAY",
    "crates/memstore/src/schema_growth.rs": "SCHEMA_GROWTH_HOURS",
    "crates/memstore/src/served_checks.rs": "SERVED_FACT_CHECKS SERVED_FACT_HOURS",
    "crates/memstore/src/server/agent_run.rs": "AGENT_BUDGET_SECS",
    "crates/memstore/src/server/atlas.rs": "ATLAS_PER_DAY",
    "crates/memstore/src/server/cell.rs": "CELL_MAX_READS CELL_READ_TIMEOUT_SECS CELL_URLS",
    "crates/memstore/src/server/compaction.rs":
        "AGGREGATES_COMPACT COMPACT DAY_COMPACT DAY_COMPACT_FIRST_SECS DAY_COMPACT_SECS DAY_COMPACT_TABLES "
        "DIRECTORY_COMPACT DIRECTORY_COMPACT_SECS FACTS_TAIL_BASE_BYTES FACTS_TAIL_FILES FACTS_TAIL_SECS "
        "LEDGER_COMPACT LEDGER_TAIL_BASE_BYTES LEDGER_TAIL_FILES LEDGER_TAIL_SECS",
    "crates/memstore/src/server/conflict_ops.rs": "CONFLICTS_ORACLE",
    "crates/memstore/src/server/dream_review.rs": "DREAM_WAIT_DAYS",
    "crates/memstore/src/server/fact_search.rs": "RANK_GROUP",
    "crates/memstore/src/server/home.rs": "HOME_AHEAD_SECS HOME_IDLE_RENEW_SECS HOME_WATCHED_SECS",
    "crates/memstore/src/server/home_readers.rs":
        "HOME_KEEP_WARM_SECS HOME_READERS_SECS PRIME_AT_ONCE PRIME_SECS READS_AHEAD_SECS",
    "crates/memstore/src/server/index_notes.rs": "INDEX_NOTES_PER_DAY",
    "crates/memstore/src/server/join.rs": "PUBLIC_URL",
    "crates/memstore/src/server/lenses.rs": "LENS_EPISODES LENS_SECS",
    "crates/memstore/src/server/lobby.rs": "PUBLIC_URL",
    "crates/memstore/src/server/maintenance.rs":
        "DREAM_BUDGET MAINTAIN_BUDGET MAINTAIN_KEEP MAINTAIN_PACE MAINTAIN_WINDOW PURGE_GRACE",
    "crates/memstore/src/server/mod.rs":
        "AGGREGATE_MODEL AGGREGATE_SECS AIP_MODEL ALERTS_EVAL_SECS ALLOWED_ORIGINS ALLOW_LOCAL_ISSUERS ANSWER "
        "ANSWER_MODEL API_KEYS AUTH0_CLIENT_IDS AUTH0_CLI_CALLBACK_PORT AUTH0_CLI_CLIENT_ID AUTH0_ISSUER "
        "AUTH0_OPERATORS_ORG BIGQUERY_CALLER BYOK CALLER_IDENTITY COMPILE_SECS CONSOLE_URL DEPLOYMENT_CREDENTIAL "
        "DEPLOYMENT_ID DIGEST_CHECK_SECS DIRECTORY DISABLED_FILE DREAM_LOOK_SECS EXTRACT EXTRACT_SCOPES "
        "EXTRACT_SECS FN_PORT FN_SECRET HOOK_ADVICE_WAIT_MS IAP_AUDIENCE ID_AUDIENCE INBOX_TABLE JUMP_MB "
        "JWT_AUDIENCE JWT_GROUPS_CLAIM JWT_ISSUER JWT_JWKS_URL JWT_ORG_CLAIM JWT_PUBLIC_KEY "
        "JWT_REQUIRE_VERIFIED_EMAIL JWT_SECRET JWT_USER_CLAIMS KEEP_WARM_FULL_CACHE KEEP_WARM_IDLE_SECS "
        "MAINTAIN_KEEP MAINTAIN_SECS MAX_BLOCKING_THREADS MCP_TOOLS MEMORY_LOG_SECS METRICS_PORT OIDC_AUDIENCE "
        "OIDC_CLI_CALLBACK_PORT OIDC_CLI_CLIENT_ID OIDC_CLI_CLIENT_SECRET OIDC_ISSUER ORG PLATFORM "
        "PRIVATE_ISSUER_CA PRIVATE_ISSUER_HOSTS PUBLIC_URL RANK_WEAK_SIMILARITY READY_TIMEOUT_SECS ROLE "
        "SERVE_ANY_SCOPE SERVE_BIND SERVE_WORKSPACES SHUTDOWN_DRAIN_SECS SHUTDOWN_WAIT_SECS SIGNUP_URL "
        "SLOW_REQUEST_MS STALL_MS STUDIO_PRELOAD STUDIO_PRELOAD_DELAY_SECS TEAM_CSV TELEMETRY_INTERVAL_SECS "
        "TELEMETRY_INVENTORY_SECS TRACE_ANSWER_MS TRACE_BEHIND TRACE_INGESTS TRAIN_LOG_FOLLOW_SECS "
        "TRAIN_LOG_SWEEP_SECS USAGE_PERSIST_SECS WARM_CONCURRENCY WARM_DAYS WARM_GRACE_SECS WARM_SKIP "
        "WHOAMI_FUNCTION WRITER_LEASE",
    "crates/memstore/src/server/ratelimit.rs":
        "HEADER_TIMEOUT_SECS HOOK_START_RATE INGEST_RATE_LIMIT MAX_CONNECTIONS MAX_HOOKS MAX_IN_FLIGHT "
        "MAX_IN_FLIGHT_PER_CALLER MAX_SEARCHES RATE_LIMIT",
    "crates/memstore/src/server/reads.rs": "RANK_RECENCY",
    "crates/memstore/src/server/routing.rs": "ADVICE_ASK_WAIT_MS ADVICE_WAIT_MS",
    "crates/memstore/src/server/signin.rs": "CONSOLE_URL",
    "crates/memstore/src/server/upload.rs": "TRANSCRIBE_MAX_MB",
    "crates/memstore/src/server/wrapped_email.rs": "WRAPPED_HUBSPOT",
    "crates/memstore/src/server/write_budget.rs": "WRITE_BUDGET_BYTES",
    "crates/memstore/src/server/writer.rs": "WRITER_LEASE_IDENTITY_BUCKET",
    "crates/memstore/src/sessions.rs":
        "ADVICE_BLOCK ADVICE_EVIDENCE ADVICE_HAND_ON_MIN ADVICE_HAND_ON_NO_MESSAGE_MIN ADVICE_HOLDOUT "
        "ADVICE_LEARN_PEOPLE ADVICE_PROOF_SESSIONS ADVICE_USEFUL_MIN EVENT_ROUTE_WAIT_MS FINAL_ROUTE_WAIT_MS "
        "FIRES_PER_DAY HANDOVER_HOLDOUT NEXT_SESSION_SECS REGRADE_DAYS SESSION_IDLE_SECS SESSION_JUDGE_RETRY_SECS "
        "SESSION_JUDGE_WAIT_SECS SESSION_TRANSCRIPT_MB STEP_KEEPS_PER_DAY",
    "crates/memstore/src/skill_dream.rs": "DREAM_SKILLS DREAM_SKILLS_BUDGET",
    "crates/memstore/src/sources/github.rs": "GITHUB_API",
    "crates/memstore/src/sources/github_prs.rs": "GITHUB_API GITHUB_REVIEW_BOT",
    "crates/memstore/src/sources/sentry.rs": "SENTRY_TOKEN_FILE SENTRY_URL",
    "crates/memstore/src/sources/skills.rs": "GITHUB_API GITHUB_RAW",
    "crates/memstore/src/sources/slack.rs": "SLACK_API",
    "crates/memstore/src/task_turns.rs": "TASK_CUT_MIN",
    "crates/memstore/src/telemetry.rs": "DEPLOYMENT_CREDENTIAL DEPLOYMENT_ID PLATFORM TELEMETRY TELEMETRY_MIRROR",
    "crates/memstore/src/trace_alerts.rs": "TRACE_ALERTS_SECS",
    "crates/memstore/src/train_data.rs": "TRAIN_LOG_UNTRACKED_DAYS",
    "crates/memstore/src/transcribe.rs":
        "TRANSCRIBE TRANSCRIBE_TIMEOUT_SECS TRANSCRIBE_TOKENS_PER_MIN TRANSCRIBE_URL",
    "crates/memstore-client/src/advice_traces.rs": "CAPTURE",
    "crates/memstore-client/src/aider.rs": "AIDER",
    "crates/memstore-client/src/answer.rs": "AUTOANSWER AUTOANSWER_AWAY",
    "crates/memstore-client/src/client.rs":
        "CONFIG_DIR CONTEXT LAUNCHER LOGIN_ORG_FROM_ENV LOGIN_PORT ORG TEAM TOKEN URL",
    "crates/memstore-client/src/hook.rs":
        "CAPTURE CONSOLE_URL HOOKS HOOK_DETACHED ORG QUICK_RATE RECALL SCOPE SPLIT STARTER "
        "STEP_ADVICE_MAX_AGE_SECS TASK_CUTS TEAM TOKEN URL",
    "crates/memstore-client/src/hook_install.rs": "ORG SCOPE TEAM TOKEN URL",
    "crates/memstore-client/src/index.rs": "CAPTURE CONSOLE_URL INDEX_DUMP INDEX_DUMP_ONLY",
    "crates/memstore-client/src/init.rs": "MANAGED_SETTINGS OTEL_INIT",
    "crates/memstore-client/src/init/telemetry.rs": "ORG TELEMETRY_MANAGED URL",
    "crates/memstore-client/src/local.rs":
        "AUTOSTART CLIENT_UPDATE CONFIG_DIR CONTEXT DEFAULT_SERVER EMBED INSTALL INSTALL_DIR LLM LLM_COMMAND "
        "LLM_KEY LLM_MODEL LLM_URL LOCAL_PORT LOG_FILE ORG PERSONAL REPO SCOPE TEAM TELEMETRY TOKEN URL VERSION",
    "crates/memstore-client/src/main.rs": "API_KEY HOOK_DETACHED INDEX_MODEL",
    "crates/memstore-client/src/team_skills.rs": "TEAM_SKILLS",
    "crates/memstore-client/src/transcripts.rs": "CAPTURE",
    "crates/memstore-client/src/update.rs":
        "CLIENT_REPO CLIENT_UPDATE CLIENT_UPDATED INSTALL INSTALL_DIR REPO VERSION",
    "crates/memstore-core/src/audit.rs": "AUDIT_FLUSH_SECS",
    "crates/memstore-core/src/auth/fetch.rs": "PRIVATE_ISSUER_CA",
    "crates/memstore-core/src/auth/iap.rs": "IAP_AUDIENCE IAP_JWKS_URL IAP_KEYS_TTL_SECS",
    "crates/memstore-core/src/auth/oidc.rs": "OIDC_ISSUER",
    "crates/memstore-core/src/auth/secret.rs": "IDP_SECRET_ SECRET_KEY",
    "crates/memstore-core/src/auth/tokens.rs": "API_KEYS AUTH0_ISSUER JWT_PUBLIC_KEY SUPER_ADMINS",
    "crates/memstore-core/src/cell.rs": "CELL CELL_MAP",
    "crates/memstore-core/src/conflicts.rs": "CONFLICTS",
    "crates/memstore-core/src/cpu.rs": "MAX_SEARCHES",
    "crates/memstore-core/src/fact_rows.rs": "DECODED_FACTS_BYTES",
    "crates/memstore-core/src/freshness.rs": "FRESHNESS FRESHNESS_MARKS",
    "crates/memstore-core/src/genai_trace.rs": "TRACE_ORGS",
    "crates/memstore-core/src/governance.rs": "GOVERNANCE_ORACLE PROPOSALS_SHADOW",
    "crates/memstore-core/src/lib.rs":
        "BODY_TTL_MS CACHE_BYTES CHECK_PLAN DIRECTORY_LAG_MS DIRECTORY_SNAPSHOT_EVERY HARD_STALENESS_MS "
        "MAINTAIN_GRACE_SECS MAINTAIN_KEEP OWNERS_ORACLE SLOW_VISIBILITY_MS VIS_FULL_EVERY_SECS VIS_ORACLE "
        "VIS_REFRESH_MS",
    "crates/memstore-core/src/loads.rs": "PLATFORM TABLE_UPDATES_PER_10S",
    "crates/memstore-core/src/offboard.rs": "AGGREGATES_KEEP_SECS STOP_AFTER_REWRITE STOP_BEFORE_REWRITE",
    "crates/memstore-core/src/people/directory.rs": "ADVICE_EVAL INSTRUCTIONS",
    "crates/memstore-core/src/pins.rs": "PIN_MAX_AGE PIN_MAX_TTL PIN_TTL",
    "crates/memstore-core/src/platform.rs":
        "CATALOG_FRESH_SECS GLUE_DATABASE_PREFIX GOOGLE_API PLATFORM REST_PROPS REST_URI SNOWFLAKE_API "
        "SPCS_TOKEN_FILE WAREHOUSE",
    "crates/memstore-core/src/priority.rs":
        "BACKGROUND_COMMIT_WAIT_MS BACKGROUND_HEAVY BACKGROUND_LOADS BACKGROUND_YIELD_MS",
    "crates/memstore-core/src/query/sql.rs": "SQL_METRIC_MB SQL_METRIC_SECS",
    "crates/memstore-core/src/query/views.rs": "VIEW_FACTS",
    "crates/memstore-core/src/running.rs": "SHED_HIGH_PERCENT SHED_LOW_PERCENT STALL_STACKS",
    "crates/memstore-core/src/search/embed.rs":
        "EMBED EMBED_DIMS EMBED_KEY EMBED_KEY_FILE EMBED_MODEL EMBED_URL MODEL_DIR",
    "crates/memstore-core/src/search/embed_cache.rs": "EMBED_CACHE",
    "crates/memstore-core/src/search/graph.rs":
        "RANK_GRAPH RANK_GRAPH_FROM RANK_GRAPH_K RANK_GRAPH_LINKS RANK_GRAPH_LIST",
    "crates/memstore-core/src/search/mod.rs":
        "EMBED_DELAY_MS INDEX_CACHE_HOT INDEX_CHUNK_ROWS INDEX_FACT_ROWS INDEX_FLAT_BYTES INDEX_KEEP_VERSIONS_SECS "
        "INDEX_KEYED_ROWS INDEX_MAX_DELTAS INDEX_MAX_FRAGMENTS INDEX_MAX_VECTOR_SEGMENTS INDEX_METADATA_BYTES "
        "INDEX_NPROBES INDEX_PREWARM INDEX_REFINE INDEX_RESIDENT_BYTES INDEX_RETRIES INDEX_SERVE_HELD_SECS "
        "INDEX_SPLIT_ROWS INDEX_STEP_ROWS INDEX_TAIL_VECTORS_BYTES INDEX_URI INDEX_{name} RANK_AGENT RANK_ALPHA "
        "RANK_AND RANK_COVER RANK_DEDUP RANK_DIGITS RANK_GROUP_POOL RANK_KEYWORD_VECS_FROM_INDEX RANK_MAX_TERMS "
        "RANK_PHRASE RANK_POOL RANK_RECENCY RANK_RRF RANK_SLOW_MS RANK_TERM_ROWS RANK_TIME RANK_TIME_BOOST "
        "RANK_TIME_DAMP RANK_TIME_MODE RANK_TIME_WORDS RANK_{name}",
    "crates/memstore-core/src/search/ort_lib.rs": "ORT_URL",
    "crates/memstore-core/src/search/passages.rs":
        "CHUNKING CHUNK_BYTES CHUNK_OVERLAP INDEX_PASSAGE_KEYS_FIRST INDEX_PASSAGE_ROWS RANK_PASSAGE_MAX_TERMS "
        "RANK_PASSAGE_PREFILTER_MAX_ROWS RANK_PASSAGE_PREFILTER_ROWS RANK_PASSAGE_PREFILTER_SHARE "
        "RANK_PASSAGE_SLOW_MS RANK_PASSAGE_TAIL_EPISODES RANK_PASSAGE_TAIL_MB RANK_PASSAGE_TAIL_SECS "
        "RANK_PASSAGE_WIDEN_MAX_ROWS RANK_PASSAGE_WIDEN_MIN_SHARE",
    "crates/memstore-core/src/search/passages_v2.rs":
        "INDEX_PASSAGE_DEDUPE_BUDGET_SECS INDEX_PASSAGE_OCC_ROWS INDEX_PASSAGE_ROWS PASSAGE_DEDUPE",
    "crates/memstore-core/src/search/rerank.rs": "INDEX_RERANK INDEX_RERANK_DIR INDEX_RERANK_SWEEP_SECS",
    "crates/memstore-core/src/usage.rs": "BYOK",
    "crates/memstore-core/src/workspace.rs": "MAX_EPISODES",
    "crates/memstore-front/src/engine.rs": "EMBED EXTRACT_GOAL_BLIND TELEMETRY",
    "crates/memstore-front/src/front/tailscale.rs": "TAILSCALE",
    "crates/memstore-front/src/oauth/cimd.rs": "PERSONAL_TEST_CIMD_ROOT",
    "crates/memstore-front/src/origins.rs": "ALLOWED_ORIGINS",
    "crates/memstore-front/src/personal/status.rs": "DEPLOYMENT_CREDENTIAL EMBED LOG_FILE TELEMETRY",
}
SETTINGS_GUIDE = "docs/guide/configuration.md"

errors = []


def error(path, msg):
    errors.append(f"::error file={path}::{msg}")


def rel(p):
    return p.relative_to(ROOT).as_posix()


def test_layout():
    """TESTS/it is one test binary: a file directly in TESTS links a binary of its own, and a file in TESTS/it
    without its `mod` line never runs."""
    for f in sorted((ROOT / TESTS).glob("*.rs")):
        error(rel(f), f"move it to {TESTS}/it/ and add its mod line to {TESTS}/it/main.rs")
    main = (ROOT / TESTS / "it/main.rs").read_text()
    for f in sorted((ROOT / TESTS / "it").glob("*.rs")):
        m = f.stem
        if m == "main":
            continue
        if not re.search(rf"^mod {m};$", main, re.M):
            error(rel(f), f"add 'mod {m};' to {TESTS}/it/main.rs")
        if m not in TEST_MODULES:
            error(rel(f), "a new test module: tests are only for isolation and deletion flows, and a change to one "
                  "extends the module that covers it. Verify other changes by running them against a real "
                  "`ampup-memory serve`, or add the module to TEST_MODULES in .github/scripts/repo-rules.py "
                  "with a maintainer's OK")


TEST_ATTR = re.compile(r"#\[\s*(?:cfg\(\s*test\s*\)|test|tokio::test)\b")


def unit_tests():
    for d in sorted(p.as_posix() for p in (ROOT / "crates").glob("*/src")):
        for f in sorted((ROOT / d).rglob("*.rs")):
            n = len(TEST_ATTR.findall(f.read_text()))
            allowed = UNIT_TESTS.get(rel(f), 0)
            if n > allowed:
                error(rel(f), f"{n} test attributes where {allowed} may be: no in-module unit tests. Drive the flow "
                      f"end to end in {TESTS}/it (isolation and deletion flows only), or verify the change by "
                      "running it")


def block(src, i):
    """The text of `src` from `i` to the brace that closes the first one opened at or after it."""
    i, depth, start = src.index("{", i), 0, i
    while i < len(src):
        c = src[i]
        if c == '"' or src.startswith('r#"', i) or src.startswith('r"', i):
            # A string literal: skip it, braces and all.
            if c == "r":
                hashes = len(re.match(r"r(#*)", src[i:]).group(1))
                i = src.index('"' + "#" * hashes, i + 2 + hashes) + 1 + hashes
                continue
            i += 1
            while src[i] != '"':
                i += 2 if src[i] == "\\" else 1
        elif src.startswith("'{'", i) or src.startswith("'}'", i):
            i += 2
        elif src.startswith("//", i):
            i = src.index("\n", i)
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return src[start:i + 1]
        i += 1
    raise ValueError(f"no closing brace after offset {start}")


def bodies(src):
    """(name, text) of each test function in `src`."""
    for m in re.finditer(r"#\[\s*(?:tokio::)?test\b[^\]]*\]", src):
        fn = re.compile(r"\bfn\s+(\w+)").search(src, m.end())
        if fn:
            yield fn.group(1), block(src, fn.end())


def own_process():
    """`cargo test` runs every test of tests/it in one process: a test that sets a process-wide environment variable
    calls `crate::own_process` first, so no other test sees it."""
    for f in sorted((ROOT / TESTS / "it").glob("*.rs")):
        for name, body in bodies(f.read_text()):
            setter = re.search(r"\benv::(?:set_var|remove_var)\b", body)
            # Directly, or through a helper given the test's own name (`Rest::from_env("name")` calls it).
            own = re.search(rf'\bown_process\(|"(?:{f.stem}::)?{name}"', body)
            if setter and (not own or own.start() > setter.start()):
                error(rel(f), f"{name} sets an environment variable: call `crate::own_process(\"{f.stem}::{name}\")` "
                      f"first and return when it says false ({TESTS}/it/main.rs)")


def workspace_deps():
    """A dependency's version is set once, in the root Cargo.toml's [workspace.dependencies]."""
    for f in [ROOT / "Cargo.toml", *sorted((ROOT / "crates").glob("*/Cargo.toml"))]:
        toml = tomllib.loads(f.read_text())
        tables = [(k, toml.get(k, {})) for k in ("dependencies", "dev-dependencies", "build-dependencies")]
        for target, t in toml.get("target", {}).items():
            tables += [(f"target.{target}.{k}", t.get(k, {})) for k in ("dependencies", "dev-dependencies")]
        for table, deps in tables:
            for name, spec in deps.items():
                if isinstance(spec, dict) and (spec.get("workspace") or "path" in spec):
                    continue
                error(rel(f), f"[{table}] {name}: put its version in the root Cargo.toml's [workspace.dependencies] "
                      f"and write `{name}.workspace = true` here (and in crates/memstore-deps for a runtime one)")


# What a directory snapshot is made of (crates/memstore-core/src/people/directory.rs): a snapshot of an older format
# would load as the wrong state, so a change to any of these bumps SNAPSHOT_FORMAT (docs/design/directory.md §4).
SNAPSHOT_PIN = (21, "bb429455fdd10e51")
SNAPSHOT_ITEMS = (r"struct SnapOrg\b", r"struct SnapKey\b", r"pub fn apply_events\b")


def snapshot_digest(src):
    text = "".join(block(src, re.search(p, src).start()) for p in SNAPSHOT_ITEMS)
    text = re.sub(r"//[^\n]*", "", text)  # comments and doc comments say, they don't change
    return hashlib.sha256("".join(text.split()).encode()).hexdigest()[:16]


def snapshot_format():
    path = "crates/memstore-core/src/people/directory.rs"
    src = (ROOT / path).read_text()
    fmt = int(re.search(r"pub const SNAPSHOT_FORMAT: i64 = (\d+);", src).group(1))
    digest = snapshot_digest(src)
    if (fmt, digest) == SNAPSHOT_PIN:
        return
    if fmt == SNAPSHOT_PIN[0]:
        error(path, f"SnapOrg, SnapKey or apply_events changed: bump SNAPSHOT_FORMAT, then set SNAPSHOT_PIN in "
              f".github/scripts/repo-rules.py to ({fmt + 1}, \"{digest}\"). If what a snapshot holds and how it "
              f"folds truly didn't change, set it to ({fmt}, \"{digest}\") and say why in the pull request")
    else:
        error(path, f"SNAPSHOT_FORMAT is {fmt}: set SNAPSHOT_PIN in .github/scripts/repo-rules.py to "
              f"({fmt}, \"{digest}\")")


def static_releases():
    """`--features dylib` is for local builds: a release links every dependency statically."""
    for f in sorted((ROOT / ".github/workflows").glob("release*.yml")):
        if "dylib" in f.read_text():
            error(rel(f), "a release build never uses the dylib feature (crates/memstore-deps)")


# A setting's name on its own in a string: what every way of reading one takes, `env::var`, clap's `env =` or a helper.
SETTING = re.compile(r'"(?:AMPUP_MEMORY|MEMSTORE)_((?:[A-Z0-9_]|\{[a-z_]*\})*)"')
# A child process given one, not a read.
SETTING_GIVEN = re.compile(r"\.env(?:_remove)?\(\s*$")
# The helpers that add the rest of the name: RANK_ and INDEX_ (crates/memstore-core/src/search).
KNOB = re.compile(r'\b(index_knob|rows_cap|count_knob|knob)\(\s*"([A-Z0-9_]+)"')


def settings_in(src):
    """The settings `src` names in code, without their prefix."""
    src = re.sub(r"^\s*//.*$", "", src, flags=re.M)
    names = {m.group(1) for m in SETTING.finditer(src) if not SETTING_GIVEN.search(src[max(0, m.start() - 60):m.start()])}
    names |= {("RANK_" if m.group(1) in ("knob", "count_knob") else "INDEX_") + m.group(2) for m in KNOB.finditer(src)}
    return names - {""}


def settings_reader():
    """Every setting is read by the one reader, and the guide names each one it reads."""
    for d in sorted((ROOT / "crates").glob("*/src")):
        for f in sorted(d.rglob("*.rs")):
            # The names module reads them all, by prefix.
            if rel(f) in (SETTINGS, "crates/memstore-client/src/naming.rs"):
                continue
            for n in sorted(settings_in(f.read_text()) - set(SETTINGS_LEFT.get(rel(f), "").split())):
                error(rel(f), f"AMPUP_MEMORY_{n} is read here: give it a row in {SETTINGS} (its type, default and what "
                      f"it does) and read it with `settings::{n}.get()`, or leave it a constant. SETTINGS_LEFT in "
                      ".github/scripts/repo-rules.py only shrinks")
    guide = (ROOT / SETTINGS_GUIDE).read_text()
    rows = re.findall(r'^\s+([A-Z0-9_]+) = "AMPUP_MEMORY_([A-Z0-9_]+)": ', (ROOT / SETTINGS).read_text(), re.M)
    if not rows:
        error(SETTINGS, "no setting found in the table: settings_reader in .github/scripts/repo-rules.py reads its rows")
    for ident, name in rows:
        if ident != name:
            error(SETTINGS, f"{ident} is the row of AMPUP_MEMORY_{name}: give both the same name")
        if not re.search(rf"`AMPUP_MEMORY_{name}(?:=[^`]*)?`", guide):
            error(SETTINGS, f"AMPUP_MEMORY_{name} is not in {SETTINGS_GUIDE}: say there what it does and its default")


for check in (test_layout, unit_tests, own_process, workspace_deps, snapshot_format, static_releases,
              settings_reader):
    check()
print("\n".join(errors) or "repository rules: ok")
sys.exit(1 if errors else 0)
