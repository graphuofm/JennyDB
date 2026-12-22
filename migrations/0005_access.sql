-- JennyDB schema, migration 5: who may do what, and who is who (SPEC A.16).
--
--   SELECT * FROM jennydb.access_rules WHERE revoked_at IS NULL;
--   SELECT jennydb.allowed('alice', 'branch', 'teams/a/lemma-42');
--   SELECT * FROM jennydb.principals;
--
-- Access rules narrow what the roles of 0002 allow; they never widen it. With no rule
-- for an action, everyone who could do it before still can. Once there is a rule for
-- an action, only roles that a rule names may do it, on the names its pattern covers.
-- The schema owner and members of jennydb_admin are not limited.

CREATE TABLE jennydb.access_rules (
  id          bigserial PRIMARY KEY,
  -- A Postgres role: the rule covers every member of it. 'public' covers everyone.
  grantee     text NOT NULL CHECK (length(grantee) BETWEEN 1 AND 63),
  -- branch: create a branch with a matching name. merge: ask for a merge into a
  -- matching target.
  action      text NOT NULL CHECK (action IN ('branch', 'merge')),
  -- '*' (any name), an exact name, or a prefix ending in '/*' like 'teams/a/*'.
  pattern     text NOT NULL CHECK (
                pattern = '*' OR (length(pattern) <= 255
                AND pattern ~ '^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*(/\*)?$')),
  note        text CHECK (length(note) <= 1000),
  granted_by  text NOT NULL DEFAULT jennydb.caller(),
  granted_at  timestamptz NOT NULL DEFAULT now(),
  -- Rules are revoked, never deleted, so the history of who could do what is kept.
  revoked_by  text,
  revoked_at  timestamptz
);
CREATE INDEX ON jennydb.access_rules (action) WHERE revoked_at IS NULL;

-- A revoked rule stays revoked, and only the revocation can change, stamped with who
-- did it.
CREATE FUNCTION jennydb.access_rules_guard() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF OLD.revoked_at IS NOT NULL
     OR NEW.id <> OLD.id OR NEW.grantee <> OLD.grantee OR NEW.action <> OLD.action
     OR NEW.pattern <> OLD.pattern OR NEW.note IS DISTINCT FROM OLD.note
     OR NEW.granted_by <> OLD.granted_by OR NEW.granted_at <> OLD.granted_at THEN
    RAISE EXCEPTION 'access rule % can only be revoked, once', OLD.id
      USING ERRCODE = 'insufficient_privilege';
  END IF;
  NEW.revoked_at := now();
  NEW.revoked_by := jennydb.caller();
  RETURN NEW;
END $$;
CREATE TRIGGER access_rules_guard BEFORE UPDATE ON jennydb.access_rules
  FOR EACH ROW EXECUTE FUNCTION jennydb.access_rules_guard();
REVOKE ALL ON FUNCTION jennydb.access_rules_guard() FROM PUBLIC;

-- Whether a pattern covers a name.
CREATE FUNCTION jennydb.pattern_covers(pattern text, name text) RETURNS boolean
LANGUAGE sql IMMUTABLE
SET search_path = pg_catalog, pg_temp AS $$
  SELECT pattern = '*'
      OR pattern = name
      OR (right(pattern, 2) = '/*'
          AND left(name, length(pattern) - 1) = left(pattern, length(pattern) - 1)
          AND length(name) > length(pattern) - 1);
$$;

-- Whether role may do action on name: true when no rule exists for the action, when
-- the role is the schema owner or an admin, or when a rule for a role it belongs to
-- covers the name.
CREATE FUNCTION jennydb.allowed(who text, act text, name text) RETURNS boolean
LANGUAGE sql STABLE
SET search_path = pg_catalog, pg_temp AS $$
  SELECT NOT EXISTS (SELECT 1 FROM jennydb.access_rules r WHERE r.action = act AND r.revoked_at IS NULL)
      OR EXISTS (SELECT 1 FROM pg_namespace n WHERE n.nspname = 'jennydb'
                 AND pg_has_role(who, n.nspowner, 'MEMBER'))
      OR EXISTS (SELECT 1 FROM pg_roles g WHERE g.rolname = 'jennydb_admin'
                 AND pg_has_role(who, g.oid, 'MEMBER'))
      OR EXISTS (SELECT 1 FROM jennydb.access_rules r
                 WHERE r.action = act AND r.revoked_at IS NULL
                   AND jennydb.pattern_covers(r.pattern, name)
                   AND (r.grantee = 'public'
                        OR EXISTS (SELECT 1 FROM pg_roles g WHERE g.rolname = r.grantee
                                   AND pg_has_role(who, g.oid, 'MEMBER'))));
