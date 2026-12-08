//! Port of the parts of github.com/stripe/pg-schema-diff v1.0.9 that rizome
//! uses: diff.Generate(ctx, DBSchemaSource(from), DBSchemaSource(to),
//! WithDoNotValidatePlan(), WithNoConcurrentIndexOps(), WithIncludeSchemas(...)).
//! Those three options are fixed here. Statement timeouts and the current
//! schema hash are not ported (rizome reads only DDL and hazards).
//!
//! Object kinds rizome never creates (enums, procedures, materialized views,
//! policies and row level security, table privileges, partitioned tables and
//! partitions) are not ported: reading a schema that holds any of them fails.

mod diff;
mod graph;
mod schema;
mod sql_generator;

use sqlx::PgPool;
use std::fmt;

pub use schema::escape_identifier;

/// A planner error. not_implemented marks pg-schema-diff's ErrNotImplemented,
/// which some diffs turn into "recreate the object".
#[derive(Clone, Debug)]
pub struct Error {
    pub msg: String,
    pub not_implemented: bool,
}

impl Error {
    /// Adds context in front of the message, like fmt.Errorf("ctx: %w", err).
    pub fn wrap(self, ctx: impl fmt::Display) -> Error {
        Error { msg: format!("{ctx}: {}", self.msg), ..self }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Error {
        err(e)
    }
}

pub fn err(msg: impl fmt::Display) -> Error {
    Error { msg: msg.to_string(), not_implemented: false }
}

/// ErrNotImplemented wrapped with msg.
pub fn not_implemented(msg: impl fmt::Display) -> Error {
    Error { msg: format!("{msg}: not implemented"), not_implemented: true }
}

pub type Res<T> = Result<T, Error>;

// Migration hazard types.
pub const HAZARD_ACQUIRES_ACCESS_EXCLUSIVE_LOCK: &str = "ACQUIRES_ACCESS_EXCLUSIVE_LOCK";
pub const HAZARD_ACQUIRES_SHARE_LOCK: &str = "ACQUIRES_SHARE_LOCK";
pub const HAZARD_ACQUIRES_SHARE_ROW_EXCLUSIVE_LOCK: &str = "ACQUIRES_SHARE_ROW_EXCLUSIVE_LOCK";
pub const HAZARD_CORRECTNESS: &str = "CORRECTNESS";
pub const HAZARD_DELETES_DATA: &str = "DELETES_DATA";
pub const HAZARD_HAS_UNTRACKABLE_DEPENDENCIES: &str = "HAS_UNTRACKABLE_DEPENDENCIES";
pub const HAZARD_INDEX_DROPPED: &str = "INDEX_DROPPED";
pub const HAZARD_IMPACTS_DATABASE_PERFORMANCE: &str = "IMPACTS_DATABASE_PERFORMANCE";
pub const HAZARD_EXTENSION_VERSION_UPGRADE: &str = "UPGRADING_EXTENSION_VERSION";

/// A hazard that a statement poses to a database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationHazard {
    pub typ: String,
    pub message: String,
}

pub fn hazard(typ: &str, message: &str) -> MigrationHazard {
    MigrationHazard { typ: typ.to_string(), message: message.to_string() }
}

/// One statement of a plan.
#[derive(Clone, Debug, Default)]
pub struct Statement {
    pub ddl: String,
    pub hazards: Vec<MigrationHazard>,
}

/// Generates the statements that migrate the database `from` to the schema of
/// `to`, reading only include_schemas (all schemas if empty).
pub async fn generate(from: &PgPool, to: &PgPool, include_schemas: &[String]) -> Res<Vec<Statement>> {
    let current = schema::get_schema(from, include_schemas).await.map_err(|e| e.wrap("getting current schema"))?;
    let new = schema::get_schema(to, include_schemas).await.map_err(|e| e.wrap("getting new schema"))?;
    generate_migration_statements(current, new).map_err(|e| e.wrap("generating plan statements"))
}

fn generate_migration_statements(old: schema::Schema, new: schema::Schema) -> Res<Vec<Statement>> {
    let d = diff::build_schema_diff(old, new)?;
    // ignoreChangesToColOrder is on by default.
    let d = diff::remove_changes_to_column_ordering(d);
    sql_generator::alter_schema(d).map_err(|e| e.wrap("generating migration statements"))
}
