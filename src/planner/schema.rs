//! Port of pg-schema-diff internal/schema (model, fetching, filters) and
//! internal/queries (the SQL of queries.sql, verbatim). Queries run one after
//! the other on the pool.

use super::{err, Error, Res};
use sqlx::postgres::types::Oid;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use std::collections::BTreeMap;

/// A resource in a schema. The name identifies the old and new versions of
/// an object between two schemas; it is qualified with the schema name.
pub trait Object {
    fn get_name(&self) -> String;
}

/// A schema object name scoped within a schema. escaped_name is already escaped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchemaQualifiedName {
    pub schema_name: String,
    pub escaped_name: String,
}

impl SchemaQualifiedName {
    /// The fully-qualified, escaped name, including the schema name.
    pub fn get_fq_escaped_name(&self) -> String {
        format!("{}.{}", escape_identifier(&self.schema_name), self.escaped_name)
    }

    pub fn is_empty(&self) -> bool {
        self.schema_name.is_empty()
    }
}

impl Object for SchemaQualifiedName {
    fn get_name(&self) -> String {
        self.get_fq_escaped_name()
    }
}

/// The schema of the database, not just a single Postgres schema.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub named_schemas: Vec<NamedSchema>,
    pub extensions: Vec<Extension>,
    pub tables: Vec<Table>,
    pub indexes: Vec<Index>,
    pub foreign_key_constraints: Vec<ForeignKeyConstraint>,
    pub sequences: Vec<Sequence>,
    pub functions: Vec<Function>,
    pub triggers: Vec<Trigger>,
    pub views: Vec<View>,
}

impl Schema {
    /// Sorts objects by name so statements come out in a consistent order.
    pub fn normalize(mut self) -> Schema {
        sort_by_name(&mut self.named_schemas);
        sort_by_name(&mut self.extensions);
        sort_by_name(&mut self.tables);
        for t in &mut self.tables {
            // Don't normalize columns order: it is derived from the catalogs.
            sort_by_name(&mut t.check_constraints);
            for cc in &mut t.check_constraints {
                sort_by_name(&mut cc.depends_on_functions);
                cc.key_columns.sort();
            }
        }
        sort_by_name(&mut self.indexes);
        sort_by_name(&mut self.foreign_key_constraints);
        sort_by_name(&mut self.sequences);
        sort_by_name(&mut self.functions);
        for f in &mut self.functions {
            sort_by_name(&mut f.depends_on_functions);
        }
        sort_by_name(&mut self.triggers);
        sort_by_name(&mut self.views);
        for v in &mut self.views {
            sort_by_name(&mut v.table_dependencies);
            for d in &mut v.table_dependencies {
                d.columns.sort();
            }
        }
        self
    }
}

// Names are unique within each list, so a stable sort orders like Go's sort.Slice.
fn sort_by_name<S: Object>(vals: &mut [S]) {
    vals.sort_by_cached_key(|v| v.get_name());
}

/// A schema in the database (a Postgres "named schema").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedSchema {
    pub name: String,
}

impl Object for NamedSchema {
    fn get_name(&self) -> String {
        self.name.clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extension {
    pub name: SchemaQualifiedName,
    pub version: String,
}

impl Object for Extension {
    fn get_name(&self) -> String {
        self.name.get_name()
    }
}

pub const REPLICA_IDENTITY_DEFAULT: &str = "d";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub name: SchemaQualifiedName,
    pub columns: Vec<Column>,
    pub check_constraints: Vec<CheckConstraint>,
    pub replica_identity: String,
}

impl Object for Table {
    fn get_name(&self) -> String {
        self.name.get_name()
    }
}

pub const COLUMN_IDENTITY_TYPE_ALWAYS: &str = "a";
pub const COLUMN_IDENTITY_TYPE_BY_DEFAULT: &str = "d";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnIdentity {
    pub typ: String,
    pub min_value: i64,
    pub max_value: i64,
    pub start_value: i64,
    pub increment: i64,
    pub cache_size: i64,
    pub cycle: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub typ: String,
    pub collation: SchemaQualifiedName,
    // If the column has a default value, a SQL string for it ('', no default).
    pub default: String,
    pub is_generated: bool,
    // Only populated if is_generated.
    pub generation_expression: String,
    pub is_nullable: bool,
    // The 'attmissingval' optimization for adding columns with a default.
    pub has_missing_val_optimization: bool,
    // Bytes required to store the value (data packing, not used by rizome).
    pub size: i32,
    pub identity: Option<ColumnIdentity>,
}

impl Column {
    pub fn is_collated(&self) -> bool {
        !self.collation.is_empty()
    }
}

impl Object for Column {
    fn get_name(&self) -> String {
        self.name.clone()
    }
}

/// A constraint that is always 1:1 with an index (primary key, unique).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexConstraint {
    pub typ: String,
    pub escaped_constraint_name: String,
    pub constraint_def: String,
    pub is_local: bool,
}

pub const PK_INDEX_CONSTRAINT_TYPE: &str = "p";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    // Not qualified: the schema is the table's. Use get_schema_qualified_name.
    pub name: String,
    pub owning_rel_name: SchemaQualifiedName,
    pub columns: Vec<String>,
    pub is_invalid: bool,
    pub is_unique: bool,
    pub constraint: Option<IndexConstraint>,
    // The output of pg_get_indexdef.
    pub get_index_def_stmt: String,
}

impl Index {
    pub fn get_schema_qualified_name(&self) -> SchemaQualifiedName {
        SchemaQualifiedName { schema_name: self.owning_rel_name.schema_name.clone(), escaped_name: escape_identifier(&self.name) }
    }

    pub fn is_pk(&self) -> bool {
        self.constraint.as_ref().is_some_and(|c| c.typ == PK_INDEX_CONSTRAINT_TYPE)
    }
}