$$;

-- The patterns role may use for action, for error messages and status.
CREATE FUNCTION jennydb.allowed_patterns(who text, act text) RETURNS SETOF text
LANGUAGE sql STABLE
SET search_path = pg_catalog, pg_temp AS $$
  SELECT DISTINCT r.pattern FROM jennydb.access_rules r
  WHERE r.action = act AND r.revoked_at IS NULL
    AND (r.grantee = 'public'
         OR EXISTS (SELECT 1 FROM pg_roles g WHERE g.rolname = r.grantee
                    AND pg_has_role(who, g.oid, 'MEMBER')))
  ORDER BY 1;
$$;

-- Enforced on every new branch and every merge request, whatever the client.
CREATE FUNCTION jennydb.access_guard() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  who  text := jennydb.caller();
  act  text;
  name text;
  mine text;
BEGIN
  IF TG_TABLE_NAME = 'refs' THEN
    IF NEW.kind <> 'branch' THEN
      RETURN NEW;
    END IF;
    act := 'branch';
    name := NEW.name;
  ELSE
    act := 'merge';
    name := NEW.target;
  END IF;
  IF jennydb.allowed(who, act, name) THEN
    RETURN NEW;
  END IF;
  SELECT string_agg(p, ', ') INTO mine FROM jennydb.allowed_patterns(who, act) AS p;
  RAISE EXCEPTION '% may not %', who,
      CASE act WHEN 'branch' THEN format('create branch %s', name)
               ELSE format('ask for a merge into %s', name) END
    USING ERRCODE = 'insufficient_privilege',
          HINT = CASE WHEN mine IS NULL
            THEN format('No access rule lets %s %s. Ask an admin: jennydb access grant <role> %s <pattern>.',
                        who, CASE act WHEN 'branch' THEN 'create branches' ELSE 'ask for merges' END, act)
            ELSE format('Allowed for %s: %s. Use a name these cover, or ask an admin for a rule.', who, mine)
          END;
END $$;
CREATE TRIGGER refs_access BEFORE INSERT ON jennydb.refs
  FOR EACH ROW EXECUTE FUNCTION jennydb.access_guard();
CREATE TRIGGER merge_queue_access BEFORE INSERT ON jennydb.merge_queue
  FOR EACH ROW EXECUTE FUNCTION jennydb.access_guard();
REVOKE ALL ON FUNCTION jennydb.access_guard() FROM PUBLIC;

-- Who a database role is: a person, an agent or a service, and the person answerable
-- for it. Shown wherever a role appears as an author.
CREATE TABLE jennydb.principals (
  role          text PRIMARY KEY CHECK (length(role) BETWEEN 1 AND 63),
  display_name  text NOT NULL CHECK (length(display_name) BETWEEN 1 AND 200),
  kind          text NOT NULL DEFAULT 'person' CHECK (kind IN ('person', 'agent', 'service')),
  contact       text CHECK (length(contact) <= 200),
  -- Another role, usually a person's, answerable for this one.
  responsible   text CHECK (length(responsible) <= 63),
  updated_by    text NOT NULL DEFAULT jennydb.caller(),
  updated_at    timestamptz NOT NULL DEFAULT now()
);

CREATE FUNCTION jennydb.stamp_updated_by() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  NEW.updated_by := jennydb.caller();
  NEW.updated_at := now();
  RETURN NEW;
END $$;
CREATE TRIGGER principals_stamp BEFORE INSERT OR UPDATE ON jennydb.principals
  FOR EACH ROW EXECUTE FUNCTION jennydb.stamp_updated_by();
REVOKE ALL ON FUNCTION jennydb.stamp_updated_by() FROM PUBLIC;

-- Everyone reads; admins manage. Without the roles of 0002, only the owner manages.
DO $$
BEGIN
  IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'jennydb_reader') THEN
    GRANT SELECT ON jennydb.access_rules, jennydb.principals TO jennydb_reader;
    GRANT INSERT (grantee, action, pattern, note), UPDATE (revoked_at)
      ON jennydb.access_rules TO jennydb_admin;
    GRANT USAGE ON SEQUENCE jennydb.access_rules_id_seq TO jennydb_admin;
    GRANT INSERT, UPDATE (display_name, kind, contact, responsible), DELETE
      ON jennydb.principals TO jennydb_admin;
  END IF;
END $$;

INSERT INTO jennydb.schema_migrations (version) VALUES (5);
