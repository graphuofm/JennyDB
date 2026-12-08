-- JennyDB schema, migration 1 (SPEC 5.1).
-- Standard SQL and PL/pgSQL only: no extensions, runs on Amazon RDS without superuser.
-- Released migrations are never edited; add a new numbered file instead.

CREATE SCHEMA IF NOT EXISTS jennydb;

CREATE DOMAIN jennydb.hash AS bytea CHECK (octet_length(VALUE) = 32);

CREATE TABLE jennydb.schema_migrations (
  version    int PRIMARY KEY,
  applied_at timestamptz NOT NULL DEFAULT now()
);

-- 内容寻址对象：只增，写入一律 INSERT ... ON CONFLICT (id) DO NOTHING
CREATE TABLE jennydb.objects (
  id         jennydb.hash PRIMARY KEY,
  kind       smallint NOT NULL CHECK (kind BETWEEN 1 AND 4),   -- 1 chunk 2 blob 3 node 4 commit
  codec      smallint NOT NULL CHECK (codec IN (0, 1)),        -- 0 原样 1 zstd
  raw_size   integer  NOT NULL CHECK (raw_size >= 0),
  data       bytea    NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE jennydb.objects ALTER COLUMN data SET STORAGE EXTERNAL;  -- 已压缩，禁用 TOAST 二次压缩

-- 对象之间的引用（Blob→Chunk、Node→内容、JSON 拆分引用），供垃圾回收使用
CREATE TABLE jennydb.object_refs (
  src jennydb.hash NOT NULL,
  dst jennydb.hash NOT NULL,
  PRIMARY KEY (src, dst)
);
CREATE INDEX ON jennydb.object_refs (dst);

-- Node 的可查询投影（真相在 objects 里，这张表可以重建）
CREATE TABLE jennydb.nodes (
  id            jennydb.hash PRIMARY KEY REFERENCES jennydb.objects(id),
  kind          text     NOT NULL,
  content_type  text     NOT NULL DEFAULT 'application/octet-stream',
  payload_tag   smallint CHECK (payload_tag IN (1, 2)),
  payload_id    jennydb.hash,
  payload_size  bigint,
  attrs         jsonb    NOT NULL DEFAULT '{}',
  canonical_key jennydb.hash,
  created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON jennydb.nodes (kind);
CREATE INDEX ON jennydb.nodes USING gin (attrs jsonb_path_ops);
CREATE INDEX ON jennydb.nodes (canonical_key) WHERE canonical_key IS NOT NULL;

CREATE TABLE jennydb.node_parents (
  child  jennydb.hash NOT NULL,
  ord    smallint     NOT NULL,
  parent jennydb.hash NOT NULL,
  PRIMARY KEY (child, ord)
);
CREATE INDEX ON jennydb.node_parents (parent);

-- 提交的可查询投影
CREATE TABLE jennydb.commits (
  id              jennydb.hash PRIMARY KEY REFERENCES jennydb.objects(id),
  author          text   NOT NULL,
  message         text,
  generation      bigint NOT NULL,
  idempotency_key text,
  created_at      timestamptz NOT NULL
);
CREATE UNIQUE INDEX ON jennydb.commits (author, idempotency_key) WHERE idempotency_key IS NOT NULL;

CREATE TABLE jennydb.commit_parents (
  commit_id jennydb.hash NOT NULL REFERENCES jennydb.commits(id),
  ord       smallint     NOT NULL,
  parent_id jennydb.hash NOT NULL REFERENCES jennydb.commits(id),
  PRIMARY KEY (commit_id, ord)
);
CREATE INDEX ON jennydb.commit_parents (parent_id);

CREATE TABLE jennydb.commit_adds (
  commit_id jennydb.hash NOT NULL,
  node_id   jennydb.hash NOT NULL,
  PRIMARY KEY (commit_id, node_id)
);
CREATE INDEX ON jennydb.commit_adds (node_id);

CREATE TABLE jennydb.commit_retracts (
  commit_id jennydb.hash NOT NULL,
  node_id   jennydb.hash NOT NULL,
  PRIMARY KEY (commit_id, node_id)
);

CREATE TABLE jennydb.commit_paths (
  commit_id jennydb.hash NOT NULL,
  path      text         NOT NULL,
  node_id   jennydb.hash,                 -- NULL = 删除
  PRIMARY KEY (commit_id, path)
);
CREATE INDEX ON jennydb.commit_paths (path);

CREATE TABLE jennydb.attestations (
  node_id   jennydb.hash NOT NULL,
  commit_id jennydb.hash NOT NULL,
  agent     text NOT NULL,
  model     text,
  session   text,
  at        timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (node_id, commit_id)
);

-- 分支与标签
CREATE TABLE jennydb.refs (
  name       text PRIMARY KEY CHECK (name ~ '^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$' AND length(name) <= 255),
  commit_id  jennydb.hash NOT NULL REFERENCES jennydb.commits(id),
  kind       text    NOT NULL DEFAULT 'branch' CHECK (kind IN ('branch', 'tag')),
  protected  boolean NOT NULL DEFAULT false,
  legal_hold boolean NOT NULL DEFAULT false,
  owner      text    NOT NULL DEFAULT current_user,
  expires_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);

-- 协调层
CREATE TABLE jennydb.leases (
  key         text PRIMARY KEY,
  holder      text NOT NULL,
  acquired_at timestamptz NOT NULL DEFAULT now(),
  expires_at  timestamptz NOT NULL
);
CREATE TABLE jennydb.kv (
  key        text PRIMARY KEY,
  value      jsonb  NOT NULL,
  version    bigint NOT NULL DEFAULT 1,
  updated_by text   NOT NULL,
  updated_at timestamptz NOT NULL DEFAULT now()
);

-- 合并队列与冲突
CREATE TABLE jennydb.merge_queue (
  id            bigserial PRIMARY KEY,
  source        text NOT NULL,
  source_commit jennydb.hash NOT NULL,       -- 入队时快照：只合并当时的内容
  target        text NOT NULL,
  policy        jsonb NOT NULL DEFAULT '{}',
  status        text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'done', 'failed')),
  attempts      int  NOT NULL DEFAULT 0,
  error_code    text,
  error_detail  text,
  result_commit jennydb.hash,
  enqueued_by   text NOT NULL,
  enqueued_at   timestamptz NOT NULL DEFAULT now(),
  started_at    timestamptz,
  finished_at   timestamptz
);
CREATE INDEX ON jennydb.merge_queue (status, id);

