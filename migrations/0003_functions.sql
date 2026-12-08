-- JennyDB schema, migration 3: query functions (SPEC 6.3).
--
-- Plain SQL for people and agents who query JennyDB directly:
--
--   SELECT kind, attrs FROM jennydb.nodes_at('main') WHERE kind = 'lemma';
--   SELECT jennydb.path_at('main', 'plan/current');
--   SELECT * FROM jennydb.diff('agents/a17/lemma-42', 'main');
--   SELECT * FROM jennydb.log('main', 10);
--   SELECT * FROM jennydb.derivation('\x…', 5);
--   SELECT * FROM jennydb.stats();
--
-- A ref argument is a branch or tag name, or a commit id in hex (at least 8 digits).
-- All functions run with the caller's rights and only read.

-- Every commit reachable from c, with its generation.
CREATE FUNCTION jennydb.ancestors(c bytea) RETURNS TABLE (id bytea, generation bigint)
LANGUAGE sql STABLE AS $$
  WITH RECURSIVE a(id) AS (
    SELECT c
    UNION
    SELECT p.parent_id::bytea FROM jennydb.commit_parents p JOIN a ON p.commit_id = a.id
  )
  SELECT a.id, cm.generation FROM a JOIN jennydb.commits cm ON cm.id = a.id;
$$;

-- The commit a ref name or commit id (prefix) stands for; NULL if there is none.
--
-- SPEC-CONFLICT (6.3): the spec matches the prefix with LIKE on user input, where '_' and
-- '%' are wildcards and no index can be used, and fails with an unrelated error when two
-- commits match. Here the prefix must be 8 to 64 hex digits, is matched as a range on
-- the primary key, and an ambiguous prefix raises a clear error. A ref name always wins;
-- a ref cannot be named like an id (see the check on jennydb.refs).
CREATE FUNCTION jennydb.resolve(ref_or_id text) RETURNS bytea LANGUAGE plpgsql STABLE
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  found bytea;
  matches bytea[];
BEGIN
  SELECT r.commit_id INTO found FROM jennydb.refs r WHERE r.name = ref_or_id;
  IF found IS NOT NULL THEN
    RETURN found;
  END IF;
  IF ref_or_id IS NULL OR ref_or_id !~ '^[0-9a-f]{8,64}$' THEN
    RETURN NULL;
  END IF;
  SELECT array_agg(m.id) INTO matches FROM (
    SELECT c.id::bytea AS id FROM jennydb.commits c
     WHERE c.id >= decode(rpad(ref_or_id, 64, '0'), 'hex')
       AND c.id <= decode(rpad(ref_or_id, 64, 'f'), 'hex')
     LIMIT 2) m;
  IF cardinality(matches) > 1 THEN
    RAISE EXCEPTION 'commit id prefix % is ambiguous; use more digits', ref_or_id
      USING ERRCODE = 'cardinality_violation';
  END IF;
  RETURN matches[1];
END $$;

-- The Nodes visible at a ref: everything added by an ancestor commit and not retracted
-- by one.
CREATE FUNCTION jennydb.nodes_at(ref text) RETURNS SETOF jennydb.nodes LANGUAGE sql STABLE AS $$
  WITH anc AS (SELECT id FROM jennydb.ancestors(jennydb.resolve(ref)))
  SELECT n.* FROM jennydb.nodes n
  WHERE EXISTS (SELECT 1 FROM jennydb.commit_adds x JOIN anc ON x.commit_id = anc.id WHERE x.node_id = n.id)
    AND NOT EXISTS (SELECT 1 FROM jennydb.commit_retracts r JOIN anc ON r.commit_id = anc.id WHERE r.node_id = n.id);
$$;

-- The Node a named path points at: the ancestor with the highest generation that changed
-- the path wins; among equals, the one with the largest commit id. NULL if the path is
-- not set or was deleted.
CREATE FUNCTION jennydb.path_at(ref text, p text) RETURNS bytea LANGUAGE sql STABLE AS $$
  SELECT cp.node_id::bytea
  FROM jennydb.ancestors(jennydb.resolve(ref)) a
  JOIN jennydb.commit_paths cp ON cp.commit_id = a.id AND cp.path = p
  ORDER BY a.generation DESC, a.id DESC
  LIMIT 1;
$$;

-- Every path that is set at a ref, with its Node (deleted paths are left out).
CREATE FUNCTION jennydb.paths_at(ref text) RETURNS TABLE (path text, node_id bytea) LANGUAGE sql STABLE AS $$
  SELECT t.path, t.node_id FROM (
    SELECT DISTINCT ON (cp.path) cp.path, cp.node_id::bytea AS node_id
    FROM jennydb.ancestors(jennydb.resolve(ref)) a
    JOIN jennydb.commit_paths cp ON cp.commit_id = a.id
    ORDER BY cp.path, a.generation DESC, a.id DESC) t
  WHERE t.node_id IS NOT NULL;
