-- 186_past_volume_files_go.sql
--
-- Every volume recorded as deleted goes back to 'deleting' once, so that the
-- volume clean-up duty makes sure its directory is gone and records it deleted
-- again (aegis-architecture ITEM-372). A directory that is not there is one
-- request.
--
-- Left alone: a volume whose directory is not its own (the path does not end
-- in the volume's id), and one whose directory a volume still in use has, or
-- has its own under.

WITH in_use AS (
    SELECT DISTINCT array_to_string(p.parts[1:n], '/') AS path
    FROM (
        SELECT string_to_array(rtrim(backend->>'remote_path', '/'), '/') AS parts
        FROM volumes
        WHERE jsonb_exists(backend, 'remote_path')
          AND status #>> '{}' NOT IN ('deleted', 'deleting')
    ) p
    CROSS JOIN LATERAL generate_subscripts(p.parts, 1) AS n
)
UPDATE volumes v
SET status = '"deleting"'::jsonb
WHERE v.status #>> '{}' = 'deleted'
  AND jsonb_exists(v.backend, 'remote_path')
  AND rtrim(v.backend->>'remote_path', '/') LIKE '%/' || v.id::text
  AND NOT EXISTS (
      SELECT 1 FROM in_use WHERE in_use.path = rtrim(v.backend->>'remote_path', '/')
  );
