-- Run as the database owner with an existing, dedicated connector login.
-- psql -X -v connector_role=tokencraft_example -f grant-example-connector.sql
\set ON_ERROR_STOP on
BEGIN;
SET LOCAL search_path = pg_catalog;
SELECT set_config('tokencraft.example_role', :'connector_role', true) AS connector_role_name \gset

CREATE SCHEMA IF NOT EXISTS tokencraft_example;
CREATE TABLE IF NOT EXISTS tokencraft_example.jobs (
    handle text COLLATE "C" PRIMARY KEY CHECK (handle ~ '^[0-9a-f]{64}$'),
    job jsonb NOT NULL CHECK (jsonb_typeof(job) = 'object' AND octet_length(job::text) <= 256)
);

DO $grants$
DECLARE
    connector_name text := current_setting('tokencraft.example_role');
    connector_oid oid;
    receipt_table regclass := 'tokencraft_example.jobs'::regclass;
    migration_table regclass := to_regclass('public._sqlx_migrations');
BEGIN
    SELECT oid INTO connector_oid FROM pg_roles WHERE rolname = connector_name AND rolcanlogin;
    IF connector_oid IS NULL THEN
        RAISE EXCEPTION 'Create a dedicated example connector login before applying these grants';
    END IF;
    IF EXISTS (
        SELECT 1 FROM pg_roles
        WHERE (pg_has_role(connector_oid, oid, 'SET') OR pg_has_role(connector_oid, oid, 'USAGE'))
          AND (rolsuper OR rolcreaterole OR rolcreatedb OR rolreplication OR rolbypassrls
               OR rolname IN ('pg_read_all_data', 'pg_write_all_data')
               OR has_schema_privilege(oid, 'tokencraft_example', 'CREATE')
               OR has_schema_privilege(oid, 'public', 'CREATE')
               OR (migration_table IS NOT NULL AND has_table_privilege(oid, migration_table, 'SELECT')))
    ) THEN
        RAISE EXCEPTION 'Use an unprivileged example connector login separate from the gateway';
    END IF;

    REVOKE ALL ON SCHEMA tokencraft_example FROM PUBLIC;
    REVOKE ALL ON TABLE tokencraft_example.jobs FROM PUBLIC;
    EXECUTE format('GRANT CONNECT ON DATABASE %I TO %I', current_database(), connector_name);
    EXECUTE format('GRANT USAGE ON SCHEMA tokencraft_example TO %I', connector_name);
    EXECUTE format('GRANT SELECT, INSERT ON TABLE tokencraft_example.jobs TO %I', connector_name);
    IF EXISTS (
        SELECT 1 FROM pg_roles
        WHERE (pg_has_role(connector_oid, oid, 'SET') OR pg_has_role(connector_oid, oid, 'USAGE'))
          AND (has_table_privilege(oid, receipt_table, 'UPDATE, DELETE, TRUNCATE, TRIGGER, MAINTAIN')
               OR has_any_column_privilege(oid, receipt_table, 'UPDATE'))
    ) THEN
        RAISE EXCEPTION 'Example connector login has extra job store privileges';
    END IF;
END
$grants$;

COMMIT;