impl Object for Index {
    fn get_name(&self) -> String {
        self.get_schema_qualified_name().get_fq_escaped_name()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckConstraint {
    pub name: String,
    // The columns that the constraint applies to.
    pub key_columns: Vec<String>,
    pub expression: String,
    pub is_valid: bool,
    pub is_inheritable: bool,
    pub depends_on_functions: Vec<SchemaQualifiedName>,
}

impl Object for CheckConstraint {
    fn get_name(&self) -> String {
        self.name.clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyConstraint {
    pub escaped_name: String,
    pub owning_table: SchemaQualifiedName,
    pub foreign_table: SchemaQualifiedName,
    pub constraint_def: String,
    pub is_valid: bool,
}

impl Object for ForeignKeyConstraint {
    fn get_name(&self) -> String {
        format!("{}-{}", self.owning_table.get_fq_escaped_name(), self.escaped_name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceOwner {
    pub table_name: SchemaQualifiedName,
    pub column_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequence {
    pub name: SchemaQualifiedName,
    pub owner: Option<SequenceOwner>,
    pub typ: String,
    pub start_value: i64,
    pub increment: i64,
    pub max_value: i64,
    pub min_value: i64,
    pub cache_size: i64,
    pub cycle: bool,
}

impl Object for Sequence {
    fn get_name(&self) -> String {
        self.name.get_name()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: SchemaQualifiedName,
    // pg_get_functiondef: a CREATE OR REPLACE statement.
    pub function_def: String,
    pub language: String,
    pub depends_on_functions: Vec<SchemaQualifiedName>,
}

impl Object for Function {
    fn get_name(&self) -> String {
        self.name.get_name()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub escaped_name: String,
    pub owning_table: SchemaQualifiedName,
    pub function: SchemaQualifiedName,
    // pg_get_triggerdef: a CREATE TRIGGER statement (without OR REPLACE).
    pub get_trigger_def_stmt: String,
    pub is_constraint: bool,
}

impl Object for Trigger {
    fn get_name(&self) -> String {
        format!("{}-{}", self.owning_table.get_fq_escaped_name(), self.escaped_name)
    }
}

/// A view's dependency on a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDependency {
    pub name: SchemaQualifiedName,
    pub columns: Vec<String>,
}

impl Object for TableDependency {
    fn get_name(&self) -> String {
        self.name.get_name()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub name: SchemaQualifiedName,
    // pg_get_viewdef.
    pub view_definition: String,
    // pg_class.reloptions as key=value.
    pub options: BTreeMap<String, String>,
    pub table_dependencies: Vec<TableDependency>,
}

impl Object for View {
    fn get_name(&self) -> String {
        self.name.get_name()
    }
}

/// pgx.Identifier{name}.Sanitize().
pub fn escape_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('\0', "").replace('"', "\"\""))
}

/// FQEscapedColumnName.
pub fn fq_escaped_column_name(table: &SchemaQualifiedName, column: &str) -> String {
    format!("{}.{}", table.get_fq_escaped_name(), escape_identifier(column))
}

fn build_name_from_unescaped(unescaped: &str, schema: &str) -> SchemaQualifiedName {
    SchemaQualifiedName { escaped_name: escape_identifier(unescaped), schema_name: schema.to_string() }
}

/// The name of a function or procedure: name and identity arguments.
fn build_proc_name(name: &str, identity_arguments: &str, schema: &str) -> SchemaQualifiedName {
    SchemaQualifiedName { schema_name: schema.to_string(), escaped_name: format!("{}({identity_arguments})", escape_identifier(name)) }
}

// ---------------------------------------------------------------------------
// Queries (internal/queries/queries.sql)

const GET_SCHEMAS: &str = r#"SELECT nspname::TEXT AS schema_name
FROM pg_catalog.pg_namespace
WHERE
    nspname NOT IN ('pg_catalog', 'information_schema')
    AND nspname !~ '^pg_toast'
    AND nspname !~ '^pg_temp'
    -- Exclude schemas owned by extensions
    AND NOT EXISTS (
        SELECT depend.objid
        FROM pg_catalog.pg_depend AS depend
        WHERE
            depend.classid = 'pg_namespace'::REGCLASS
            AND depend.objid = pg_namespace.oid
            AND depend.deptype = 'e'
    )"#;

const GET_TABLES: &str = r#"SELECT
    c.oid,
    c.relname::TEXT AS table_name,
    table_namespace.nspname::TEXT AS table_schema_name,
    c.relreplident::TEXT AS replica_identity,
    c.relrowsecurity AS rls_enabled,
    c.relforcerowsecurity AS rls_forced,
    COALESCE(parent_c.relname, '')::TEXT AS parent_table_name,
    COALESCE(parent_namespace.nspname, '')::TEXT AS parent_table_schema_name,
    (CASE
        WHEN c.relkind = 'p' THEN pg_catalog.pg_get_partkeydef(c.oid)
        ELSE ''
    END)::TEXT
    AS partition_key_def,
    (CASE
        WHEN c.relispartition THEN pg_catalog.pg_get_expr(c.relpartbound, c.oid)
        ELSE ''
    END)::TEXT AS partition_for_values
FROM pg_catalog.pg_class AS c
INNER JOIN
    pg_catalog.pg_namespace AS table_namespace
    ON c.relnamespace = table_namespace.oid
LEFT JOIN
    pg_catalog.pg_inherits AS table_inherits
    ON c.oid = table_inherits.inhrelid
LEFT JOIN
    pg_catalog.pg_class AS parent_c
    ON table_inherits.inhparent = parent_c.oid
LEFT JOIN
    pg_catalog.pg_namespace AS parent_namespace
    ON parent_c.relnamespace = parent_namespace.oid
WHERE
    table_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND table_namespace.nspname !~ '^pg_toast'
    AND table_namespace.nspname !~ '^pg_temp'
    AND (c.relkind = 'r' OR c.relkind = 'p')
    -- Exclude tables owned by extensions
    AND NOT EXISTS (
        SELECT depend.objid
        FROM pg_catalog.pg_depend AS depend
        WHERE
            depend.classid = 'pg_class'::REGCLASS
            AND depend.objid = c.oid
            AND depend.deptype = 'e'
    )"#;

const GET_COLUMNS_FOR_TABLE: &str = r#"WITH identity_col_seq AS (
    SELECT
        depend.refobjid AS owner_relid,
        depend.refobjsubid AS owner_attnum,
        pg_seq.seqstart,
        pg_seq.seqincrement,
        pg_seq.seqmax,
        pg_seq.seqmin,
        pg_seq.seqcache,
        pg_seq.seqcycle
    FROM pg_catalog.pg_sequence AS pg_seq
    INNER JOIN pg_catalog.pg_depend AS depend
        ON
            depend.classid = 'pg_class'::REGCLASS
            AND pg_seq.seqrelid = depend.objid
            AND depend.refclassid = 'pg_class'::REGCLASS
            AND depend.deptype = 'i'
    INNER JOIN pg_catalog.pg_attribute AS owner_attr
        ON
            depend.refobjid = owner_attr.attrelid
            AND depend.refobjsubid = owner_attr.attnum
    WHERE owner_attr.attidentity != ''
)

SELECT
    a.attname::TEXT AS column_name,
    a.attnotnull AS is_not_null,
    a.atthasmissing AS has_missing_val_optimization,
    a.attlen AS column_size,
    a.attidentity::TEXT AS identity_type,
    identity_col_seq.seqstart AS start_value,
    identity_col_seq.seqincrement AS increment_value,
    identity_col_seq.seqmax AS max_value,
    identity_col_seq.seqmin AS min_value,
    identity_col_seq.seqcache AS cache_size,
    identity_col_seq.seqcycle AS is_cycle,
    COALESCE(coll.collname, '')::TEXT AS collation_name,
    COALESCE(collation_namespace.nspname, '')::TEXT AS collation_schema_name,
    COALESCE(
        CASE
            WHEN a.attgenerated = 's' THEN ''
            ELSE pg_catalog.pg_get_expr(d.adbin, d.adrelid)
        END, ''
    )::TEXT AS default_value,
    COALESCE(
        CASE
            WHEN a.attgenerated = 's'
                THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid)
            ELSE ''
        END, ''
    )::TEXT AS generation_expression,
    (a.attgenerated = 's') AS is_generated,
    pg_catalog.format_type(a.atttypid, a.atttypmod) AS column_type
FROM pg_catalog.pg_attribute AS a
LEFT JOIN
    pg_catalog.pg_attrdef AS d
    ON (a.attrelid = d.adrelid AND a.attnum = d.adnum)
LEFT JOIN pg_catalog.pg_collation AS coll ON a.attcollation = coll.oid
LEFT JOIN
    pg_catalog.pg_namespace AS collation_namespace
    ON coll.collnamespace = collation_namespace.oid
LEFT JOIN
    identity_col_seq
    ON
        a.attrelid = identity_col_seq.owner_relid
        AND a.attnum = identity_col_seq.owner_attnum
WHERE
    a.attrelid = $1
    AND a.attnum > 0
    AND NOT a.attisdropped
ORDER BY a.attnum"#;

const GET_INDEXES: &str = r#"SELECT
    c.oid,
    c.relname::TEXT AS index_name,
    table_c.relname::TEXT AS table_name,
    table_namespace.nspname::TEXT AS table_schema_name,
    table_c.relkind::TEXT AS owning_table_relkind,
    pg_catalog.pg_get_indexdef(c.oid)::TEXT AS def_stmt,
    COALESCE(con.conname, '')::TEXT AS constraint_name,
    COALESCE(con.contype, '')::TEXT AS constraint_type,
    COALESCE(
        pg_catalog.pg_get_constraintdef(con.oid), ''
    )::TEXT AS constraint_def,
    i.indisvalid AS index_is_valid,
    i.indisprimary AS index_is_pk,
    i.indisunique AS index_is_unique,
    COALESCE(parent_c.relname, '')::TEXT AS parent_index_name,
    COALESCE(parent_namespace.nspname, '')::TEXT AS parent_index_schema_name,
    (
        SELECT
            ARRAY_AGG(
                att.attname
                ORDER BY indkey_ord.ord
            )
        FROM UNNEST(i.indkey) WITH ORDINALITY AS indkey_ord (attnum, ord)
        INNER JOIN
            pg_catalog.pg_attribute AS att
            ON att.attrelid = table_c.oid AND indkey_ord.attnum = att.attnum
    )::TEXT [] AS column_names,
    COALESCE(con.conislocal, false) AS constraint_is_local
FROM pg_catalog.pg_class AS c
INNER JOIN pg_catalog.pg_index AS i ON (c.oid = i.indexrelid)
INNER JOIN pg_catalog.pg_class AS table_c ON (i.indrelid = table_c.oid)
INNER JOIN pg_catalog.pg_namespace AS table_namespace
    ON table_c.relnamespace = table_namespace.oid
LEFT JOIN
    pg_catalog.pg_constraint AS con
    ON (c.oid = con.conindid AND con.contype IN ('p', 'u', null))
LEFT JOIN
    pg_catalog.pg_inherits AS idx_inherits
    ON (c.oid = idx_inherits.inhrelid)
LEFT JOIN
    pg_catalog.pg_class AS parent_c
    ON (idx_inherits.inhparent = parent_c.oid)
LEFT JOIN
    pg_catalog.pg_namespace AS parent_namespace
    ON parent_c.relnamespace = parent_namespace.oid
WHERE
    table_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND table_namespace.nspname !~ '^pg_toast'
    AND table_namespace.nspname !~ '^pg_temp'
    AND (c.relkind = 'i' OR c.relkind = 'I')
    -- Exclude indexes of tables's  extensions
    AND NOT EXISTS (
        SELECT depend.objid
        FROM pg_catalog.pg_depend AS depend
        WHERE
            depend.classid = 'pg_class'::REGCLASS
            AND depend.objid = table_c.oid
            AND depend.deptype = 'e'
    )"#;

const GET_CHECK_CONSTRAINTS: &str = r#"SELECT
    pg_constraint.oid,
    pg_constraint.conname::TEXT AS constraint_name,
    (
        SELECT ARRAY_AGG(a.attname)
        FROM UNNEST(pg_constraint.conkey) AS conkey
        INNER JOIN pg_catalog.pg_attribute AS a ON conkey = a.attnum
        WHERE
            a.attrelid = pg_constraint.conrelid
            AND a.attnum = ANY(pg_constraint.conkey)
            AND NOT a.attisdropped
    )::TEXT [] AS column_names,
    pg_class.relname::TEXT AS table_name,
    table_namespace.nspname::TEXT AS table_schema_name,
    pg_constraint.convalidated AS is_valid,
    pg_constraint.connoinherit AS is_not_inheritable,
    pg_catalog.pg_get_expr(
        pg_constraint.conbin, pg_constraint.conrelid
    ) AS constraint_expression
FROM pg_catalog.pg_constraint
INNER JOIN pg_catalog.pg_class ON pg_constraint.conrelid = pg_class.oid
INNER JOIN
    pg_catalog.pg_namespace AS table_namespace
    ON pg_class.relnamespace = table_namespace.oid
WHERE
    table_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND table_namespace.nspname !~ '^pg_toast'
    AND table_namespace.nspname !~ '^pg_temp'
    AND pg_constraint.contype = 'c'
    AND pg_constraint.conislocal"#;

const GET_FOREIGN_KEY_CONSTRAINTS: &str = r#"SELECT
    pg_constraint.conname::TEXT AS constraint_name,
    constraint_c.relname::TEXT AS owning_table_name,
    constraint_namespace.nspname::TEXT AS owning_table_schema_name,
    foreign_table_c.relname::TEXT AS foreign_table_name,
    foreign_table_namespace.nspname::TEXT AS foreign_table_schema_name,
    pg_constraint.convalidated AS is_valid,
    pg_catalog.pg_get_constraintdef(pg_constraint.oid) AS constraint_def
FROM pg_catalog.pg_constraint
INNER JOIN
    pg_catalog.pg_class AS constraint_c
    ON pg_constraint.conrelid = constraint_c.oid
INNER JOIN pg_catalog.pg_namespace AS constraint_namespace
    ON pg_constraint.connamespace = constraint_namespace.oid
INNER JOIN
    pg_catalog.pg_class AS foreign_table_c
    ON pg_constraint.confrelid = foreign_table_c.oid
INNER JOIN pg_catalog.pg_namespace AS foreign_table_namespace
    ON
        foreign_table_c.relnamespace = foreign_table_namespace.oid
WHERE
    constraint_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND constraint_namespace.nspname !~ '^pg_toast'
    AND constraint_namespace.nspname !~ '^pg_temp'
    AND pg_constraint.contype = 'f'
    AND pg_constraint.conislocal"#;

const GET_PROCS: &str = r#"SELECT
    pg_proc.oid,
    pg_proc.proname::TEXT AS func_name,
    proc_namespace.nspname::TEXT AS func_schema_name,
    proc_lang.lanname::TEXT AS func_lang,
    pg_catalog.pg_get_function_identity_arguments(
        pg_proc.oid
    ) AS func_identity_arguments,
    pg_catalog.pg_get_functiondef(pg_proc.oid) AS func_def
FROM pg_catalog.pg_proc
INNER JOIN
    pg_catalog.pg_namespace AS proc_namespace
    ON pg_proc.pronamespace = proc_namespace.oid
INNER JOIN
    pg_catalog.pg_language AS proc_lang
    ON pg_proc.prolang = proc_lang.oid
WHERE
    proc_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND proc_namespace.nspname !~ '^pg_toast'
    AND proc_namespace.nspname !~ '^pg_temp'
    AND pg_proc.prokind = $1
    -- Exclude functions belonging to extensions
    AND NOT EXISTS (
        SELECT depend.objid
        FROM pg_catalog.pg_depend AS depend
        WHERE
            depend.classid = 'pg_proc'::REGCLASS
            AND depend.objid = pg_proc.oid
            AND depend.deptype = 'e'
    )"#;

const GET_DEPENDS_ON_FUNCTIONS: &str = r#"SELECT
    pg_proc.proname::TEXT AS func_name,
    proc_namespace.nspname::TEXT AS func_schema_name,
    pg_catalog.pg_get_function_identity_arguments(
        pg_proc.oid
    ) AS func_identity_arguments
FROM pg_catalog.pg_depend AS depend
INNER JOIN pg_catalog.pg_proc AS pg_proc
    ON
        depend.refclassid = 'pg_proc'::REGCLASS
        AND depend.refobjid = pg_proc.oid
INNER JOIN
    pg_catalog.pg_namespace AS proc_namespace
    ON pg_proc.pronamespace = proc_namespace.oid
WHERE
    depend.classid = $1::REGCLASS
    AND depend.objid = $2
    AND depend.deptype = 'n'"#;

const GET_TRIGGERS: &str = r#"SELECT
    trig.tgname::TEXT AS trigger_name,
    owning_c.relname::TEXT AS owning_table_name,
    owning_c_namespace.nspname::TEXT AS owning_table_schema_name,
    pg_proc.proname::TEXT AS func_name,
    proc_namespace.nspname::TEXT AS func_schema_name,
    pg_catalog.pg_get_function_identity_arguments(
        pg_proc.oid
    ) AS func_identity_arguments,
    pg_catalog.pg_get_triggerdef(trig.oid) AS trigger_def,
    trig.tgconstraint != 0 AS is_constraint
FROM pg_catalog.pg_trigger AS trig
INNER JOIN pg_catalog.pg_class AS owning_c ON trig.tgrelid = owning_c.oid
INNER JOIN
    pg_catalog.pg_namespace AS owning_c_namespace
    ON owning_c.relnamespace = owning_c_namespace.oid
INNER JOIN pg_catalog.pg_proc AS pg_proc ON trig.tgfoid = pg_proc.oid
INNER JOIN
    pg_catalog.pg_namespace AS proc_namespace
    ON pg_proc.pronamespace = proc_namespace.oid
WHERE
    owning_c_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND owning_c_namespace.nspname !~ '^pg_toast'
    AND owning_c_namespace.nspname !~ '^pg_temp'
    AND trig.tgparentid = 0
    AND NOT trig.tgisinternal"#;

const GET_SEQUENCES: &str = r#"SELECT
    seq_c.relname::TEXT AS sequence_name,
    seq_ns.nspname::TEXT AS sequence_schema_name,
    COALESCE(owner_attr.attname, '')::TEXT AS owner_column_name,
    COALESCE(owner_ns.nspname, '')::TEXT AS owner_schema_name,
    COALESCE(owner_c.relname, '')::TEXT AS owner_table_name,
    pg_seq.seqstart AS start_value,
    pg_seq.seqincrement AS increment_value,
    pg_seq.seqmax AS max_value,
    pg_seq.seqmin AS min_value,
    pg_seq.seqcache AS cache_size,
    pg_seq.seqcycle AS is_cycle,
    FORMAT_TYPE(pg_seq.seqtypid, null) AS data_type
FROM pg_catalog.pg_sequence AS pg_seq
INNER JOIN pg_catalog.pg_class AS seq_c ON pg_seq.seqrelid = seq_c.oid
INNER JOIN pg_catalog.pg_namespace AS seq_ns ON seq_c.relnamespace = seq_ns.oid
LEFT JOIN pg_catalog.pg_depend AS depend
    ON
        depend.classid = 'pg_class'::REGCLASS
        AND pg_seq.seqrelid = depend.objid
        AND depend.refclassid = 'pg_class'::REGCLASS
        AND depend.deptype IN ('a', 'i')
LEFT JOIN pg_catalog.pg_attribute AS owner_attr
    ON
        depend.refobjid = owner_attr.attrelid
        AND depend.refobjsubid = owner_attr.attnum
LEFT JOIN pg_catalog.pg_class AS owner_c ON depend.refobjid = owner_c.oid
LEFT JOIN
    pg_catalog.pg_namespace AS owner_ns
    ON owner_c.relnamespace = owner_ns.oid
WHERE
    seq_ns.nspname NOT IN ('pg_catalog', 'information_schema')
    AND seq_ns.nspname !~ '^pg_toast'
    AND seq_ns.nspname !~ '^pg_temp'
    -- Exclude sequences owned by identity columns.
    --  These manifest as internal dependency on the column
    AND (depend.deptype IS null OR depend.deptype != 'i')
    -- Exclude sequences belonging to extensions
    AND NOT EXISTS (
        SELECT ext_depend.objid
        FROM pg_catalog.pg_depend AS ext_depend
        WHERE
            ext_depend.classid = 'pg_class'::REGCLASS
            AND ext_depend.objid = pg_seq.seqrelid
            AND ext_depend.deptype = 'e'
    )"#;

const GET_EXTENSIONS: &str = r#"SELECT
    ext.oid,
    ext.extname::TEXT AS extension_name,
    ext.extversion AS extension_version,
    extension_namespace.nspname::TEXT AS schema_name
FROM pg_catalog.pg_namespace AS extension_namespace
INNER JOIN
    pg_catalog.pg_extension AS ext
    ON extension_namespace.oid = ext.extnamespace
WHERE
    extension_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND extension_namespace.nspname !~ '^pg_toast'
    AND extension_namespace.nspname !~ '^pg_temp'"#;

const GET_ENUMS: &str = r#"SELECT
    pg_type.typname::TEXT AS enum_name,
    type_namespace.nspname::TEXT AS enum_schema_name,
    (SELECT
        ARRAY_AGG(
            pg_enum.enumlabel
            ORDER BY pg_enum.enumsortorder
        )
    FROM pg_catalog.pg_enum
    WHERE pg_enum.enumtypid = pg_type.oid)::TEXT [] AS enum_labels
FROM pg_catalog.pg_type AS pg_type
INNER JOIN
    pg_catalog.pg_namespace AS type_namespace
    ON pg_type.typnamespace = type_namespace.oid
WHERE
    pg_type.typtype = 'e'
    AND type_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND type_namespace.nspname !~ '^pg_toast'
    AND type_namespace.nspname !~ '^pg_temp'
    -- Exclude enums belonging to extensions
    AND NOT EXISTS (
        SELECT ext_depend.objid
        FROM pg_catalog.pg_depend AS ext_depend
        WHERE
            ext_depend.classid = 'pg_class'::REGCLASS
            AND ext_depend.objid = pg_type.oid
            AND ext_depend.deptype = 'e'
    )"#;

const GET_POLICIES: &str = r#"WITH roles AS (
    SELECT
        oid,
        rolname
    FROM pg_catalog.pg_roles
    UNION
    (
        SELECT
            0 AS ois,
            'PUBLIC' AS role_name
    )
)

SELECT
    pol.polname::TEXT AS policy_name,
    table_c.relname::TEXT AS owning_table_name,
    table_namespace.nspname::TEXT AS owning_table_schema_name,
    pol.polpermissive AS is_permissive,
    (
        SELECT ARRAY_AGG(roles.rolname)
        FROM roles
        WHERE roles.oid = ANY(pol.polroles)
    )::TEXT [] AS applies_to,
    pol.polcmd::TEXT AS cmd,
    COALESCE(pg_catalog.pg_get_expr(
        pol.polwithcheck, pol.polrelid
    ), '')::TEXT AS check_expression,
    COALESCE(
        pg_catalog.pg_get_expr(pol.polqual, pol.polrelid), ''
    )::TEXT AS using_expression,
    (
        SELECT ARRAY_AGG(a.attname)
        FROM pg_catalog.pg_attribute AS a
        INNER JOIN pg_catalog.pg_depend AS d ON a.attnum = d.refobjsubid
        WHERE
            d.objid = pol.oid
            AND d.refobjid = table_c.oid
            AND d.refclassid = 'pg_class'::REGCLASS
            AND a.attrelid = table_c.oid
            AND NOT a.attisdropped
    )::TEXT [] AS column_names
FROM pg_catalog.pg_policy AS pol
INNER JOIN pg_catalog.pg_class AS table_c ON pol.polrelid = table_c.oid
INNER JOIN
    pg_catalog.pg_namespace AS table_namespace
    ON table_c.relnamespace = table_namespace.oid
WHERE
    table_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
    AND table_namespace.nspname !~ '^pg_toast'
    AND table_namespace.nspname !~ '^pg_temp'"#;

const GET_VIEWS: &str = r#"SELECT
    n.nspname::TEXT AS schema_name,
    c.relname::TEXT AS view_name,
    c.reloptions::TEXT [] AS rel_options,
    (SELECT
        ARRAY_AGG(DISTINCT JSONB_BUILD_OBJECT(
            'schema', dep_ns.nspname,
            'name', dep_c.relname,
            'columns', (
                SELECT
                    ARRAY_AGG(
                        a.attname::TEXT
                        ORDER BY a.attnum
                    )
                FROM pg_catalog.pg_attribute AS a
                WHERE
                    a.attrelid = dep_c.oid
                    AND a.attnum > 0
                    AND NOT a.attisdropped
                    AND a.attnum IN (
                        -- Get only columns that the view depends on
                        SELECT DISTINCT d3.refobjsubid
                        FROM pg_catalog.pg_depend AS d3
                        WHERE
                            d3.refobjid = dep_c.oid
                            AND d3.refobjsubid > 0
                            AND d3.classid = 'pg_rewrite'::REGCLASS
                            AND EXISTS (
                                SELECT 1
                                FROM pg_catalog.pg_rewrite AS rw
                                WHERE
                                    rw.oid = d3.objid
                                    AND rw.ev_class = c.oid
                            )
                    )
            )
        ))
    FROM pg_catalog.pg_depend AS d
    INNER JOIN pg_catalog.pg_rewrite AS r ON d.objid = r.oid
    INNER JOIN pg_catalog.pg_depend AS d2 ON r.oid = d2.objid
    INNER JOIN
        pg_catalog.pg_class AS dep_c
        ON d2.refobjid = dep_c.oid AND dep_c.relkind IN ('r', 'p')
    INNER JOIN
        pg_catalog.pg_namespace AS dep_ns
        ON dep_c.relnamespace = dep_ns.oid
    -- Cast to text because pgv4/pq does not support unmarshalling JSON
    -- arrays into []json.RawMessage.
    -- Instead, they must be unmarshalled as string arrays.
    -- https://github.com/lib/pq/pull/466
    WHERE d.refobjid = c.oid)::TEXT [] AS table_dependencies,
    PG_GET_VIEWDEF(c.oid, true) AS view_definition
FROM pg_catalog.pg_class AS c
INNER JOIN pg_catalog.pg_namespace AS n ON c.relnamespace = n.oid
WHERE
    c.relkind = 'v'
    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
    AND n.nspname !~ '^pg_toast'
    AND n.nspname !~ '^pg_temp'
    AND NOT EXISTS (
        SELECT depend.objid
        FROM pg_catalog.pg_depend AS depend
        WHERE
            depend.classid = 'pg_class'::REGCLASS
            AND depend.objid = c.oid
            AND depend.deptype = 'e'
    )"#;

const GET_MATERIALIZED_VIEWS: &str = r#"SELECT
    n.nspname::TEXT AS schema_name,
    c.relname::TEXT AS view_name,
    c.reloptions::TEXT [] AS rel_options,
    COALESCE(ts.spcname, '')::TEXT AS tablespace_name,
    (SELECT
        ARRAY_AGG(DISTINCT JSONB_BUILD_OBJECT(
            'schema', dep_ns.nspname,
            'name', dep_c.relname,
            'columns', (
                SELECT
                    ARRAY_AGG(
                        a.attname::TEXT
                        ORDER BY a.attnum
                    )
                FROM pg_catalog.pg_attribute AS a
                WHERE
                    a.attrelid = dep_c.oid
                    AND a.attnum > 0
                    AND NOT a.attisdropped
                    AND a.attnum IN (
                        -- Get only columns that the materialized view depends
                        -- on.
                        SELECT DISTINCT d3.refobjsubid
                        FROM pg_catalog.pg_depend AS d3
                        WHERE
                            d3.refobjid = dep_c.oid
                            AND d3.refobjsubid > 0
                            AND d3.classid = 'pg_rewrite'::REGCLASS
                            AND EXISTS (
                                SELECT 1
                                FROM pg_catalog.pg_rewrite AS rw
                                WHERE
                                    rw.oid = d3.objid
                                    AND rw.ev_class = c.oid
                            )
                    )
            )
        ))
    FROM pg_catalog.pg_depend AS d
    INNER JOIN pg_catalog.pg_rewrite AS r ON d.objid = r.oid
    INNER JOIN pg_catalog.pg_depend AS d2 ON r.oid = d2.objid
    INNER JOIN
        pg_catalog.pg_class AS dep_c
        ON d2.refobjid = dep_c.oid AND dep_c.relkind IN ('r', 'p')
    INNER JOIN
        pg_catalog.pg_namespace AS dep_ns
        ON dep_c.relnamespace = dep_ns.oid
    -- Cast to text because pgv4/pq does not support unmarshalling JSON
    -- arrays into []json.RawMessage.
    -- Instead, they must be unmarshalled as string arrays.
    -- https://github.com/lib/pq/pull/466
    WHERE d.refobjid = c.oid)::TEXT [] AS table_dependencies,
    PG_GET_VIEWDEF(c.oid, true) AS view_definition
FROM pg_catalog.pg_class AS c
INNER JOIN pg_catalog.pg_namespace AS n ON c.relnamespace = n.oid
LEFT JOIN pg_catalog.pg_tablespace AS ts ON c.reltablespace = ts.oid
WHERE
    c.relkind = 'm'
    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
    AND n.nspname !~ '^pg_toast'
    AND n.nspname !~ '^pg_temp'
    AND NOT EXISTS (
        SELECT depend.objid
        FROM pg_catalog.pg_depend AS depend
        WHERE
            depend.classid = 'pg_class'::REGCLASS
            AND depend.objid = c.oid
            AND depend.deptype = 'e'
    )"#;

const GET_TABLE_PRIVILEGES: &str = r#"WITH parsed_acl AS (
    SELECT
        c.oid AS table_oid,
        c.relname AS table_name,
        n.nspname AS table_schema_name,
        c.relowner AS owner_oid,
        (ACLEXPLODE(c.relacl)).grantee AS grantee_oid,
        (ACLEXPLODE(c.relacl)).privilege_type AS privilege_type,
        (ACLEXPLODE(c.relacl)).is_grantable AS is_grantable
    FROM pg_catalog.pg_class AS c
    INNER JOIN pg_catalog.pg_namespace AS n ON c.relnamespace = n.oid
    WHERE
        n.nspname NOT IN ('pg_catalog', 'information_schema')
        AND n.nspname !~ '^pg_toast'
        AND n.nspname !~ '^pg_temp'
        AND (c.relkind = 'r' OR c.relkind = 'p')
        AND c.relacl IS NOT null
        -- Exclude tables owned by extensions
        AND NOT EXISTS (
            SELECT depend.objid
            FROM pg_catalog.pg_depend AS depend
            WHERE
                depend.classid = 'pg_class'::REGCLASS
                AND depend.objid = c.oid
                AND depend.deptype = 'e'
        )
)

SELECT
    pa.table_name::TEXT,
    pa.table_schema_name::TEXT,
    COALESCE(grantee_role.rolname, '')::TEXT AS grantee,
    pa.privilege_type::TEXT AS privilege,
    pa.is_grantable
FROM parsed_acl AS pa
LEFT JOIN pg_catalog.pg_roles AS grantee_role
    ON pa.grantee_oid = grantee_role.oid
-- Exclude privileges granted to the table owner (these are implicit)
WHERE pa.grantee_oid != pa.owner_oid OR pa.grantee_oid = 0
ORDER BY pa.table_schema_name, pa.table_name, grantee, pa.privilege_type"#;

// ---------------------------------------------------------------------------
// Fetching

struct Fetcher<'a> {
    db: &'a PgPool,
    // Schemas to include (all if empty). Only WithIncludeSchemas is ported.
    include: &'a [String],
}

impl Fetcher<'_> {
    fn keep(&self, schema: &str) -> bool {
        self.include.is_empty() || self.include.iter().any(|s| s == schema)
    }

    async fn rows(&self, q: &str) -> Res<Vec<PgRow>> {
        Ok(sqlx::query(q).fetch_all(self.db).await?)
    }
}

/// Fetches the database schema (GetSchema with WithIncludeSchemas).
pub async fn get_schema(db: &PgPool, include: &[String]) -> Res<Schema> {
    let f = Fetcher { db, include };
    unsupported(&f).await?;
    Ok(Schema {
        named_schemas: f.fetch_named_schemas().await.map_err(|e| e.wrap("getting named schemas"))?,
        extensions: f.fetch_extensions().await.map_err(|e| e.wrap("getting extensions"))?,
        tables: f.fetch_tables().await.map_err(|e| e.wrap("getting tables"))?,
        indexes: f.fetch_indexes().await.map_err(|e| e.wrap("getting indexes"))?,
        foreign_key_constraints: f.fetch_foreign_key_cons().await.map_err(|e| e.wrap("getting foreign key constraints"))?,
        sequences: f.fetch_sequences().await.map_err(|e| e.wrap("getting sequences"))?,
        functions: f.fetch_functions().await.map_err(|e| e.wrap("getting functions"))?,
        triggers: f.fetch_triggers().await.map_err(|e| e.wrap("getting triggers"))?,
        views: f.fetch_views().await.map_err(|e| e.wrap("getting views"))?,
    })
}

/// Refuses the object kinds this port leaves out, so they can never be
/// planned wrong: rizome's state files cannot create them.
async fn unsupported(f: &Fetcher<'_>) -> Res<()> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |kind: &str, schema: &str, name: &str| found.push(format!("{kind} {}", build_name_from_unescaped(name, schema).get_fq_escaped_name()));
    for r in f.rows(GET_ENUMS).await? {
        let schema: String = r.try_get("enum_schema_name")?;
        if f.keep(&schema) {
            add("enum", &schema, &r.try_get::<String, _>("enum_name")?);
        }
    }
    for r in sqlx::query(GET_PROCS).bind(b'p' as i8).fetch_all(f.db).await? {
        let schema: String = r.try_get("func_schema_name")?;
        if f.keep(&schema) {
            add("procedure", &schema, &r.try_get::<String, _>("func_name")?);
        }
    }
    for r in f.rows(GET_MATERIALIZED_VIEWS).await? {
        let schema: String = r.try_get("schema_name")?;
        if f.keep(&schema) {
            add("materialized view", &schema, &r.try_get::<String, _>("view_name")?);
        }
    }
    for r in f.rows(GET_POLICIES).await? {
        let schema: String = r.try_get("owning_table_schema_name")?;
        if f.keep(&schema) {
            add("policy on", &schema, &r.try_get::<String, _>("owning_table_name")?);
        }
    }
    for r in f.rows(GET_TABLE_PRIVILEGES).await? {
        let schema: String = r.try_get("table_schema_name")?;
        if f.keep(&schema) {
            add("privileges on table", &schema, &r.try_get::<String, _>("table_name")?);
        }
    }
    for r in f.rows(GET_TABLES).await? {
        let schema: String = r.try_get("table_schema_name")?;
        if !f.keep(&schema) {
            continue;
        }
        let name: String = r.try_get("table_name")?;
        let partitioned = !r.try_get::<String, _>("partition_key_def")?.is_empty() || !r.try_get::<String, _>("parent_table_name")?.is_empty();
        if partitioned {
            add("partitioned table or partition", &schema, &name);
        }
        if r.try_get::<bool, _>("rls_enabled")? || r.try_get::<bool, _>("rls_forced")? {
            add("row level security on", &schema, &name);
        }
    }
    if !found.is_empty() {
        found.sort();
        found.dedup();
        return Err(err(format!("the planner does not support {}", found.join(", "))));
    }
    Ok(())
}

impl Fetcher<'_> {
    async fn fetch_named_schemas(&self) -> Res<Vec<NamedSchema>> {
        let mut out = Vec::new();
        for r in self.rows(GET_SCHEMAS).await.map_err(|e| e.wrap("GetSchemas()"))? {
            let name: String = r.try_get("schema_name")?;
            if self.keep(&name) {
                out.push(NamedSchema { name });
            }
        }
        Ok(out)
    }

    async fn fetch_extensions(&self) -> Res<Vec<Extension>> {
        let mut out = Vec::new();
        for r in self.rows(GET_EXTENSIONS).await.map_err(|e| e.wrap("GetExtensions()"))? {
            let schema: String = r.try_get("schema_name")?;
            if self.keep(&schema) {
                out.push(Extension {
                    name: build_name_from_unescaped(&r.try_get::<String, _>("extension_name")?, &schema),
                    version: r.try_get("extension_version")?,
                });
            }
        }
        Ok(out)
    }

    async fn fetch_tables(&self) -> Res<Vec<Table>> {
        let raw = self.rows(GET_TABLES).await.map_err(|e| e.wrap("GetTables()"))?;
        let mut checks_by_table: BTreeMap<String, Vec<CheckConstraint>> = BTreeMap::new();
        for (table, cc) in self.fetch_check_cons().await.map_err(|e| e.wrap("fetchCheckCons()"))? {
            checks_by_table.entry(table.get_fq_escaped_name()).or_default().push(cc);
        }
        let mut out = Vec::new();
        for r in raw {
            let schema: String = r.try_get("table_schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            let oid: Oid = r.try_get("oid")?;
            let mut columns = Vec::new();
            for c in sqlx::query(GET_COLUMNS_FOR_TABLE).bind(oid).fetch_all(self.db).await
                .map_err(|e| Error::from(e).wrap(format!("GetColumnsForTable({})", oid.0)))? {
                let collation_name: String = c.try_get("collation_name")?;
                let collation = if collation_name.is_empty() {
                    SchemaQualifiedName::default()
                } else {
                    SchemaQualifiedName { escaped_name: escape_identifier(&collation_name), schema_name: c.try_get("collation_schema_name")? }
                };
                let identity_type: String = c.try_get("identity_type")?;
                // Partitions are refused, so no column is a partition's (whose identity is the parent's).
                let identity = if identity_type.is_empty() {
                    None
                } else {
                    Some(ColumnIdentity {
                        typ: identity_type,
                        start_value: c.try_get::<Option<i64>, _>("start_value")?.unwrap_or(0),
                        increment: c.try_get::<Option<i64>, _>("increment_value")?.unwrap_or(0),
                        max_value: c.try_get::<Option<i64>, _>("max_value")?.unwrap_or(0),
                        min_value: c.try_get::<Option<i64>, _>("min_value")?.unwrap_or(0),
                        cache_size: c.try_get::<Option<i64>, _>("cache_size")?.unwrap_or(0),
                        cycle: c.try_get::<Option<bool>, _>("is_cycle")?.unwrap_or(false),
                    })
                };
                columns.push(Column {
                    name: c.try_get("column_name")?,
                    typ: c.try_get("column_type")?,
                    collation,
                    is_nullable: !c.try_get::<bool, _>("is_not_null")?,
                    has_missing_val_optimization: c.try_get("has_missing_val_optimization")?,
                    default: c.try_get("default_value")?,
                    is_generated: c.try_get("is_generated")?,
                    generation_expression: c.try_get("generation_expression")?,
                    size: c.try_get::<i16, _>("column_size")? as i32,
                    identity,
                });
            }
            let name = build_name_from_unescaped(&r.try_get::<String, _>("table_name")?, &schema);
            out.push(Table {
                check_constraints: checks_by_table.remove(&name.get_fq_escaped_name()).unwrap_or_default(),
                name,
                columns,
                replica_identity: r.try_get("replica_identity")?,
            });
        }
        Ok(out)
    }

    async fn fetch_check_cons(&self) -> Res<Vec<(SchemaQualifiedName, CheckConstraint)>> {
        let mut out = Vec::new();
        for r in self.rows(GET_CHECK_CONSTRAINTS).await.map_err(|e| e.wrap("GetCheckConstraints"))? {
            let table = build_name_from_unescaped(&r.try_get::<String, _>("table_name")?, &r.try_get::<String, _>("table_schema_name")?);
            if !self.keep(&table.schema_name) {
                continue;
            }
            let oid: Oid = r.try_get("oid")?;
            let depends_on_functions = self.fetch_depends_on_functions("pg_constraint", oid).await
                .map_err(|e| e.wrap(format!("fetchDependsOnFunctions({})", oid.0)).wrap("building check constraint"))?;
            out.push((table, CheckConstraint {
                name: r.try_get("constraint_name")?,
                key_columns: r.try_get::<Option<Vec<String>>, _>("column_names")?.unwrap_or_default(),
                expression: r.try_get("constraint_expression")?,
                is_valid: r.try_get("is_valid")?,
                is_inheritable: !r.try_get::<bool, _>("is_not_inheritable")?,
                depends_on_functions,
            }));
        }
        Ok(out)
    }

    async fn fetch_indexes(&self) -> Res<Vec<Index>> {
        let mut out = Vec::new();
        for r in self.rows(GET_INDEXES).await.map_err(|e| e.wrap("GetIndexes"))? {
            let schema: String = r.try_get("table_schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            let name: String = r.try_get("index_name")?;
            // Partitioned indexes and indexes of materialized views belong to refused kinds.
            let relkind: String = r.try_get("owning_table_relkind")?;
            if relkind != "r" || !r.try_get::<String, _>("parent_index_name")?.is_empty() {
                return Err(err(format!("index {name} on a relation of kind {relkind:?} or a partition: not supported by the planner")));
            }
            let constraint_name: String = r.try_get("constraint_name")?;
            let constraint = if constraint_name.is_empty() {
                None
            } else {
                Some(IndexConstraint {
                    typ: r.try_get("constraint_type")?,
                    escaped_constraint_name: escape_identifier(&constraint_name),
                    constraint_def: r.try_get("constraint_def")?,
                    is_local: r.try_get("constraint_is_local")?,
                })
            };
            out.push(Index {
                owning_rel_name: build_name_from_unescaped(&r.try_get::<String, _>("table_name")?, &schema),
                name,
                columns: r.try_get::<Option<Vec<String>>, _>("column_names")?.unwrap_or_default(),
                get_index_def_stmt: r.try_get("def_stmt")?,
                is_invalid: !r.try_get::<bool, _>("index_is_valid")?,
                is_unique: r.try_get("index_is_unique")?,
                constraint,
            });
        }
        Ok(out)
    }

    async fn fetch_foreign_key_cons(&self) -> Res<Vec<ForeignKeyConstraint>> {
        let mut out = Vec::new();
        for r in self.rows(GET_FOREIGN_KEY_CONSTRAINTS).await.map_err(|e| e.wrap("GetForeignKeyConstraints"))? {
            let schema: String = r.try_get("owning_table_schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            out.push(ForeignKeyConstraint {
                escaped_name: escape_identifier(&r.try_get::<String, _>("constraint_name")?),
                owning_table: build_name_from_unescaped(&r.try_get::<String, _>("owning_table_name")?, &schema),
                foreign_table: build_name_from_unescaped(&r.try_get::<String, _>("foreign_table_name")?, &r.try_get::<String, _>("foreign_table_schema_name")?),
                constraint_def: r.try_get("constraint_def")?,
                is_valid: r.try_get("is_valid")?,
            });
        }
        Ok(out)
    }

    async fn fetch_sequences(&self) -> Res<Vec<Sequence>> {
        let mut out = Vec::new();
        for r in self.rows(GET_SEQUENCES).await.map_err(|e| e.wrap("GetSequences"))? {
            let schema: String = r.try_get("sequence_schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            let owner_column: String = r.try_get("owner_column_name")?;
            let owner = if owner_column.is_empty() {
                None
            } else {
                Some(SequenceOwner {
                    table_name: build_name_from_unescaped(&r.try_get::<String, _>("owner_table_name")?, &r.try_get::<String, _>("owner_schema_name")?),
                    column_name: owner_column,
                })
            };
            out.push(Sequence {
                name: build_name_from_unescaped(&r.try_get::<String, _>("sequence_name")?, &schema),
                owner,
                typ: r.try_get("data_type")?,
                start_value: r.try_get("start_value")?,
                increment: r.try_get("increment_value")?,
                max_value: r.try_get("max_value")?,
                min_value: r.try_get("min_value")?,
                cache_size: r.try_get("cache_size")?,
                cycle: r.try_get("is_cycle")?,
            });
        }
        Ok(out)
    }

    async fn fetch_functions(&self) -> Res<Vec<Function>> {
        let mut out = Vec::new();
        for r in sqlx::query(GET_PROCS).bind(b'f' as i8).fetch_all(self.db).await.map_err(|e| Error::from(e).wrap("GetProcs"))? {
            let schema: String = r.try_get("func_schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            let oid: Oid = r.try_get("oid")?;
            let depends_on_functions = self.fetch_depends_on_functions("pg_proc", oid).await
                .map_err(|e| e.wrap(format!("fetchDependsOnFunctions({})", oid.0)))?;
            out.push(Function {
                name: build_proc_name(&r.try_get::<String, _>("func_name")?, &r.try_get::<String, _>("func_identity_arguments")?, &schema),
                function_def: r.try_get("func_def")?,
                language: r.try_get("func_lang")?,
                depends_on_functions,
            });
        }
        Ok(out)
    }

    async fn fetch_depends_on_functions(&self, system_catalog: &str, oid: Oid) -> Res<Vec<SchemaQualifiedName>> {
        let mut out = Vec::new();
        for r in sqlx::query(GET_DEPENDS_ON_FUNCTIONS).bind(system_catalog).bind(oid).fetch_all(self.db).await? {
            out.push(build_proc_name(&r.try_get::<String, _>("func_name")?, &r.try_get::<String, _>("func_identity_arguments")?,
                &r.try_get::<String, _>("func_schema_name")?));
        }
        Ok(out)
    }

    async fn fetch_triggers(&self) -> Res<Vec<Trigger>> {
        let mut out = Vec::new();
        for r in self.rows(GET_TRIGGERS).await.map_err(|e| e.wrap("GetTriggers"))? {
            let schema: String = r.try_get("owning_table_schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            out.push(Trigger {
                escaped_name: escape_identifier(&r.try_get::<String, _>("trigger_name")?),
                owning_table: build_name_from_unescaped(&r.try_get::<String, _>("owning_table_name")?, &schema),
                function: build_proc_name(&r.try_get::<String, _>("func_name")?, &r.try_get::<String, _>("func_identity_arguments")?,
                    &r.try_get::<String, _>("func_schema_name")?),
                get_trigger_def_stmt: r.try_get("trigger_def")?,
                is_constraint: r.try_get("is_constraint")?,
            });
        }
        Ok(out)
    }

    async fn fetch_views(&self) -> Res<Vec<View>> {
        let mut out = Vec::new();
        for r in self.rows(GET_VIEWS).await.map_err(|e| e.wrap("GetViews"))? {
            let schema: String = r.try_get("schema_name")?;
            if !self.keep(&schema) {
                continue;
            }
            let name: String = r.try_get("view_name")?;
            let options = rel_options_to_map(&r.try_get::<Option<Vec<String>>, _>("rel_options")?.unwrap_or_default())
                .map_err(|e| e.wrap(format!("view ({name:?})")))?;
            let table_dependencies = parse_json_table_dependencies(&r.try_get::<Option<Vec<String>>, _>("table_dependencies")?.unwrap_or_default())
                .map_err(|e| e.wrap("parsing schema qualified names JSON"))?;
            out.push(View {
                name: build_name_from_unescaped(&name, &schema),
                view_definition: r.try_get("view_definition")?,
                options,
                table_dependencies,
            });
        }
        Ok(out)
    }
}

/// Unmarshals {schema, name, columns} JSON objects.
fn parse_json_table_dependencies(vals: &[String]) -> Res<Vec<TableDependency>> {
    let mut out = Vec::new();
    for v in vals {
        let j: serde_json::Value = serde_json::from_str(v).map_err(|e| err(format!("json.Unmarshal({v:?}, SchemaQualifiedName): {e}")))?;
        let s = |k: &str| j.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let columns = j.get("columns").and_then(|c| c.as_array())
            .map(|a| a.iter().map(|c| c.as_str().unwrap_or("").to_string()).collect()).unwrap_or_default();
        out.push(TableDependency { name: build_name_from_unescaped(&s("name"), &s("schema")), columns });
    }
    Ok(out)
}

/// pg_class.reloptions to a map.
fn rel_options_to_map(vals: &[String]) -> Res<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (i, v) in vals.iter().enumerate() {
        let Some((k, val)) = v.split_once('=') else {
            return Err(err(format!("val[{i}] ({v:?}): expected 2 values when splitting by \"=\" but found 1")));
        };
        out.insert(k.to_string(), val.to_string());
    }
    Ok(out)
}
