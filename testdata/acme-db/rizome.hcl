# Project config. Hand-written, committed. Rarely changes.

project "acme-db" {
  postgres     = "18"
  schema_dir   = "schema"
  changes_dir  = "changes"
  profiles_dir = "profiles"
  versions_dir = "versions"
  base         = "main"
}

# Diff / introspection backend (chosen by the spike)
planner {
  backend = "pg-schema-diff"
}

# Only used for rewrite-class changes (expand/contract, not in this release)
executor "rewrite" {
  backend = "pgroll"
}

# Throwaway Postgres used by `rizome check` and `rizome verify`.
# Ships with plpgsql_check. Never needed on dev/stg/prod/on-prem.
scratch {
  image = "rizome-scratch:18"
}

# Objects that exist on purpose outside the schema, so they are not drift
drift {
  ignore = [
    "table:public.events_p*",     # monthly partitions created by pg_partman
    "*:public._pgroll_*",         # in-flight expand/contract objects
  ]
}

target "local" {
  url = env("LOCAL_DATABASE_URL")
}

target "dev" {
  url         = env("DEV_DATABASE_URL")
  allow_force = true
}

target "stg" {
  url = env("STG_DATABASE_URL")
}

target "prod" {
  url              = env("PROD_DATABASE_URL")
  require_approval = true
}
