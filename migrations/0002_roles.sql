-- JennyDB schema, migration 2: roles and row-level security (SPEC 5.2).
-- Needs CREATEROLE unless the four jennydb_* roles already exist on the server.
-- `jennydb init --no-roles` skips this file.

-- SPEC-CONFLICT (5.2 vs 1.3): roles are shared by every database on a server, and one
-- tenant is one database. Plain CREATE ROLE would fail for the second tenant on the same
-- server, so each role is created only if it is missing. Role membership is (re)granted
-- either way.
DO $$
DECLARE
  spec record;
BEGIN
  FOR spec IN
    SELECT * FROM (VALUES
      ('jennydb_reader', NULL),
      ('jennydb_agent',  'jennydb_reader'),
      ('jennydb_merger', 'jennydb_agent'),
      ('jennydb_admin',  'jennydb_merger')) AS t(name, parent)
  LOOP
    -- A role of this name that already exists is shared with every other JennyDB
    -- database on the server. It is trusted only if it is a plain group role: one that
    -- can log in, or carries server-wide powers, would be a way into this database.
    IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = spec.name
               AND (rolcanlogin OR rolsuper OR rolcreaterole OR rolcreatedb OR rolbypassrls OR rolreplication)) THEN
      RAISE EXCEPTION 'role % already exists and is not a plain group role (it can log in or has server-wide attributes)', spec.name
        USING ERRCODE = 'insufficient_privilege',
              HINT = 'Have a server admin check who created it, then: ALTER ROLE ' || spec.name || ' NOLOGIN NOSUPERUSER NOCREATEROLE NOCREATEDB NOBYPASSRLS NOREPLICATION;';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = spec.name) THEN
      BEGIN
        EXECUTE format('CREATE ROLE %I NOLOGIN', spec.name);
      EXCEPTION WHEN duplicate_object OR unique_violation THEN
        NULL;  -- created concurrently by another database's init
      END;
    END IF;
    IF spec.parent IS NOT NULL AND NOT pg_catalog.pg_has_role(spec.name, spec.parent, 'MEMBER') THEN
      EXECUTE format('GRANT %I TO %I', spec.parent, spec.name);
    END IF;
  END LOOP;
END $$;

GRANT USAGE ON SCHEMA jennydb TO jennydb_reader;
GRANT SELECT ON ALL TABLES IN SCHEMA jennydb TO jennydb_reader;
-- SPEC-CONFLICT (5.2): the spec grants EXECUTE on ALL functions in the schema to readers.
-- That would hand every role the SECURITY DEFINER audit function, which is enough to
-- attach it to a table of one's own and run code as the schema owner. Functions are
-- granted one by one instead.
GRANT EXECUTE ON FUNCTION jennydb.caller() TO jennydb_reader;

-- agent: append-only tables are INSERT only.
--
-- Hardening (amendment to SPEC 5.2, approved 2026-12-08; see docs/security.md): the
-- grants are per column. The columns an agent may NOT write are the ones the database
-- stamps (db_user, created_xid, inserted_at, created_at, at) and the ones that carry
-- authority (refs.protected, refs.legal_hold, refs.owner, refs.kind, and the status and
-- result of a merge request).
GRANT INSERT (id, kind, codec, raw_size, data) ON jennydb.objects TO jennydb_agent;
GRANT INSERT ON jennydb.object_refs TO jennydb_agent;
GRANT INSERT (id, kind, content_type, payload_tag, payload_id, payload_size, attrs, canonical_key)
  ON jennydb.nodes TO jennydb_agent;
GRANT INSERT ON jennydb.node_parents TO jennydb_agent;
GRANT INSERT (id, author, message, generation, idempotency_key, created_at) ON jennydb.commits TO jennydb_agent;
GRANT INSERT ON jennydb.commit_parents, jennydb.commit_adds, jennydb.commit_retracts, jennydb.commit_paths
  TO jennydb_agent;
GRANT INSERT (node_id, commit_id, agent, model, session) ON jennydb.attestations TO jennydb_agent;