CREATE TABLE jennydb.conflicts (
  id           bigserial PRIMARY KEY,
  merge_commit jennydb.hash NOT NULL,
  target       text NOT NULL,
  path         text NOT NULL,
  base_node    jennydb.hash,
  ours_node    jennydb.hash,
  theirs_node  jennydb.hash,
  status       text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved')),
  resolved_by  text,
  resolved_at  timestamptz
);
CREATE INDEX ON jennydb.conflicts (target, status);

-- 审计：按分支各自一条哈希链
CREATE TABLE jennydb.audit_log (
  id         bigserial PRIMARY KEY,
  ref_name   text NOT NULL,
  at         timestamptz NOT NULL DEFAULT now(),
  actor      text NOT NULL DEFAULT current_user,
  action     text NOT NULL,              -- create / update / delete
  old_commit jennydb.hash,
  new_commit jennydb.hash,
  prev_hash  bytea,
  hash       bytea NOT NULL
);
CREATE INDEX ON jennydb.audit_log (ref_name, id);

-- The role a write is attributed to. current_user cannot be used for this: inside a
-- SECURITY DEFINER function it is the function owner, and a member of a group role can
-- hide behind it with SET ROLE jennydb_agent. So: the role chosen with SET ROLE, unless
-- that is one of the shared jennydb group roles (or there is none), in which case the
-- login role. An agent can only SET ROLE to roles it is a member of.
CREATE FUNCTION jennydb.caller() RETURNS text LANGUAGE sql STABLE
SET search_path = pg_catalog, pg_temp AS $$
  SELECT CASE
    WHEN current_setting('role') IN ('none', 'jennydb_reader', 'jennydb_agent', 'jennydb_merger', 'jennydb_admin')
    THEN session_user::text
    ELSE current_setting('role')
  END
$$;

