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

-- SPEC-CONFLICT (5.1 vs 5.2): the spec's audit_refs() runs with the caller's rights, but
-- 5.2 gives no role INSERT on audit_log, so with roles enabled no agent could create or
-- move a branch. Granting INSERT instead would let agents forge audit rows. The function
-- is therefore SECURITY DEFINER with a pinned search_path. Inside it current_user is the
-- function owner, so the actor is taken from the caller's SET ROLE (if any) or login role,
-- which is what current_user was for the caller.
-- The hash input uses the timestamp as integer microseconds instead of now()::text, whose
-- rendering depends on the session TimeZone/DateStyle and could not be re-verified later.
CREATE FUNCTION jennydb.audit_refs() RETURNS trigger LANGUAGE plpgsql
SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  r jennydb.refs; act text; prev bytea; who text; ts timestamptz := now();
BEGIN
  IF TG_OP = 'DELETE' THEN r := OLD; act := 'delete'; ELSE r := NEW; act := lower(TG_OP); END IF;
  who := CASE WHEN current_setting('role') <> 'none' THEN current_setting('role') ELSE session_user::text END;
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
CREATE TRIGGER refs_audit AFTER INSERT OR UPDATE OF commit_id OR DELETE ON jennydb.refs
  FOR EACH ROW EXECUTE FUNCTION jennydb.audit_refs();

INSERT INTO jennydb.schema_migrations (version) VALUES (1);
