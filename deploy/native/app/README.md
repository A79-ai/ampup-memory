# Memory

A governed team memory that lives entirely in your Snowflake account. Give it text (Slack threads,
pull requests, call transcripts, docs); Cortex extracts durable facts (decisions, issues, owners,
how things work, how to turn them on) into Apache Iceberg tables in a database **you** own; a search
engine in Snowpark Container Services serves them; Cortex answers questions from them, citing the
facts. Facts are time-versioned and cite the text they came from.

## Install and set up (once, as ACCOUNTADMIN, in a Snowsight worksheet)

1. Create the memory's database and the engine's service user (the PAT is minted straight into a
   secret and never displayed). Replace `<app>` with this application's name:

```sql
CREATE DATABASE IF NOT EXISTS MEMORY_DATA CATALOG = 'SNOWFLAKE' EXTERNAL_VOLUME = 'SNOWFLAKE_MANAGED';
CREATE ROLE IF NOT EXISTS MEMORY_ENGINE;
GRANT USAGE, CREATE SCHEMA ON DATABASE MEMORY_DATA TO ROLE MEMORY_ENGINE;
CREATE USER IF NOT EXISTS MEMORY_ENGINE TYPE = SERVICE DEFAULT_ROLE = MEMORY_ENGINE;
GRANT ROLE MEMORY_ENGINE TO USER MEMORY_ENGINE;
CREATE AUTHENTICATION POLICY IF NOT EXISTS MEMORY_DATA.PUBLIC.MEMORY_ENGINE_AUTH
  PAT_POLICY = (NETWORK_POLICY_EVALUATION = NOT_ENFORCED);
ALTER USER MEMORY_ENGINE SET AUTHENTICATION POLICY MEMORY_DATA.PUBLIC.MEMORY_ENGINE_AUTH;
EXECUTE IMMEDIATE $$
DECLARE pat STRING;
BEGIN
  ALTER USER MEMORY_ENGINE ADD PROGRAMMATIC ACCESS TOKEN MEMORY_APP_PAT
    ROLE_RESTRICTION = 'MEMORY_ENGINE' DAYS_TO_EXPIRY = 365;
  SELECT "token_secret" INTO :pat FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()));
  EXECUTE IMMEDIATE 'CREATE OR REPLACE SECRET MEMORY_DATA.PUBLIC.MEMORY_ENGINE_PAT TYPE = GENERIC_STRING SECRET_STRING = ''' || pat || '''';
  RETURN 'PAT stored';
END
$$;
```

2. Grant Cortex, bind the credential and provision:

```sql
GRANT DATABASE ROLE SNOWFLAKE.CORTEX_USER TO APPLICATION <app>;
CALL <app>.core.register_reference('ENGINE_CREDENTIAL', 'ADD',
  SYSTEM$REFERENCE('SECRET', 'MEMORY_DATA.PUBLIC.MEMORY_ENGINE_PAT', 'PERSISTENT', 'READ'));
CALL <app>.core.provision('MEMORY_DATA', 'MEMORY_ENGINE');
```

3. Approve the app's **STORAGE_ACCESS** specification (Snowsight: the app's Security tab), then wait
   for `CALL <app>.core.engine_status();` to show `READY`.

4. Grant `APPLICATION ROLE <app>.APP_USER` to roles that may read the memory (everything remembered
   is visible to them) and `APP_ADMIN` to roles that run ingestion and operations.

## Use

```sql
CALL <app>.core.remember('slack:#eng', 'We decided to ship the export button behind a flag ...', CURRENT_TIMESTAMP());
CALL <app>.core.ingest('qwen3-32b');                     -- extract with Cortex and commit (any Cortex model)
CALL <app>.core.ask('What did we decide about export?', 'qwen3-32b');
SELECT <app>.api.search('export button', 10);            -- the raw facts
CALL <app>.core.stop();   CALL <app>.core.resume();      -- pause / resume the engine's compute
```

Analysts can read the memory directly: grant `USAGE` on `MEMORY_DATA`, plus `USAGE ON FUTURE SCHEMAS`
and `SELECT ON FUTURE ICEBERG TABLES` in it.

## Functionality

| Object | What it does |
|---|---|
| `core.remember(source, body, occurred_at)` | Queues text in the app's inbox table |
| `core.ingest(model)` | Extracts facts from queued text with `SNOWFLAKE.CORTEX.COMPLETE(model, ...)` and commits episodes + facts to `MEMORY_DATA` (a job in the app's compute pool) |
| `core.ask(question, model)` | Retrieves the best-matching facts and has Cortex answer from them |
| `api.search(query, k)` | Full-text search over facts (service function to the engine) |
| `core.provision`, `core.engine_status`, `core.engine_logs`, `core.stop`, `core.resume` | Operations (`APP_ADMIN`) |

## Data, endpoints and AI disclosures

- **Your data stays in your account.** The app stores nothing outside it and sends nothing to the
  provider. It reads only text you pass to `core.remember` and the tables it writes in `MEMORY_DATA`.
- **AI:** Cortex models run in your account, billed to you, on the text you remember and the questions
  you ask. Your data is **not** used to train or tune any model.
- **What is stored:** episodes (the text you remember), extracted facts and a commit ledger, as Iceberg
  tables in `MEMORY_DATA`; queued text in the app's inbox until ingested. Questions and answers from
  `core.ask` are not stored.
- **Logs:** the engine's service logs (in your account) contain startup lines and error messages; they
  don't contain remembered text, questions or answers.
- **Endpoints:** no public endpoints. The engine's one endpoint is private and reached only through
  `api.search`. Outbound connections (HTTPS only), all to your own account and approved by you via the
  STORAGE_ACCESS specification: your account's Snowflake-managed Iceberg storage bucket and your
  account URL (`<org>-<account>.snowflakecomputing.com`, for the Iceberg catalog).
- **External functions:** none.
- **Cookies:** none (no web UI).

## Costs

One CPU_X64_S compute pool node while the engine runs (`core.stop()` to pause), Cortex tokens for
`ingest` and `ask`, a warehouse for the SQL procedures, and Iceberg storage in `MEMORY_DATA`.