-- SPEC-CONFLICT (5.1 vs 5.2): the spec's audit_refs() runs with the caller's rights, but
-- 5.2 gives no role INSERT on audit_log, so with roles enabled no agent could create or
-- move a branch. Granting INSERT instead would let agents forge audit rows. The function
-- is therefore SECURITY DEFINER with a pinned search_path.
--
-- Because it runs as the owner, it must only ever run for jennydb.refs: anyone who could
-- attach it to a table of their own would control the row type it reads and could run
-- code as the owner. Two independent guards: nobody is granted EXECUTE on it (attaching a
-- trigger needs EXECUTE), and it refuses any other table before touching the row.
--
-- The hash input uses the timestamp as integer microseconds instead of now()::text, whose
-- rendering depends on the session TimeZone/DateStyle and could not be re-verified later.
-- The timestamp is the wall clock, not the transaction start, so an entry cannot be
-- backdated by keeping a transaction open.
CREATE FUNCTION jennydb.audit_refs() RETURNS trigger LANGUAGE plpgsql
SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  r jennydb.refs; act text; prev bytea; who text; ts timestamptz;
BEGIN
  IF TG_RELID <> 'jennydb.refs'::regclass THEN
    RAISE EXCEPTION 'jennydb.audit_refs() can only be used on jennydb.refs'
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  ts := clock_timestamp();
  who := jennydb.caller();
  IF TG_OP = 'DELETE' THEN r := OLD; act := 'delete'; ELSE r := NEW; act := lower(TG_OP); END IF;
  SELECT hash INTO prev FROM jennydb.audit_log WHERE ref_name = r.name ORDER BY id DESC LIMIT 1;
  INSERT INTO jennydb.audit_log (ref_name, at, actor, action, old_commit, new_commit, prev_hash, hash)
  VALUES (r.name, ts, who, act,
          CASE WHEN TG_OP <> 'INSERT' THEN OLD.commit_id END,
          CASE WHEN TG_OP <> 'DELETE' THEN NEW.commit_id END,
          prev,
          sha256(coalesce(prev, '\x'::bytea) || convert_to(concat_ws('|', r.name, act,
                 encode(CASE WHEN TG_OP <> 'INSERT' THEN OLD.commit_id END, 'hex'),
                 encode(CASE WHEN TG_OP <> 'DELETE' THEN NEW.commit_id END, 'hex'),
                 who, (extract(epoch FROM ts) * 1000000)::bigint::text), 'UTF8')));
  RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION jennydb.audit_refs() FROM PUBLIC;
-- Each entry links to the one before it, so no two entries of a branch share a
-- predecessor. A transaction working from a stale snapshot fails here instead of forking
-- the chain.
CREATE UNIQUE INDEX audit_log_chain ON jennydb.audit_log (ref_name, prev_hash) NULLS NOT DISTINCT;
-- Beyond the spec: changes to protection, legal hold and ownership are audited too (the
-- entry shows who and when; the commit columns are then equal). Un-protecting main must
-- not be the one change that leaves no trace.
CREATE TRIGGER refs_audit AFTER INSERT OR UPDATE OF commit_id, protected, legal_hold, owner OR DELETE ON jennydb.refs
  FOR EACH ROW EXECUTE FUNCTION jennydb.audit_refs();

-- =====================================================================================
-- Hardening (amendment to SPEC 5.1, approved 2026-12-08; see docs/security.md).
--
-- Everything above is the schema as printed in the spec. The additions below close
-- gaps found in a security review: Postgres cannot check BLAKE3 hashes or decode
-- objects, so the query tables are written by clients, and a client with database
-- credentials could otherwise rewrite history it does not own.
-- =====================================================================================

-- Who and when, stamped by the database. With roles installed (0002), agents may not
-- supply these columns, so they cannot be forged.
--   db_user      the database role that wrote the row
--   created_xid  the transaction that wrote the row
--   inserted_at  the start time of that transaction, as the server saw it
ALTER TABLE jennydb.objects      ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();
ALTER TABLE jennydb.nodes        ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();
ALTER TABLE jennydb.nodes        ADD COLUMN created_xid xid8 NOT NULL DEFAULT pg_current_xact_id();
ALTER TABLE jennydb.commits      ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();
ALTER TABLE jennydb.commits      ADD COLUMN created_xid xid8 NOT NULL DEFAULT pg_current_xact_id();
ALTER TABLE jennydb.commits      ADD COLUMN inserted_at timestamptz NOT NULL DEFAULT now();
ALTER TABLE jennydb.attestations ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();
ALTER TABLE jennydb.leases       ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();
ALTER TABLE jennydb.kv           ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();
ALTER TABLE jennydb.merge_queue  ADD COLUMN db_user text NOT NULL DEFAULT jennydb.caller();

ALTER TABLE jennydb.refs ALTER COLUMN owner SET DEFAULT jennydb.caller();

-- A retry key belongs to the role that used it: another role cannot take (author, key)
-- first and have its commit returned as the answer to someone else's retry.
DROP INDEX jennydb.commits_author_idempotency_key_idx;
CREATE UNIQUE INDEX commits_idempotency ON jennydb.commits (db_user, author, idempotency_key)
  WHERE idempotency_key IS NOT NULL;

