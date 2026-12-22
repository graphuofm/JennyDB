-- JennyDB schema, migration 4: what depends on a Node (SPEC A.15).
--
--   SELECT * FROM jennydb.dependents('\x…', 5);
--   SELECT * FROM jennydb.visible_at('main', ARRAY['\x…'::bytea]);
--
-- Both run with the caller's rights and only read. Links between Nodes are Nodes of
-- kind 'link' derived from [from, to], so they show up here as dependents of both ends.

-- What was derived from a Node: the Node itself (depth 0), the Nodes that list it in
-- derived_from (depth 1), the Nodes derived from those (depth 2), and so on up to
-- max_depth. On every branch, retracted ones included: visible_at says which a ref
-- shows. A Node reachable several ways is listed once, at its smallest depth.
CREATE FUNCTION jennydb.dependents(node bytea, max_depth integer DEFAULT 5)
RETURNS TABLE (node_id bytea, depth integer)
LANGUAGE sql STABLE AS $$
  WITH RECURSIVE d(id, lvl) AS (
    SELECT node, 0
    UNION
    SELECT p.child::bytea, d.lvl + 1 FROM jennydb.node_parents p JOIN d ON p.parent = d.id
     WHERE d.lvl < least(max_depth, 1000)
  )
  SELECT d.id, min(d.lvl) FROM d GROUP BY d.id ORDER BY min(d.lvl), d.id;
$$;

-- Which of the given Nodes a ref shows: added by an ancestor commit and not retracted
-- by one. The same rule as nodes_at, for a handful of Nodes instead of all of them.
CREATE FUNCTION jennydb.visible_at(ref text, ids bytea[])
RETURNS TABLE (node_id bytea)
LANGUAGE sql STABLE AS $$
  WITH anc AS (SELECT id FROM jennydb.ancestors(jennydb.resolve(ref)))
  SELECT DISTINCT i.id FROM unnest(ids) AS i(id)
  WHERE EXISTS (SELECT 1 FROM jennydb.commit_adds x JOIN anc ON x.commit_id = anc.id WHERE x.node_id = i.id)
    AND NOT EXISTS (SELECT 1 FROM jennydb.commit_retracts r JOIN anc ON r.commit_id = anc.id WHERE r.node_id = i.id);
$$;

INSERT INTO jennydb.schema_migrations (version) VALUES (4);
