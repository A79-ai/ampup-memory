-- Memory: a governed team memory inside your Snowflake account.
-- Episodes (raw text) and facts (extracted with Cortex) live in Iceberg tables the app owns;
-- a memstore engine in Snowpark Container Services serves search; Cortex answers from it.

CREATE APPLICATION ROLE IF NOT EXISTS app_user;

CREATE OR ALTER VERSIONED SCHEMA core;
GRANT USAGE ON SCHEMA core TO APPLICATION ROLE app_user;

-- Not versioned: survives upgrades.
CREATE SCHEMA IF NOT EXISTS state;
CREATE SCHEMA IF NOT EXISTS services;
CREATE SCHEMA IF NOT EXISTS api;
GRANT USAGE ON SCHEMA api TO APPLICATION ROLE app_user;

CREATE TABLE IF NOT EXISTS state.inbox (
  source STRING, body STRING, occurred_at TIMESTAMP_TZ,
  added_at TIMESTAMP_TZ DEFAULT CURRENT_TIMESTAMP()
);
CREATE STAGE IF NOT EXISTS state.batches ENCRYPTION = (TYPE = 'SNOWFLAKE_SSE');

-- Every episode is visible to this group, and every caller of the API searches as it.
-- ponytail: one org-wide audience; per-role ACLs when consumers need them.
CREATE OR REPLACE FUNCTION core.audience() RETURNS STRING AS $$ 'members' $$;

-- Provision (and re-provision after upgrades): data database, storage egress, engine.
CREATE OR REPLACE PROCEDURE core.provision()
RETURNS STRING LANGUAGE SQL EXECUTE AS OWNER AS
$$
DECLARE
  db STRING DEFAULT CURRENT_DATABASE() || '_DATA';
  pool STRING DEFAULT CURRENT_DATABASE() || '_POOL';
  eai STRING DEFAULT CURRENT_DATABASE() || '_STORAGE';
  info VARIANT;
  bucket STRING;
  region STRING;
  hosts STRING;
BEGIN
  EXECUTE IMMEDIATE 'CREATE DATABASE IF NOT EXISTS ' || db || ' CATALOG = ''SNOWFLAKE'' EXTERNAL_VOLUME = ''SNOWFLAKE_MANAGED''';
  EXECUTE IMMEDIATE 'CREATE SCHEMA IF NOT EXISTS ' || db || '.probe';
  EXECUTE IMMEDIATE 'CREATE ICEBERG TABLE IF NOT EXISTS ' || db || '.probe.t (a INT) CATALOG = ''SNOWFLAKE'' EXTERNAL_VOLUME = ''SNOWFLAKE_MANAGED''';
  -- The engine reads and writes Iceberg files directly (vended credentials): allow its bucket.
  info := PARSE_JSON(SYSTEM$GET_ICEBERG_TABLE_INFORMATION(:db || '.probe.t'));
  IF (NOT STARTSWITH(info:metadataLocation::STRING, 's3://')) THEN
    RETURN 'Unsupported: this version runs on Snowflake accounts hosted on AWS.';
  END IF;
  bucket := SPLIT_PART(SPLIT_PART(info:metadataLocation::STRING, '://', 2), '/', 1);
  region := LOWER(REPLACE(REPLACE(CURRENT_REGION(), 'AWS_', ''), '_', '-'));
  hosts := '''' || bucket || '.s3.' || region || '.amazonaws.com:443'', ''' || bucket || '.s3.amazonaws.com:443'', ''s3.' || region || '.amazonaws.com:443''';
  EXECUTE IMMEDIATE 'CREATE OR REPLACE NETWORK RULE state.storage_rule MODE = EGRESS TYPE = HOST_PORT VALUE_LIST = (' || hosts || ')';
  EXECUTE IMMEDIATE 'CREATE EXTERNAL ACCESS INTEGRATION IF NOT EXISTS ' || eai || ' ALLOWED_NETWORK_RULES = (state.storage_rule) ENABLED = TRUE';
  EXECUTE IMMEDIATE 'ALTER APPLICATION SET SPECIFICATION storage_access TYPE = EXTERNAL_ACCESS LABEL = ''Iceberg storage'' DESCRIPTION = ''Read and write the memory''''s Iceberg files in this account''''s Snowflake-managed storage'' HOST_PORTS = (' || hosts || ')';

  EXECUTE IMMEDIATE 'CREATE COMPUTE POOL IF NOT EXISTS ' || pool || ' MIN_NODES = 1 MAX_NODES = 2 INSTANCE_FAMILY = CPU_X64_S AUTO_RESUME = TRUE AUTO_SUSPEND_SECS = 3600';
  EXECUTE IMMEDIATE 'CREATE SERVICE IF NOT EXISTS services.engine IN COMPUTE POOL ' || pool ||
    ' EXTERNAL_ACCESS_INTEGRATIONS = (' || eai || ') MIN_INSTANCES = 1 MAX_INSTANCES = 1' ||
    ' FROM SPECIFICATION_TEMPLATE_FILE = ''service/engine.yaml'' USING (db => ''"' || CURRENT_DATABASE() || '"'', groups => ''"' || core.audience() || '"'')';

  -- Upgrades ship new specs/images: always apply the current one.
  EXECUTE IMMEDIATE 'ALTER SERVICE services.engine FROM SPECIFICATION_TEMPLATE_FILE = ''service/engine.yaml'' USING (db => ''"' || CURRENT_DATABASE() || '"'', groups => ''"' || core.audience() || '"'')';

  CREATE OR REPLACE FUNCTION api.search(q VARCHAR, k INT)
    RETURNS VARIANT SERVICE = services.engine ENDPOINT = api AS '/search';
  GRANT USAGE ON FUNCTION api.search(VARCHAR, INT) TO APPLICATION ROLE app_user;
  RETURN 'started: data in ' || db || ', engine in ' || pool ||
    '. Approve the "storage_access" app specification if you have not, then check CALL core.engine_status().';
