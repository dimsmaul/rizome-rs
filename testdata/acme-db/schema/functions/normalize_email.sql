-- SQL-standard body (BEGIN ATOMIC): Postgres tracks its dependencies itself,
-- so no @engine:uses is needed.

-- @engine:feature onboarding
CREATE FUNCTION normalize_email(e citext) RETURNS citext
LANGUAGE SQL IMMUTABLE
BEGIN ATOMIC
  SELECT lower(trim(e::text))::citext;
END;