-- A ref must not look like an object id: ids and id prefixes (8 or more hex digits) are
-- accepted wherever a ref name is, and a branch named like a commit would shadow it.
ALTER TABLE jennydb.refs ADD CONSTRAINT refs_name_is_not_an_id CHECK (name !~ '^[0-9a-f]{8,64}$');

-- Cheap consistency checks the database can do on its own.
ALTER TABLE jennydb.objects ADD CONSTRAINT objects_raw_size_matches
  CHECK (codec <> 0 OR octet_length(data) = raw_size);
ALTER TABLE jennydb.objects ADD CONSTRAINT objects_chunk_size
  CHECK (kind <> 1 OR raw_size <= 65536);

-- Times that clients write must be real times. 'infinity' cannot be turned into a number,
-- so a single such row would make every listing that includes it fail for everyone; and
-- a time after the year 9999 cannot be represented by every client.
ALTER TABLE jennydb.refs ADD CONSTRAINT refs_times_in_range CHECK (
  (expires_at IS NULL OR (expires_at >= timestamptz '1970-01-01 00:00:00+00'
                          AND expires_at <= timestamptz '9999-12-31 23:59:59+00'))
  AND updated_at >= timestamptz '1970-01-01 00:00:00+00'
  AND updated_at <= timestamptz '9999-12-31 23:59:59+00');
ALTER TABLE jennydb.leases ADD CONSTRAINT leases_times_in_range CHECK (
  expires_at >= timestamptz '1970-01-01 00:00:00+00'
  AND expires_at <= timestamptz '9999-12-31 23:59:59+00'
  AND acquired_at >= timestamptz '1970-01-01 00:00:00+00'
  AND acquired_at <= timestamptz '9999-12-31 23:59:59+00');
ALTER TABLE jennydb.kv ADD CONSTRAINT kv_times_in_range CHECK (
  updated_at >= timestamptz '1970-01-01 00:00:00+00'
  AND updated_at <= timestamptz '9999-12-31 23:59:59+00');
-- The time of a commit is part of the commit object, whose format allows later years.
ALTER TABLE jennydb.commits ADD CONSTRAINT commits_time_is_finite CHECK (isfinite(created_at));

-- A commit is immutable once its transaction ends: its parents, adds, retracts, paths
-- and attestations can only be written by the transaction that creates the commit.
-- Without this, anyone who may insert into these tables could add rows to a commit that
-- protected `main` already contains, and change what `main` shows without a merge.
--
-- "The same transaction" is checked with the transaction id AND its start time, both
-- stamped by the database. The id alone could repeat in a database restored from a dump
-- (the counter starts again); the time alone could coincide for two transactions.
CREATE FUNCTION jennydb.require_new_commit() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF EXISTS (
    SELECT 1 FROM new_rows n
    WHERE NOT EXISTS (
      SELECT 1 FROM jennydb.commits c
      WHERE c.id = n.commit_id AND c.created_xid = pg_current_xact_id() AND c.inserted_at = now())
  ) THEN
    RAISE EXCEPTION 'rows of table % can only be written by the transaction that creates their commit', TG_TABLE_NAME
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  RETURN NULL;
END $$;

CREATE TRIGGER commit_parents_new_commit AFTER INSERT ON jennydb.commit_parents
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_new_commit();
CREATE TRIGGER commit_adds_new_commit AFTER INSERT ON jennydb.commit_adds
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_new_commit();
CREATE TRIGGER commit_retracts_new_commit AFTER INSERT ON jennydb.commit_retracts
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_new_commit();
CREATE TRIGGER commit_paths_new_commit AFTER INSERT ON jennydb.commit_paths
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_new_commit();
CREATE TRIGGER attestations_new_commit AFTER INSERT ON jennydb.attestations
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_new_commit();

-- The same for a Node's derivation sources: only the transaction that first writes the
-- Node may write them, so the provenance of an existing Node cannot be rewritten.
CREATE FUNCTION jennydb.require_new_node() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF EXISTS (
    SELECT 1 FROM new_rows p
    WHERE NOT EXISTS (
      SELECT 1 FROM jennydb.nodes n
      WHERE n.id = p.child AND n.created_xid = pg_current_xact_id() AND n.created_at = now())
  ) THEN
    RAISE EXCEPTION 'rows of table % can only be written by the transaction that creates their node', TG_TABLE_NAME
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  RETURN NULL;
END $$;

CREATE TRIGGER node_parents_new_node AFTER INSERT ON jennydb.node_parents
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_new_node();