$$;

-- What differs between two refs. One row per difference:
--   change = 'only_in_a' / 'only_in_b': node_id is visible on one side only;
--   change = 'path': the path points at a_node on a and b_node on b (NULL = not set).
CREATE FUNCTION jennydb.diff(a text, b text)
RETURNS TABLE (change text, node_id bytea, path text, a_node bytea, b_node bytea)
LANGUAGE sql STABLE AS $$
  WITH va AS (SELECT n.id::bytea AS id FROM jennydb.nodes_at(a) n),
       vb AS (SELECT n.id::bytea AS id FROM jennydb.nodes_at(b) n),
       pa AS (SELECT * FROM jennydb.paths_at(a)),
       pb AS (SELECT * FROM jennydb.paths_at(b))
  SELECT 'only_in_a', va.id, NULL::text, NULL::bytea, NULL::bytea
    FROM va WHERE NOT EXISTS (SELECT 1 FROM vb WHERE vb.id = va.id)
  UNION ALL
  SELECT 'only_in_b', vb.id, NULL, NULL, NULL
    FROM vb WHERE NOT EXISTS (SELECT 1 FROM va WHERE va.id = vb.id)
  UNION ALL
  SELECT 'path', NULL, coalesce(pa.path, pb.path), pa.node_id, pb.node_id
    FROM pa FULL JOIN pb ON pa.path = pb.path
   WHERE pa.node_id IS DISTINCT FROM pb.node_id;
$$;

-- The most recent n commits reachable from a ref, newest first.
CREATE FUNCTION jennydb.log(ref text, n integer DEFAULT 20)
RETURNS TABLE (id bytea, author text, message text, generation bigint, created_at timestamptz, parents bytea[])
LANGUAGE sql STABLE AS $$
  SELECT a.id, c.author, c.message, c.generation, c.created_at,
         ARRAY(SELECT p.parent_id::bytea FROM jennydb.commit_parents p WHERE p.commit_id = a.id ORDER BY p.ord)
  FROM jennydb.ancestors(jennydb.resolve(ref)) a
  JOIN jennydb.commits c ON c.id = a.id
  ORDER BY a.generation DESC, a.id DESC
  LIMIT greatest(n, 0);
$$;

-- Where a Node came from: the Node itself (depth 0), the Nodes it was derived from
-- (depth 1), and so on up to max_depth. A Node reachable several ways is listed once,
-- at its smallest depth.
CREATE FUNCTION jennydb.derivation(node bytea, max_depth integer DEFAULT 5)
RETURNS TABLE (node_id bytea, depth integer)
LANGUAGE sql STABLE AS $$
  WITH RECURSIVE d(id, lvl) AS (
    SELECT node, 0
    UNION
    SELECT p.parent::bytea, d.lvl + 1 FROM jennydb.node_parents p JOIN d ON p.child = d.id
     WHERE d.lvl < least(max_depth, 1000)
  )
  SELECT d.id, min(d.lvl) FROM d GROUP BY d.id ORDER BY min(d.lvl), d.id;
$$;

-- Deduplication statistics.
--   produced_bytes  what agents wrote: for every time a Node was added by a commit, the
--                   size of its content
--   stored_bytes    what the objects table holds, after deduplication and compression
--   dedup_ratio     produced_bytes / stored_bytes (NULL when nothing is stored)
CREATE FUNCTION jennydb.stats()
RETURNS TABLE (produced_bytes numeric, stored_bytes numeric, dedup_ratio numeric,
               objects bigint, nodes bigint, commits bigint, refs bigint)
LANGUAGE sql STABLE AS $$
  WITH p AS (SELECT coalesce(sum(n.payload_size), 0)::numeric AS produced
               FROM jennydb.commit_adds a JOIN jennydb.nodes n ON n.id = a.node_id),
       o AS (SELECT count(*) AS objects, coalesce(sum(octet_length(data)), 0)::numeric AS stored
               FROM jennydb.objects)
  SELECT p.produced, o.stored,
         CASE WHEN o.stored > 0 THEN round(p.produced / o.stored, 2) END,
         o.objects,
         (SELECT count(*) FROM jennydb.nodes),
         (SELECT count(*) FROM jennydb.commits),
         (SELECT count(*) FROM jennydb.refs)
  FROM p, o;
$$;

INSERT INTO jennydb.schema_migrations (version) VALUES (3);
