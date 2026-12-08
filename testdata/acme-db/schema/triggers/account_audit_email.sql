-- Edges read from the SQL: table account, column email (UPDATE OF),
-- function log_email_change(). Behavioural node: if a profile leaves it
-- out, `engine resolve` lists it as a warning.

-- @engine:feature audit
CREATE TRIGGER audit_email_change
  AFTER UPDATE OF email ON account
  FOR EACH ROW EXECUTE FUNCTION log_email_change();