END
$$;
GRANT USAGE ON PROCEDURE core.provision() TO APPLICATION ROLE app_user;

CREATE OR REPLACE PROCEDURE core.engine_status()
RETURNS VARIANT LANGUAGE SQL EXECUTE AS OWNER AS
$$
BEGIN
  RETURN PARSE_JSON(SYSTEM$GET_SERVICE_STATUS('services.engine'));
END
$$;
GRANT USAGE ON PROCEDURE core.engine_status() TO APPLICATION ROLE app_user;

-- Queue text for the memory: a Slack thread, a PR, a call transcript, a doc.
CREATE OR REPLACE PROCEDURE core.remember(source STRING, body STRING, occurred_at TIMESTAMP_TZ)
RETURNS STRING LANGUAGE SQL EXECUTE AS OWNER AS
$$
BEGIN
  INSERT INTO state.inbox (source, body, occurred_at) VALUES (:source, :body, :occurred_at);
  RETURN 'queued';
END
$$;
GRANT USAGE ON PROCEDURE core.remember(STRING, STRING, TIMESTAMP_TZ) TO APPLICATION ROLE app_user;

-- Extract facts from everything queued (Cortex, in this account) and commit episodes + facts.
CREATE OR REPLACE PROCEDURE core.ingest(model STRING)
RETURNS STRING LANGUAGE SQL EXECUTE AS OWNER AS
$$
DECLARE
  db STRING DEFAULT CURRENT_DATABASE() || '_DATA';
  pool STRING DEFAULT CURRENT_DATABASE() || '_POOL';
  eai STRING DEFAULT CURRENT_DATABASE() || '_STORAGE';
  batch STRING;
  -- Per-run tables: concurrent ingests never see (or delete) each other's rows.
  bt STRING DEFAULT 'state.batch_' || TO_VARCHAR(CURRENT_TIMESTAMP(), 'YYYYMMDDHH24MISSFF3') || '_' || UNIFORM(0, 999999, RANDOM());
  ft STRING DEFAULT bt || '_facts';
  n_eps INT;
  n_facts INT;
