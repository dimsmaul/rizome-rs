-- @engine:feature core
CREATE TABLE account (
  id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  username   text        NOT NULL UNIQUE,
  created_at timestamptz NOT NULL DEFAULT now(),

  -- @engine:feature multi-tenant
  org        text,

  -- @engine:feature onboarding
  email      citext,

  -- @engine:feature profile
  phone      text
);

-- @engine:feature onboarding
-- @engine:online
CREATE INDEX account_org_email ON account (org, email);
