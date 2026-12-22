-- JennyDB schema, migration 6: keep the walk over the history linear.
--
-- The recursive step joins the commits found in the last step
-- (usually one) to commit_parents. Postgres assumes that step finds ten, and while
-- commit_parents is small (under about 2700 rows) it therefore prefers reading the whole
-- table and hashing. It does so once per generation, so the walk costs commits x rows.
--
-- LATERAL with OFFSET 0 is a subquery Postgres does not flatten into a join, so it has
-- to look the parents up commit by commit, which uses the primary key. Same rows, same
-- signature, same rights. See SPEC A.22.
CREATE OR REPLACE FUNCTION jennydb.ancestors(c bytea) RETURNS TABLE (id bytea, generation bigint)
LANGUAGE sql STABLE AS $$
  WITH RECURSIVE a(id) AS (
    SELECT c
    UNION
    SELECT p.parent_id FROM a CROSS JOIN LATERAL (
      SELECT cp.parent_id::bytea AS parent_id FROM jennydb.commit_parents cp
      WHERE cp.commit_id = a.id OFFSET 0) p
  )
  SELECT a.id, cm.generation FROM a JOIN jennydb.commits cm ON cm.id = a.id;
$$;

INSERT INTO jennydb.schema_migrations (version) VALUES (6);