-- No table-level UPDATE or DELETE for agents on these tables: either one would also
-- permit LOCK TABLE in exclusive mode. Rows are removed through jennydb.delete_ref and
-- jennydb.release_lease.
GRANT INSERT (name, commit_id, expires_at), UPDATE (commit_id, updated_at, expires_at)
  ON jennydb.refs TO jennydb_agent;
GRANT INSERT (key, holder, expires_at), UPDATE (holder, acquired_at, expires_at)
  ON jennydb.leases TO jennydb_agent;
GRANT INSERT (key, value, updated_by), UPDATE (value, version, updated_by, updated_at)
  ON jennydb.kv TO jennydb_agent;
GRANT INSERT (source, source_commit, target, policy, enqueued_by) ON jennydb.merge_queue TO jennydb_agent;
GRANT USAGE ON ALL SEQUENCES IN SCHEMA jennydb TO jennydb_agent;
GRANT EXECUTE ON FUNCTION jennydb.delete_ref(text), jennydb.release_lease(text, text) TO jennydb_agent;

-- merger: processes the queue and conflicts. It moves any branch, including protected
-- ones, through the refs_merger policy below, with the same column grants as an agent:
-- it cannot delete or re-create other people's refs, change who owns a branch or whether
-- it is protected, or rewrite who asked for a merge.
GRANT UPDATE (status, attempts, error_code, error_detail, result_commit, started_at, finished_at)
  ON jennydb.merge_queue TO jennydb_merger;
GRANT INSERT, UPDATE (status, resolved_by, resolved_at) ON jennydb.conflicts TO jennydb_merger;

-- admin: garbage collection needs DELETE; protecting branches, legal holds and
-- overriding leases need full access to those tables.
GRANT DELETE ON ALL TABLES IN SCHEMA jennydb TO jennydb_admin;
-- ...but not on the two tables that record what happened to the installation itself.
REVOKE DELETE ON jennydb.audit_log, jennydb.schema_migrations FROM jennydb_admin;
GRANT INSERT, UPDATE ON jennydb.refs, jennydb.leases, jennydb.kv TO jennydb_admin;

-- Hardening of the spec's policies: ownership is decided by jennydb.caller() (see 0001),
-- a branch under legal hold is frozen for its owner, agents no longer delete directly,
-- and the merger may only UPDATE (the spec's FOR ALL let it delete and re-create main).
ALTER TABLE jennydb.refs ENABLE ROW LEVEL SECURITY;
CREATE POLICY refs_read   ON jennydb.refs FOR SELECT USING (true);
CREATE POLICY refs_insert ON jennydb.refs FOR INSERT TO jennydb_agent
  WITH CHECK (NOT protected AND NOT legal_hold AND kind = 'branch' AND owner = jennydb.caller());
CREATE POLICY refs_update ON jennydb.refs FOR UPDATE TO jennydb_agent
  USING (NOT protected AND NOT legal_hold AND owner = jennydb.caller())
  WITH CHECK (NOT protected AND NOT legal_hold AND owner = jennydb.caller());
CREATE POLICY refs_merger ON jennydb.refs FOR UPDATE TO jennydb_merger USING (true) WITH CHECK (true);
CREATE POLICY refs_admin  ON jennydb.refs FOR ALL TO jennydb_admin USING (true) WITH CHECK (true);

-- A lease can be extended or taken over only by the database role that holds it, or by
-- anyone once it has expired. The holder name alone is not enough, because it is whatever
-- the client says it is. A lease cannot be made to last longer than 30 days.
ALTER TABLE jennydb.leases ENABLE ROW LEVEL SECURITY;
CREATE POLICY leases_read   ON jennydb.leases FOR SELECT USING (true);
CREATE POLICY leases_insert ON jennydb.leases FOR INSERT TO jennydb_agent
  WITH CHECK (expires_at <= now() + interval '31 days');
CREATE POLICY leases_update ON jennydb.leases FOR UPDATE TO jennydb_agent
  USING (db_user = jennydb.caller() OR expires_at < now())
  WITH CHECK (expires_at <= now() + interval '31 days');
CREATE POLICY leases_admin  ON jennydb.leases FOR ALL TO jennydb_admin USING (true) WITH CHECK (true);

INSERT INTO jennydb.schema_migrations (version) VALUES (2);
