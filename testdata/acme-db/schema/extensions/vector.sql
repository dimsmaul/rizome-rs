-- @engine:feature ai
-- @engine:requires SELECT 1 FROM pg_available_extensions WHERE name = 'vector'
--   | pgvector is not installed on this server. Install the package, then retry.
CREATE EXTENSION vector;
