-- No feature label on purpose: this is a shared node.
-- It ships only when a profile selects it explicitly,
-- and only if org, email and phone are in that profile too.
CREATE VIEW account_view AS
  SELECT id, username, org, email, phone
  FROM account;
