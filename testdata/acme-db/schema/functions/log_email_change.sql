-- PL/pgSQL with dynamic SQL (EXECUTE): no tool can see what it touches,
-- so the edges are declared. CI checks they cover what plpgsql_check detects.

-- @engine:feature audit
-- @engine:uses table:public.audit_log, column:public.account.email
CREATE FUNCTION log_email_change() RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = public
AS $$
BEGIN
  IF NEW.email IS DISTINCT FROM OLD.email THEN
    EXECUTE format(
      'INSERT INTO %I (account_id, old_email, new_email) VALUES ($1, $2, $3)',
      'audit_log')
    USING NEW.id, OLD.email, NEW.email;
  END IF;
  RETURN NEW;
END;
$$;
