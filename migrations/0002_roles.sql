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
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA jennydb TO jennydb_reader;

-- agent：只增表只能 INSERT
GRANT INSERT ON jennydb.objects, jennydb.object_refs, jennydb.nodes, jennydb.node_parents,
  jennydb.commits, jennydb.commit_parents, jennydb.commit_adds, jennydb.commit_retracts,
  jennydb.commit_paths, jennydb.attestations TO jennydb_agent;
GRANT INSERT, UPDATE, DELETE ON jennydb.refs, jennydb.leases, jennydb.kv TO jennydb_agent;
GRANT INSERT ON jennydb.merge_queue TO jennydb_agent;
GRANT USAGE ON ALL SEQUENCES IN SCHEMA jennydb TO jennydb_agent;

-- merger：处理队列与冲突
GRANT UPDATE ON jennydb.merge_queue TO jennydb_merger;
GRANT INSERT, UPDATE ON jennydb.conflicts TO jennydb_merger;

-- admin：垃圾回收需要删除
GRANT DELETE ON ALL TABLES IN SCHEMA jennydb TO jennydb_admin;

ALTER TABLE jennydb.refs ENABLE ROW LEVEL SECURITY;
CREATE POLICY refs_read   ON jennydb.refs FOR SELECT USING (true);
CREATE POLICY refs_insert ON jennydb.refs FOR INSERT TO jennydb_agent
  WITH CHECK (NOT protected AND kind = 'branch' AND owner = current_user);
CREATE POLICY refs_update ON jennydb.refs FOR UPDATE TO jennydb_agent
  USING (NOT protected AND owner = current_user) WITH CHECK (NOT protected AND owner = current_user);
CREATE POLICY refs_delete ON jennydb.refs FOR DELETE TO jennydb_agent
  USING (NOT protected AND NOT legal_hold AND owner = current_user);
CREATE POLICY refs_merger ON jennydb.refs FOR ALL TO jennydb_merger USING (true) WITH CHECK (true);

INSERT INTO jennydb.schema_migrations (version) VALUES (2);