BEGIN
  batch := SPLIT_PART(bt, '.', 2);
  CREATE TRANSIENT TABLE IDENTIFIER(:bt) AS
    SELECT LOWER(SHA2(body, 256)) AS eid, ANY_VALUE(source) AS source, ANY_VALUE(body) AS body,
           DATE_PART(EPOCH_MICROSECOND, COALESCE(MIN(occurred_at), MIN(added_at))) AS occurred_us,
           MAX(added_at) AS added_at
    FROM state.inbox GROUP BY 1;
  SELECT COUNT(*) INTO :n_eps FROM IDENTIFIER(:bt);
  IF (n_eps = 0) THEN
    DROP TABLE IDENTIFIER(:bt);
    RETURN 'nothing queued';
  END IF;

  CREATE TRANSIENT TABLE IDENTIFIER(:ft) AS
  WITH replies AS (
    SELECT eid, body, occurred_us,
      TRY_PARSE_JSON(REGEXP_SUBSTR(REGEXP_REPLACE(SNOWFLAKE.CORTEX.COMPLETE(:model,
        'Extract durable facts a teammate would want remembered from this text.\n\nKinds:\n' ||
        '- decision: something decided or proposed, with status\n- issue: a problem, bug or risk\n' ||
        '- owner: who owns or is doing something\n- how_it_works: how a feature or system behaves\n' ||
        '- how_to_enable: how to turn something on or configure it (exact flag/setting)\n' ||
        '- supports: whether something is supported (yes/no + detail)\n- shipped_in / changed_in: where and when something shipped or changed\n' ||
        '- requested_by: who asked for something\n\nRules:\n- Only facts the text states outright. No guesses.\n' ||
        '- quote = an exact, verbatim span of the text (under 300 chars) supporting the fact.\n' ||
        '- feature = the short name of the thing the fact is about.\n\n' ||
        'Reply with JSON only: {"rows": [{"kind": str, "feature": str, "value": str, "quote": str}]}. ' ||
        'Return {"rows": []} when there is nothing.\n\nText:\n' || body),
        '<think>[\\s\\S]*?</think>', ''), '\\{[\\s\\S]*\\}')) AS j
    FROM IDENTIFIER(:bt)
  )
  SELECT UUID_STRING() AS fact_id, LOWER(TRIM(r.value:feature::STRING)) AS entity,
         r.value:kind::STRING AS predicate,
         '(' || r.value:kind::STRING || ') ' || r.value:value::STRING AS value,
         occurred_us, eid
  FROM replies, LATERAL FLATTEN(input => j:rows) r
  WHERE r.value:kind::STRING IN ('decision','issue','owner','how_it_works','how_to_enable','supports','shipped_in','changed_in','requested_by')
    AND NULLIF(TRIM(r.value:feature::STRING), '') IS NOT NULL
    AND CONTAINS(REGEXP_REPLACE(LOWER(body), '[^a-z0-9]+', ' '),
                 TRIM(REGEXP_REPLACE(LOWER(r.value:quote::STRING), '[^a-z0-9]+', ' ')));
  SELECT COUNT(*) INTO :n_facts FROM IDENTIFIER(:ft);

  EXECUTE IMMEDIATE 'COPY INTO @state.batches/' || batch || '/episodes.jsonl FROM (SELECT OBJECT_CONSTRUCT(' ||
    '''episode_id'', eid, ''source'', source, ''occurred_at'', occurred_us, ''scope'', ''org'', ' ||
    '''acl'', ARRAY_CONSTRUCT(''group:' || core.audience() || '''), ''body'', body) FROM ' || bt || ') ' ||
    'FILE_FORMAT = (TYPE = JSON COMPRESSION = NONE) SINGLE = TRUE OVERWRITE = TRUE MAX_FILE_SIZE = 5368709120';
  EXECUTE IMMEDIATE 'COPY INTO @state.batches/' || batch || '/facts.jsonl FROM (SELECT OBJECT_CONSTRUCT(' ||
    '''fact_id'', fact_id, ''scope'', ''org'', ''entity'', entity, ''predicate'', predicate, ''value'', value, ' ||
    '''valid_from'', occurred_us, ''source_episodes'', ARRAY_CONSTRUCT(eid)) FROM ' || ft || ') ' ||
    'FILE_FORMAT = (TYPE = JSON COMPRESSION = NONE) SINGLE = TRUE OVERWRITE = TRUE MAX_FILE_SIZE = 5368709120';

  EXECUTE IMMEDIATE 'EXECUTE JOB SERVICE IN COMPUTE POOL ' || pool || ' NAME = services.load_' || batch ||
    ' EXTERNAL_ACCESS_INTEGRATIONS = (' || eai || ')' ||
    ' FROM SPECIFICATION_TEMPLATE_FILE = ''service/load.yaml'' USING (db => ''"' || db || '"'', batch => ''"' || batch || '"'')';

  -- Committed (a failed job raises above, keeping the inbox): drop only what this run covered.
  DELETE FROM state.inbox i USING IDENTIFIER(:bt) b
    WHERE LOWER(SHA2(i.body, 256)) = b.eid AND i.added_at <= b.added_at;
  DROP TABLE IDENTIFIER(:bt);
  DROP TABLE IDENTIFIER(:ft);
  EXECUTE IMMEDIATE 'REMOVE @state.batches/' || batch || '/';
  EXECUTE IMMEDIATE 'DROP SERVICE IF EXISTS services.load_' || batch;
  RETURN 'remembered ' || n_eps || ' episodes, ' || n_facts || ' facts';
