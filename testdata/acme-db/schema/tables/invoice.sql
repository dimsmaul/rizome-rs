-- @engine:feature billing
CREATE TABLE invoice (
  id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  account_id  bigint      NOT NULL,
  org         text,
  total_cents bigint      NOT NULL,
  issued_at   timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT invoice_account_fk FOREIGN KEY (account_id) REFERENCES account (id)
);

-- @engine:feature billing
CREATE INDEX invoice_by_account ON invoice (account_id, issued_at);
