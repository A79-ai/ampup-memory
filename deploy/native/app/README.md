# Memory

A governed team memory that lives in your Snowflake account. Text you give it (Slack threads, PRs,
call transcripts, docs) is kept as episodes; Cortex extracts durable facts (decisions, issues,
owners, how things work) into Iceberg tables you own; a search engine in Snowpark Container
Services serves them; Cortex answers questions from them. Nothing leaves your account.

## Grant Cortex

```sql
GRANT DATABASE ROLE SNOWFLAKE.CORTEX_USER TO APPLICATION <app>;
```

## Start

```sql
CALL <app>.core.provision();          -- creates the data database, compute pool and engine
-- Approve the "storage_access" specification (Snowsight: app > Security), then:
CALL <app>.core.engine_status();
```

## Use

```sql
CALL <app>.core.remember('slack:#eng', 'We decided to ship the export button behind a flag ...', CURRENT_TIMESTAMP());
CALL <app>.core.ingest('qwen3-32b');                     -- extract with Cortex and commit
CALL <app>.core.ask('What did we decide about export?', 'qwen3-32b');
SELECT <app>.api.search('export button', 10);            -- the raw facts
```

Grant `APPLICATION ROLE <app>.APP_USER` to the roles that may read the memory: every caller sees
everything remembered.

## Costs

A CPU_X64_S compute pool (one node while the engine runs; suspend it with
`ALTER COMPUTE POOL <app>_POOL SUSPEND`), Cortex tokens for ingest and ask, and Iceberg storage.
