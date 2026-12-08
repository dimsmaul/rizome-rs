-- @engine:feature audit
CREATE TABLE audit_log (
  id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  account_id  bigint      NOT NULL,
  old_email   citext,
  new_email   citext,
  changed_at  timestamptz NOT NULL DEFAULT now()
);
