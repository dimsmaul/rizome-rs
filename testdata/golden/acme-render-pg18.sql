-- @rizome:feature onboarding
CREATE EXTENSION citext;

-- @rizome:feature ai
-- @rizome:requires SELECT 1 FROM pg_available_extensions WHERE name = 'vector'
--   | pgvector is not installed on this server. Install the package, then retry.
CREATE EXTENSION vector;

-- @rizome:feature onboarding
CREATE FUNCTION normalize_email(e citext)
 RETURNS citext
 LANGUAGE sql
 IMMUTABLE
BEGIN ATOMIC
 SELECT (lower(TRIM(BOTH FROM (e)::text)))::citext AS lower;
END;

-- @rizome:feature core
CREATE TABLE account (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  username text NOT NULL UNIQUE,
  created_at timestamp with time zone DEFAULT now() NOT NULL,

  -- @rizome:feature multi-tenant
  org text,

  -- @rizome:feature onboarding
  email citext,

  -- @rizome:feature profile
  phone text
);

-- @rizome:feature onboarding
-- @rizome:online
CREATE INDEX account_org_email ON public.account USING btree (org, email);

-- @rizome:feature audit
CREATE TABLE audit_log (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  account_id bigint NOT NULL,
  old_email citext,
  new_email citext,
  changed_at timestamp with time zone DEFAULT now() NOT NULL
);

-- @rizome:feature audit
-- @rizome:uses table:public.audit_log, column:public.account.email
CREATE FUNCTION log_email_change()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'public'
AS $function$
BEGIN
  IF NEW.email IS DISTINCT FROM OLD.email THEN
    EXECUTE format(
      'INSERT INTO %I (account_id, old_email, new_email) VALUES ($1, $2, $3)',
      'audit_log')
    USING NEW.id, OLD.email, NEW.email;
  END IF;
  RETURN NEW;
END;
$function$;

-- @rizome:feature ai
CREATE TABLE document_embedding (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  account_id bigint NOT NULL,
  content text NOT NULL,
  embedding vector(1536) NOT NULL,
  CONSTRAINT document_embedding_account_fk FOREIGN KEY (account_id) REFERENCES account(id)
);

-- @rizome:feature ai
-- @rizome:online
CREATE INDEX document_embedding_hnsw ON public.document_embedding USING hnsw (embedding vector_cosine_ops);

-- @rizome:feature billing
CREATE TABLE invoice (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  account_id bigint NOT NULL,
  org text,
  total_cents bigint NOT NULL,
  issued_at timestamp with time zone DEFAULT now() NOT NULL,
  CONSTRAINT invoice_account_fk FOREIGN KEY (account_id) REFERENCES account(id)
);

-- @rizome:feature billing
CREATE INDEX invoice_by_account ON public.invoice USING btree (account_id, issued_at);

-- @rizome:feature audit
CREATE TRIGGER audit_email_change AFTER UPDATE OF email ON account FOR EACH ROW EXECUTE FUNCTION log_email_change();

CREATE VIEW account_view AS
SELECT id,
    username,
    org,
    email,
    phone
   FROM account;

-- @rizome:feature billing
CREATE VIEW invoice_summary AS
SELECT org,
    date_trunc('month'::text, issued_at) AS month,
    sum(total_cents) AS total_cents,
    count(*) AS invoices
   FROM invoice
  GROUP BY org, (date_trunc('month'::text, issued_at));