END
$$;
GRANT USAGE ON PROCEDURE core.ingest(STRING) TO APPLICATION ROLE app_user;

-- Ask the memory: retrieve the best-matching facts and answer from them with Cortex.
CREATE OR REPLACE PROCEDURE core.ask(q STRING, model STRING)
RETURNS STRING LANGUAGE SQL EXECUTE AS OWNER AS
$$
DECLARE
  facts STRING;
  answer STRING;
BEGIN
  SELECT TO_VARCHAR(api.search(:q, 15)) INTO :facts;
  SELECT TRIM(REGEXP_REPLACE(SNOWFLAKE.CORTEX.COMPLETE(:model,
    'Answer the question using only these facts from the team memory (JSON, best match first). ' ||
    'Be concise and name the people, features and dates involved. If the facts do not answer it, say "unknown".' ||
    '\n\nFacts: ' || :facts || '\n\nQuestion: ' || :q), '<think>[\\s\\S]*?</think>', '')) INTO :answer;
  RETURN answer;
END
$$;
GRANT USAGE ON PROCEDURE core.ask(STRING, STRING) TO APPLICATION ROLE app_user;

-- Recent engine logs, for troubleshooting (share with support if asked).
CREATE OR REPLACE PROCEDURE core.engine_logs(lines INT)
RETURNS STRING LANGUAGE SQL EXECUTE AS OWNER AS
$$
BEGIN
  RETURN SYSTEM$GET_SERVICE_LOGS('services.engine', 0, 'main', :lines);
END
$$;
GRANT USAGE ON PROCEDURE core.engine_logs(INT) TO APPLICATION ROLE app_user;

CREATE OR REPLACE PROCEDURE core.probe()
RETURNS STRING LANGUAGE SQL EXECUTE AS OWNER AS
$$
BEGIN
  EXECUTE IMMEDIATE 'EXECUTE JOB SERVICE IN COMPUTE POOL ' || CURRENT_DATABASE() || '_POOL NAME = services.probe' ||
    ' FROM SPECIFICATION_TEMPLATE_FILE = ''service/probe.yaml'' USING (app => ''"' || CURRENT_DATABASE() || '"'')';
  LET logs STRING := SYSTEM$GET_SERVICE_LOGS('services.probe', 0, 'main', 50);
  DROP SERVICE services.probe;
  RETURN logs;
END
$$;
GRANT USAGE ON PROCEDURE core.probe() TO APPLICATION ROLE app_user;