-- A row in nodes describes a Node object and a row in commits a Commit object.
CREATE FUNCTION jennydb.require_object_kind() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF EXISTS (
    SELECT 1 FROM new_rows n JOIN jennydb.objects o ON o.id = n.id WHERE o.kind <> TG_ARGV[0]::smallint
  ) THEN
    RAISE EXCEPTION 'a row of table % must describe an object of kind %', TG_TABLE_NAME, TG_ARGV[0]
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  RETURN NULL;
END $$;
CREATE TRIGGER nodes_object_kind AFTER INSERT ON jennydb.nodes
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_object_kind('3');
CREATE TRIGGER commits_object_kind AFTER INSERT ON jennydb.commits
  REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION jennydb.require_object_kind('4');

-- Branches and tags keep their name and kind, a tag never moves (SPEC 3.1), and a
-- protected or held ref cannot be deleted.
CREATE FUNCTION jennydb.refs_guard() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    -- Deleting and re-creating a ref would reset protected, legal_hold, owner and kind.
    -- A protected or held ref has to be released by an admin before it can be deleted.
    IF OLD.protected OR OLD.legal_hold THEN
      RAISE EXCEPTION 'ref % is protected or under legal hold and cannot be deleted', OLD.name
        USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN OLD;
  END IF;
  IF NEW.name <> OLD.name OR NEW.kind <> OLD.kind THEN
    RAISE EXCEPTION 'the name and kind of ref % cannot be changed', OLD.name
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  IF OLD.kind = 'tag' AND NEW.commit_id <> OLD.commit_id THEN
    RAISE EXCEPTION 'tag % cannot be moved', OLD.name
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER refs_guard BEFORE UPDATE OR DELETE ON jennydb.refs
  FOR EACH ROW EXECUTE FUNCTION jennydb.refs_guard();

-- Leases and key-value rows change hands, so their db_user is re-stamped on every write.
CREATE FUNCTION jennydb.stamp_db_user() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  NEW.db_user := jennydb.caller();
  RETURN NEW;
END $$;
CREATE TRIGGER leases_stamp BEFORE INSERT OR UPDATE ON jennydb.leases
  FOR EACH ROW EXECUTE FUNCTION jennydb.stamp_db_user();
CREATE TRIGGER kv_stamp BEFORE INSERT OR UPDATE ON jennydb.kv
  FOR EACH ROW EXECUTE FUNCTION jennydb.stamp_db_user();

-- Agents delete their own branches and release their own leases through these two
-- functions, not with DELETE. A table-level DELETE privilege would also allow
-- LOCK TABLE .. IN ACCESS EXCLUSIVE MODE, with which one agent could stop every other
-- agent and the merge worker. The functions run as the owner, so each one states exactly
-- which rows the caller may remove.
CREATE FUNCTION jennydb.delete_ref(ref_name text) RETURNS boolean LANGUAGE plpgsql
SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  who text := jennydb.caller(); n bigint;
BEGIN
  DELETE FROM jennydb.refs r
   WHERE r.name = ref_name AND NOT r.protected AND NOT r.legal_hold
     AND (r.owner = who OR has_table_privilege(who, 'jennydb.refs', 'DELETE'));
  GET DIAGNOSTICS n = ROW_COUNT;
  RETURN n = 1;
END $$;
REVOKE ALL ON FUNCTION jennydb.delete_ref(text) FROM PUBLIC;

CREATE FUNCTION jennydb.release_lease(lease_key text, lease_holder text) RETURNS boolean LANGUAGE plpgsql
SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  who text := jennydb.caller(); n bigint;
BEGIN
  DELETE FROM jennydb.leases l
   WHERE l.key = lease_key AND l.holder = lease_holder
     AND (l.db_user = who OR l.expires_at < clock_timestamp()
          OR has_table_privilege(who, 'jennydb.leases', 'DELETE'));
  GET DIAGNOSTICS n = ROW_COUNT;
  RETURN n = 1;
END $$;
REVOKE ALL ON FUNCTION jennydb.release_lease(text, text) FROM PUBLIC;

-- Trigger functions are never called by users. Nobody needs EXECUTE on them, and for a
-- SECURITY DEFINER one (audit_refs, above) it would be a privilege escalation.
REVOKE ALL ON FUNCTION jennydb.require_new_commit() FROM PUBLIC;
REVOKE ALL ON FUNCTION jennydb.require_new_node() FROM PUBLIC;
REVOKE ALL ON FUNCTION jennydb.require_object_kind() FROM PUBLIC;
REVOKE ALL ON FUNCTION jennydb.refs_guard() FROM PUBLIC;
REVOKE ALL ON FUNCTION jennydb.stamp_db_user() FROM PUBLIC;

INSERT INTO jennydb.schema_migrations (version) VALUES (1);
