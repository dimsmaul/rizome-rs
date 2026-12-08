//! Port of the SQL generation half of pg-schema-diff pkg/diff/sql_generator.go
//! and of named_schema_sql_generator.go, function_sql_vertex_generator.go,
//! trigger_sql_vertex_generator.go and view_sql_generator.go.
//!
//! WithNoConcurrentIndexOps is fixed: indexes are created and dropped without
//! CONCURRENTLY. Partitions, enums, procedures, materialized views, policies,
//! row level security and table privileges are refused when the schema is
//! read, so their generators (and the partition branches) are not ported.

use super::diff::{by_name, is_index_on_partitioned_table, ColumnDiff, Diff, ListDiff, OldAndNew, SchemaDiff, SqlGroupedByEffect, TableDiff};
use super::graph::{
    build_schema_obj_vertex_id, generate_partial_graph, graph_from_partials, run_after, run_before, Dependency, LegacySqlVertexGenerator,
    PartialSqlGraph, SqlVertex, SqlVertexGenerator, DIFF_TYPE_ADD_ALTER, DIFF_TYPE_DELETE, PRIORITY_LATER, PRIORITY_SOONER,
};
use super::schema::{
    escape_identifier, fq_escaped_column_name, CheckConstraint, Column, ColumnIdentity, Extension, ForeignKeyConstraint, Function, Index,
    NamedSchema, Object, Schema, SchemaQualifiedName, Sequence, Table, Trigger, View, COLUMN_IDENTITY_TYPE_ALWAYS, COLUMN_IDENTITY_TYPE_BY_DEFAULT,
    REPLICA_IDENTITY_DEFAULT,
};
use super::*;
use rand::RngCore;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

const MAX_POSTGRES_IDENTIFIER_SIZE: usize = 63;
const TMP_OBJ_NAME_PREFIX: &str = "pgschemadiff_tmp";

fn hazard_index_dropped_query_perf() -> MigrationHazard {
    hazard(HAZARD_INDEX_DROPPED, "Dropping this index means queries that use this index might perform worse because they will no longer will be able to leverage it.")
}

fn hazard_index_create_acquires_lock() -> MigrationHazard {
    hazard(HAZARD_ACQUIRES_SHARE_LOCK, "Non-concurrent index creates will lock out writes to the table during the duration of the index build.")
}

fn hazard_index_dropped_acquires_lock() -> MigrationHazard {
    hazard(HAZARD_ACQUIRES_ACCESS_EXCLUSIVE_LOCK, "Index drops will lock out all accesses to the table. They should be fast.")
}

fn hazard_sequence_cannot_track_dependencies() -> MigrationHazard {
    hazard(HAZARD_HAS_UNTRACKABLE_DEPENDENCIES, "This sequence has no owner, so it cannot be tracked. It may be in use by a table or function.")
}

fn hazard_extension_dropped_cannot_track_dependencies() -> MigrationHazard {
    hazard(HAZARD_HAS_UNTRACKABLE_DEPENDENCIES,
        "This extension may be in use by tables, indexes, functions, triggers, etc. This statement will be ran last, so this may be OK.")
}

fn hazard_extension_altered_version_upgraded() -> MigrationHazard {
    hazard(HAZARD_EXTENSION_VERSION_UPGRADE,
        "This extension's version is being upgraded. Be sure the newer version is backwards compatible with your use case.")
}

fn hazard_new_column_full_table_rewrite() -> MigrationHazard {
    hazard(HAZARD_ACQUIRES_ACCESS_EXCLUSIVE_LOCK, "Adding a new column with a volatile default value will result in a full table rewrite.")
}

fn stmt(ddl: impl Into<String>, hazards: Vec<MigrationHazard>) -> Statement {
    Statement { ddl: ddl.into(), hazards }
}

fn strip_migration_hazards(stmts: Vec<Statement>) -> Vec<Statement> {
    stmts.into_iter().map(|s| Statement { hazards: vec![], ..s }).collect()
}

/// The schemaSQLGenerator: every statement needed to resolve the diff.
pub fn alter_schema(diff: SchemaDiff) -> Res<Vec<Statement>> {
    let tables_in_new = by_name(&diff.new.tables);
    let deleted_tables = by_name(&diff.table_diffs.deletes);
    let added_tables = by_name(&diff.table_diffs.adds);
    let table_diffs_by_name: HashMap<String, &TableDiff> = diff.table_diffs.alters.iter().map(|d| (d.new.get_name(), d)).collect();

    let named_schema_statements = resolve_to_sql_grouped_by_effect(&diff.named_schema_diffs, named_schema_add, named_schema_delete, |_| Ok(vec![]))
        .map_err(|e| e.wrap("resolving named schema sql statements"))?;

    let mut partial = PartialSqlGraph::default();
    partial.concat(generate_partial_graph(&mut TableSqlVertexGenerator, &diff.table_diffs).map_err(|e| e.wrap("resolving table diff"))?);

    let extension_statements = resolve_to_sql_grouped_by_effect(&diff.extension_diffs, extension_add, extension_delete, extension_alter)
        .map_err(|e| e.wrap("resolving extension diff"))?;

    let mut rename = RenameConflictingIndexSqlVertexGenerator { old_schema_indexes_by_name: by_name(&diff.old.indexes), index_renames_by_old_name: HashMap::new() };
    partial.concat(generate_partial_graph(&mut rename, &diff.index_diffs).map_err(|e| e.wrap("resolving renaming conflicting indexes diff"))?);

    let mut indexes = IndexSqlVertexGenerator {
        deleted_tables_by_name: &deleted_tables,
        added_tables_by_name: &added_tables,
        tables_in_new_schema_by_name: &tables_in_new,
        renames: &rename.index_renames_by_old_name,
    };
    partial.concat(generate_partial_graph(&mut indexes, &diff.index_diffs).map_err(|e| e.wrap("resolving index diff"))?);

    let mut fks = ForeignKeyConstraintSqlVertexGenerator::new(&diff.old, &diff.new, &diff.table_diffs);
    partial.concat(generate_partial_graph(&mut fks, &diff.foreign_key_constraint_diffs).map_err(|e| e.wrap("resolving foreign key constraint diff"))?);

    let mut sequences = SequenceSqlVertexGenerator { deleted_tables_by_name: &deleted_tables, table_diffs_by_name: &table_diffs_by_name };
    partial.concat(generate_partial_graph(&mut sequences, &diff.sequence_diffs).map_err(|e| e.wrap("resolving sequence diff"))?);
    partial.concat(generate_partial_graph(&mut SequenceOwnershipSqlVertexGenerator, &diff.sequence_diffs)
        .map_err(|e| e.wrap("resolving sequence ownership diff"))?);

    partial.concat(generate_partial_graph(&mut FunctionSqlVertexGenerator, &diff.function_diffs).map_err(|e| e.wrap("resolving function diff"))?);
    partial.concat(generate_partial_graph(&mut TriggerSqlVertexGenerator, &diff.trigger_diffs).map_err(|e| e.wrap("resolving trigger diff"))?);
    partial.concat(generate_partial_graph(&mut ViewSqlGenerator, &diff.view_diffs).map_err(|e| e.wrap("resolving view diff"))?);

    let graph = graph_from_partials(partial).map_err(|e| e.wrap("converting to graph"))?;
    let graph_statements = graph.to_ordered_statements().map_err(|e| e.wrap("getting ordered statements"))?;

    // Schemas and extensions first, and dropped last: everything else may
    // depend on them. Then the naive delete/add/alter ordering of the graph.
    let mut out = Vec::new();
    out.extend(named_schema_statements.adds);
    out.extend(named_schema_statements.alters);
    out.extend(extension_statements.adds);
    out.extend(extension_statements.alters);
    out.extend(graph_statements);
    out.extend(extension_statements.deletes);
    out.extend(named_schema_statements.deletes);
    Ok(out)
}

fn resolve_to_sql_grouped_by_effect<S: Object, D: Diff<S>>(ld: &ListDiff<S, D>, add: impl Fn(&S) -> Res<Vec<Statement>>,
    delete: impl Fn(&S) -> Res<Vec<Statement>>, alter: impl Fn(&D) -> Res<Vec<Statement>>) -> Res<SqlGroupedByEffect> {
    let mut g = SqlGroupedByEffect { adds: vec![], deletes: vec![], alters: vec![] };
    for a in &ld.adds {
        g.adds.extend(add(a).map_err(|e| e.wrap(format!("generating SQL for add {}", a.get_name())))?);
    }
    for d in &ld.deletes {
        g.deletes.extend(delete(d).map_err(|e| e.wrap(format!("generating SQL for delete {}", d.get_name())))?);
    }
    for a in &ld.alters {
        g.alters.extend(alter(a).map_err(|e| e.wrap(format!("generating SQL for diff {}", a.new().get_name())))?);
    }
    Ok(g)
}

// ---------------------------------------------------------------------------
// Named schemas

fn named_schema_add(s: &NamedSchema) -> Res<Vec<Statement>> {
    Ok(vec![stmt(format!("CREATE SCHEMA {}", escape_identifier(&s.name)), vec![])])
}

fn named_schema_delete(s: &NamedSchema) -> Res<Vec<Statement>> {
    Ok(vec![stmt(format!("DROP SCHEMA {}", escape_identifier(&s.name)), vec![])])
}

// ---------------------------------------------------------------------------
// Tables

/// The table generator. Its partition-related state is not ported.
struct TableSqlVertexGenerator;

impl LegacySqlVertexGenerator<Table, TableDiff> for TableSqlVertexGenerator {
    fn add_stmts(&mut self, table: &Table) -> Res<Vec<Statement>> {
        let mut column_defs = Vec::new();
        for column in &table.columns {
            column_defs.push(format!("\t{}", build_column_definition(column).map_err(|e| e.wrap("building column definition"))?));
        }
        let mut stmts = vec![stmt(format!("CREATE TABLE {} (\n{}\n)", table.name.get_fq_escaped_name(), column_defs.join(",\n")), vec![])];

        let csg = CheckConstraintSqlVertexGenerator {
            table_name: table.name.clone(),
            new_schema_columns_by_name: HashMap::new(),
            old_schema_columns_by_name: HashMap::new(),
            added_columns_by_name: HashMap::new(),
            deleted_columns_by_name: HashMap::new(),
            is_new_table: true,
        };
        for cc in &table.check_constraints {
            let add = csg.add_check(cc).map_err(|e| e.wrap(format!("generating add check constraint statements for check constraint {}", cc.name)))?;
            // Remove hazards from statements since the table is brand new.
            stmts.extend(strip_migration_hazards(add));
        }
        if table.replica_identity != REPLICA_IDENTITY_DEFAULT {
            let mut s = alter_replica_identity_statement(&table.name, &table.replica_identity).map_err(|e| e.wrap("building replica identity statement"))?;
            s.hazards = vec![];
            stmts.push(s);
        }
        Ok(stmts)
    }

    fn delete_stmts(&mut self, table: &Table) -> Res<Vec<Statement>> {
        Ok(vec![stmt(format!("DROP TABLE {}", table.name.get_fq_escaped_name()), vec![hazard(HAZARD_DELETES_DATA, "Deletes all rows in the table (and the table itself)")])])
    }

    fn alter_stmts(&mut self, diff: &TableDiff) -> Res<Vec<Statement>> {
        let mut stmts = self.alter_base_table(diff).map_err(|e| e.wrap("altering base table"))?;
        if diff.old.replica_identity != diff.new.replica_identity {
            stmts.push(alter_replica_identity_statement(&diff.new.name, &diff.new.replica_identity).map_err(|e| e.wrap("building replica identity statement"))?);
        }
        Ok(stmts)
    }

    fn get_sql_vertex_id(&self, table: &Table, diff_type: &str) -> String {
        build_table_vertex_id(&table.name, diff_type)
    }

    fn get_add_alter_dependencies(&self, table: &Table, _: Option<&Table>) -> Res<Vec<Dependency>> {
        Ok(vec![run_after(&self.get_sql_vertex_id(table, DIFF_TYPE_ADD_ALTER), &self.get_sql_vertex_id(table, DIFF_TYPE_DELETE))])
    }

    fn get_delete_dependencies(&self, _: &Table) -> Res<Vec<Dependency>> {
        Ok(vec![])
    }
}

impl TableSqlVertexGenerator {
    fn alter_base_table(&self, diff: &TableDiff) -> Res<Vec<Statement>> {
        let mut check_diff = diff.check_constraint_diff.clone();
        let mut temp_ccs = Vec::new();
        for col_diff in get_dangerous_not_null_alters(&diff.columns_diff.alters, &diff.new.check_constraints, &diff.old.check_constraints) {
            let cc = build_temp_not_null_constraint(col_diff);
            check_diff.adds.push(cc.clone());
            temp_ccs.push(cc);
        }

        let mut partial = generate_partial_graph(&mut ColumnSqlVertexGenerator { table_name: diff.new.name.clone() }, &diff.columns_diff)
            .map_err(|e| e.wrap("resolving index diff"))?;

        let mut ccg = CheckConstraintSqlVertexGenerator {
            table_name: diff.new.name.clone(),
            new_schema_columns_by_name: by_name(&diff.new.columns),
            old_schema_columns_by_name: by_name(&diff.old.columns),
            added_columns_by_name: by_name(&diff.columns_diff.adds),
            deleted_columns_by_name: by_name(&diff.columns_diff.deletes),
            is_new_table: false,
        };
        partial.concat(generate_partial_graph(&mut ccg, &check_diff).map_err(|e| e.wrap("resolving check constraints sql"))?);

        let mut drop_temp_ccs = Vec::new();
        for cc in &temp_ccs {
            let p = SqlVertexGenerator::<CheckConstraint, OldAndNew<CheckConstraint>>::delete(&mut ccg, cc).map_err(|e| e.wrap("deleting temp check constraint"))?;
            drop_temp_ccs.extend(p.statements());
        }

        let graph = graph_from_partials(partial).map_err(|_| err("converting to graph"))?;
        let mut stmts = graph.to_ordered_statements().map_err(|e| e.wrap("getting ordered statements from columnGraphs"))?;
        // Drop the temporary check constraints that made "NOT NULL" not need
        // an extended table lock.
        stmts.extend(drop_temp_ccs);
        Ok(stmts)
    }
}

fn alter_replica_identity_statement(table: &SchemaQualifiedName, identity: &str) -> Res<Statement> {
    let alter_type = match identity {
        "d" => "DEFAULT",
        "f" => "FULL",
        "n" => "NOTHING",
        // Index replica identity is not supported.
        _ => return Err(not_implemented(format!("getting replica identity alter type: unknown/unsupported replica identity {identity}"))),
    };
    Ok(stmt(format!("{} REPLICA IDENTITY {alter_type}", alter_table_prefix(table)),
        vec![hazard(HAZARD_CORRECTNESS, "Changing replica identity may change the behavior of processes dependent on logical replication")]))
}

pub fn build_table_vertex_id(name: &SchemaQualifiedName, diff_type: &str) -> String {
    build_schema_obj_vertex_id("table", &name.get_fq_escaped_name(), diff_type)
}

/// Alters from nullable to NOT NULL without a valid NOT NULL check
/// constraint backing them.
fn get_dangerous_not_null_alters<'a>(altered: &'a [ColumnDiff], new_ccs: &[CheckConstraint], old_ccs: &[CheckConstraint]) -> Vec<&'a ColumnDiff> {
    let safe: Vec<&String> = new_ccs.iter().chain(old_ccs).filter(|cc| is_valid_not_null_cc(cc)).map(|cc| &cc.key_columns[0]).collect();
    altered.iter().filter(|d| d.old.is_nullable && !d.new.is_nullable && !safe.contains(&&d.new.name)).collect()
}

// Matches the simplest valid NOT NULL check constraint; a false positive is
// much worse than a false negative.
static IS_NOT_NULL_CC_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^\(*((".*")|(\S*)) IS NOT NULL\)*$"#).unwrap());

fn is_valid_not_null_cc(cc: &CheckConstraint) -> bool {
    cc.key_columns.len() == 1 && cc.is_valid && IS_NOT_NULL_CC_REGEX.is_match(&cc.expression)
}

fn build_temp_not_null_constraint(col_diff: &ColumnDiff) -> CheckConstraint {
    CheckConstraint {
        name: format!("{TMP_OBJ_NAME_PREFIX}nn_{}", random_uuid()),
        key_columns: vec![col_diff.new.name.clone()],
        expression: format!("{} IS NOT NULL", escape_identifier(&col_diff.new.name)),
        is_valid: true,
        is_inheritable: true,
        depends_on_functions: vec![],
    }
}

/// pgidentifier.RandomUUID: a random UUID, base64 encoded with an alphabet
/// usable in identifiers (needs a letter in front).
fn random_uuid() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789$_";
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant RFC 4122
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, c)| n | (*c as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Columns

struct ColumnSqlVertexGenerator {
    table_name: SchemaQualifiedName,
}

impl LegacySqlVertexGenerator<Column, ColumnDiff> for ColumnSqlVertexGenerator {
    fn add_stmts(&mut self, column: &Column) -> Res<Vec<Statement>> {
        let def = build_column_definition(column).map_err(|e| e.wrap("building column definition"))?;
        let mut s = stmt(format!("{} ADD COLUMN {def}", alter_table_prefix(&self.table_name)), vec![]);
        // Generated columns compute the expression for every row: a full
        // table rewrite. Constant defaults use the fast default.
        if column.is_generated {
            s.hazards.push(hazard_new_column_full_table_rewrite());
        }
        Ok(vec![s])
    }

    fn delete_stmts(&mut self, column: &Column) -> Res<Vec<Statement>> {
        Ok(vec![stmt(format!("{} DROP COLUMN {}", alter_table_prefix(&self.table_name), escape_identifier(&column.name)),
            vec![hazard(HAZARD_DELETES_DATA, "Deletes all values in the column")])])
    }

    fn alter_stmts(&mut self, diff: &ColumnDiff) -> Res<Vec<Statement>> {
        if diff.old_ordering != diff.new_ordering {
            return Err(not_implemented(format!("old={}; new={}: column ordering changed", diff.old_ordering, diff.new_ordering)));
        }
        let (old, new) = (&diff.old, &diff.new);
        let mut stmts = Vec::new();
        let prefix = self.alter_column_prefix(new);

        // NOT NULL before an identity is added (identity columns are not null).
        if old.is_nullable != new.is_nullable && !new.is_nullable {
            stmts.push(stmt(format!("{prefix} SET NOT NULL"), vec![]));
        }
        // Drop the default before type conversion and before an identity is added.
        if !old.default.is_empty() && new.default.is_empty() {
            stmts.push(stmt(format!("{prefix} DROP DEFAULT"), vec![]));
        }
        stmts.extend(self.build_update_identity_statements(old, new).map_err(|e| e.wrap("building update identity statements"))?);
        // DROP NOT NULL after the column stops being an identity column.
        if old.is_nullable != new.is_nullable && new.is_nullable {
            stmts.push(stmt(format!("{prefix} DROP NOT NULL"), vec![]));
        }

        if !equal_fold(&old.typ, &new.typ) || !equal_fold(&old.collation.get_fq_escaped_name(), &new.collation.get_fq_escaped_name()) {
            stmts.push(self.generate_type_transformation_statement(new, &old.typ, &new.typ, &new.collation));
            // SET TYPE removes the column's statistics: regenerate them.
            stmts.push(stmt(format!("ANALYZE {} ({})", self.table_name.get_fq_escaped_name(), escape_identifier(&new.name)),
                vec![hazard(HAZARD_IMPACTS_DATABASE_PERFORMANCE, "Running analyze will read rows from the table, putting increased load on the database and consuming database resources. It won't prevent reads/writes to the table, but it could affect performance when executing queries.")]));
        }

        // Set the default after the type conversion.
        if old.default != new.default && !new.default.is_empty() {
            stmts.push(stmt(format!("{prefix} SET DEFAULT {}", new.default), vec![]));
        }
        Ok(stmts)
    }

    fn get_sql_vertex_id(&self, column: &Column, diff_type: &str) -> String {
        build_column_vertex_id(&column.name, diff_type)
    }

    fn get_add_alter_dependencies(&self, col: &Column, _: Option<&Column>) -> Res<Vec<Dependency>> {
        Ok(vec![run_before(&self.get_sql_vertex_id(col, DIFF_TYPE_DELETE), &self.get_sql_vertex_id(col, DIFF_TYPE_ADD_ALTER))])
    }

    fn get_delete_dependencies(&self, _: &Column) -> Res<Vec<Dependency>> {
        Ok(vec![])
    }
}

impl ColumnSqlVertexGenerator {
    fn alter_column_prefix(&self, col: &Column) -> String {
        format!("{} ALTER COLUMN {}", alter_table_prefix(&self.table_name), escape_identifier(&col.name))
    }

    fn generate_type_transformation_statement(&self, col: &Column, old_type: &str, new_type: &str, collation: &SchemaQualifiedName) -> Statement {
        if equal_fold(old_type, "bigint") && equal_fold(new_type, "timestamp without time zone") {
            return stmt(format!("{} SET DATA TYPE {new_type} using pg_catalog.to_timestamp({}::pg_catalog.float8 OPERATOR(pg_catalog./) 1000.0::pg_catalog.float8)",
                self.alter_column_prefix(col), escape_identifier(&col.name)),
                vec![hazard(HAZARD_ACQUIRES_ACCESS_EXCLUSIVE_LOCK, "This will completely lock the table while the data is being re-written for a duration of time that scales with the size of your data. The values previously stored as BIGINT will be translated into a TIMESTAMP value via the PostgreSQL to_timestamp() function. This translation will assume that the values stored in BIGINT represent a millisecond epoch value.")]);
        }
        let collation_modifier = if collation.is_empty() { String::new() } else { format!("COLLATE {} ", collation.get_fq_escaped_name()) };
        stmt(format!("{} SET DATA TYPE {new_type} {collation_modifier}using {}::{new_type}", self.alter_column_prefix(col), escape_identifier(&col.name)),
            vec![hazard(HAZARD_ACQUIRES_ACCESS_EXCLUSIVE_LOCK, "This will completely lock the table while the data is being re-written. The duration of this conversion depends on if the type conversion is trivial or not. A non-trivial conversion will require a table rewrite. A trivial conversion is one where the binary values are coercible and the column contents are not changing.")])
    }

    fn build_update_identity_statements(&self, old: &Column, new: &Column) -> Res<Vec<Statement>> {
        if old.identity == new.identity {
            return Ok(vec![]);
        }
        let Some(ni) = &new.identity else {
            return Ok(vec![stmt(format!("{} DROP IDENTITY", self.alter_column_prefix(old)), vec![])]);
        };
        let Some(oi) = &old.identity else {
            let def = build_column_identity_definition(ni).map_err(|e| e.wrap("building column identity definition"))?;
            return Ok(vec![stmt(format!("{} ADD {def}", self.alter_column_prefix(new)), vec![])]);
        };
        let mut modifications = Vec::new();
        if oi.typ != ni.typ {
            let m = column_identity_type_to_modifier(&ni.typ).map_err(|e| e.wrap("column identity type modifier"))?;
            modifications.push(format!("\tSET GENERATED {m}"));
        }
        if oi.increment != ni.increment {
            modifications.push(format!("\tSET INCREMENT BY {}", ni.increment));
        }
        if oi.min_value != ni.min_value {
            modifications.push(format!("\tSET MINVALUE {}", ni.min_value));
        }
        if oi.max_value != ni.max_value {
            modifications.push(format!("\tSET MAXVALUE {}", ni.max_value));
        }
        if oi.start_value != ni.start_value {
            modifications.push(format!("\tSET START {}", ni.start_value));
        }
        if oi.cache_size != ni.cache_size {
            modifications.push(format!("\tSET CACHE {}", ni.cache_size));
        }
        if oi.cycle != ni.cycle {
            modifications.push(format!("\tSET {}CYCLE", if ni.cycle { "" } else { "NO " }));
        }
        Ok(vec![stmt(format!("{}\n{}", self.alter_column_prefix(new), modifications.join("\n")), vec![])])
    }
}

/// strings.EqualFold.
fn equal_fold(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn build_column_vertex_id(column_name: &str, diff_type: &str) -> String {
    build_schema_obj_vertex_id("column", column_name, diff_type)
}

fn build_column_definition(column: &Column) -> Res<String> {
    let mut sb = format!("{} {}", escape_identifier(&column.name), column.typ);
    if column.is_collated() {
        sb += &format!(" COLLATE {}", column.collation.get_fq_escaped_name());
    }
    if column.is_generated {
        sb += &format!(" GENERATED ALWAYS AS ({}) STORED", column.generation_expression);
    } else if !column.default.is_empty() {
        sb += &format!(" DEFAULT {}", column.default);
    }
    if !column.is_nullable {
        sb += " NOT NULL";
    }
    if let Some(identity) = &column.identity {
        sb += &format!(" {}", build_column_identity_definition(identity).map_err(|e| e.wrap("building column identity definition"))?);
    }
    Ok(sb)
}

fn build_column_identity_definition(identity: &ColumnIdentity) -> Res<String> {
    let type_modifier = column_identity_type_to_modifier(&identity.typ).map_err(|e| e.wrap("column identity type modifier"))?;
    let cycle_modifier = if identity.cycle { "" } else { "NO " };
    Ok(format!("GENERATED {type_modifier} AS IDENTITY (INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {} {cycle_modifier}CYCLE)",
        identity.increment, identity.min_value, identity.max_value, identity.start_value, identity.cache_size))
}

fn column_identity_type_to_modifier(val: &str) -> Res<&'static str> {
    match val {
        COLUMN_IDENTITY_TYPE_ALWAYS => Ok("ALWAYS"),
        COLUMN_IDENTITY_TYPE_BY_DEFAULT => Ok("BY DEFAULT"),
        _ => Err(err(format!("unknown identity type {val:?}"))),
    }
}

// ---------------------------------------------------------------------------
// Renaming indexes that are recreated, so the new one can be built first

struct RenameConflictingIndexSqlVertexGenerator {
    // Identifies whether an index is being recreated.
    old_schema_indexes_by_name: HashMap<String, Index>,
    index_renames_by_old_name: HashMap<String, String>,
}

impl LegacySqlVertexGenerator<Index, OldAndNew<Index>> for RenameConflictingIndexSqlVertexGenerator {
    fn add_stmts(&mut self, index: &Index) -> Res<Vec<Statement>> {
        let Some(old) = self.old_schema_indexes_by_name.get(&index.get_name()) else {
            return Ok(vec![]);
        };
        if old.is_pk() && index.is_pk() {
            // Two primary keys cannot exist at once: the new one is created after the old one is dropped.
            return Ok(vec![]);
        }
        let new_name = generate_non_conflicting_name(index);
        self.index_renames_by_old_name.insert(index.get_name(), new_name.clone());
        Ok(vec![stmt(format!("ALTER INDEX {} RENAME TO {}", index.get_schema_qualified_name().get_fq_escaped_name(), escape_identifier(&new_name)), vec![])])
    }

    fn delete_stmts(&mut self, _: &Index) -> Res<Vec<Statement>> {
        Ok(vec![])
    }

    fn alter_stmts(&mut self, _: &OldAndNew<Index>) -> Res<Vec<Statement>> {
        Ok(vec![])
    }

    fn get_sql_vertex_id(&self, index: &Index, diff_type: &str) -> String {
        build_rename_conflicting_index_vertex_id(&index.get_schema_qualified_name(), diff_type)
    }

    fn get_add_alter_dependencies(&self, _: &Index, _: Option<&Index>) -> Res<Vec<Dependency>> {
        Ok(vec![])
    }

    fn get_delete_dependencies(&self, _: &Index) -> Res<Vec<Dependency>> {
        Ok(vec![])
    }
}

fn generate_non_conflicting_name(index: &Index) -> String {
    let prefix = format!("{TMP_OBJ_NAME_PREFIX}idx_");
    let suffix = format!("_{}", random_uuid());
    let max = MAX_POSTGRES_IDENTIFIER_SIZE - prefix.len() - suffix.len();
    let name = index.name.as_bytes();
    let name = String::from_utf8_lossy(&name[..name.len().min(max)]);
    format!("{prefix}{name}{suffix}")
}

fn build_rename_conflicting_index_vertex_id(name: &SchemaQualifiedName, diff_type: &str) -> String {
    build_schema_obj_vertex_id("indexrename", &name.get_name(), diff_type)
}

// ---------------------------------------------------------------------------
// Indexes

struct IndexSqlVertexGenerator<'a> {
    deleted_tables_by_name: &'a HashMap<String, Table>,
    // Whether hazards apply (a new table has no data).
    added_tables_by_name: &'a HashMap<String, Table>,
    tables_in_new_schema_by_name: &'a HashMap<String, Table>,
    // Renames made by the rename generator (old name -> unescaped new name).
    renames: &'a HashMap<String, String>,
}

impl LegacySqlVertexGenerator<Index, OldAndNew<Index>> for IndexSqlVertexGenerator<'_> {
    fn add_stmts(&mut self, index: &Index) -> Res<Vec<Statement>> {
        let stmts = self.add_idx_stmts_with_hazards(index)?;
        if self.added_tables_by_name.contains_key(&index.owning_rel_name.get_name()) {
            return Ok(strip_migration_hazards(stmts));
        }
        Ok(stmts)
    }

    fn delete_stmts(&mut self, index: &Index) -> Res<Vec<Statement>> {
        // Dropped with its table.
        if self.deleted_tables_by_name.contains_key(&index.owning_rel_name.get_name()) {
            return Ok(vec![]);
        }
        if let Some(c) = &index.constraint {
            // Dropping the constraint drops the index. The index may have
            // been renamed, which renames the constraint.
            let mut name = c.escaped_constraint_name.clone();
            if let Some(rename) = self.renames.get(&index.get_name()) {
                name = escape_identifier(rename);
            }
            return Ok(vec![stmt(drop_constraint_ddl(&index.owning_rel_name, &name), vec![hazard_index_dropped_acquires_lock(), hazard_index_dropped_query_perf()])]);
        }
        is_index_on_partitioned_table(self.tables_in_new_schema_by_name, index)?;
        let mut to_drop = index.clone();
        if let Some(rename) = self.renames.get(&index.get_name()) {
            to_drop.name = rename.clone();
        }
        Ok(vec![stmt(format!("DROP INDEX {}", to_drop.get_schema_qualified_name().get_fq_escaped_name()),
            vec![hazard_index_dropped_acquires_lock(), hazard_index_dropped_query_perf()])])
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<Index>) -> Res<Vec<Statement>> {
        let mut stmts = Vec::new();
        let mut old = diff.old.clone();
        is_index_on_partitioned_table(self.tables_in_new_schema_by_name, &diff.new)?;
        if old.constraint.is_none() && diff.new.constraint.is_some() {
            stmts.push(add_index_constraint(&diff.new).map_err(|e| e.wrap("generating add constraint statement"))?);
            old.constraint = diff.new.constraint.clone();
        }
        if old != diff.new {
            return Err(err(format!("index diff could not be resolved: old={old:?} new={:?}", diff.new)));
        }
        Ok(stmts)
    }

    fn get_sql_vertex_id(&self, index: &Index, diff_type: &str) -> String {
        build_index_vertex_id(&index.get_schema_qualified_name(), diff_type)
    }

    fn get_add_alter_dependencies(&self, index: &Index, _: Option<&Index>) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(index, DIFF_TYPE_ADD_ALTER);
        Ok(vec![
            // Rename the old version of the index (if any) before the new one is added.
            run_after(&id, &build_rename_conflicting_index_vertex_id(&index.get_schema_qualified_name(), DIFF_TYPE_ADD_ALTER)),
            run_after(&id, &build_table_vertex_id(&index.owning_rel_name, DIFF_TYPE_ADD_ALTER)),
        ])
    }

    fn get_delete_dependencies(&self, index: &Index) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(index, DIFF_TYPE_DELETE);
        let mut deps = vec![
            // Drop the index after it has been renamed.
            run_after(&id, &build_rename_conflicting_index_vertex_id(&index.get_schema_qualified_name(), DIFF_TYPE_ADD_ALTER)),
            run_after(&id, &build_table_vertex_id(&index.owning_rel_name, DIFF_TYPE_DELETE)),
        ];
        deps.extend(self.add_deps_on_relation_add_alter_if_necessary(index));
        Ok(deps)
    }
}

impl IndexSqlVertexGenerator<'_> {
    fn add_idx_stmts_with_hazards(&self, index: &Index) -> Res<Vec<Statement>> {
        if index.is_invalid {
            return Err(not_implemented("can't create an invalid index"));
        }
        is_index_on_partitioned_table(self.tables_in_new_schema_by_name, index)?;
        // Non-concurrent (WithNoConcurrentIndexOps).
        let mut stmts = vec![stmt(index.get_index_def_stmt.clone(), vec![hazard_index_create_acquires_lock()])];
        if index.constraint.is_some() {
            stmts.push(add_index_constraint(index).map_err(|e| e.wrap("generating add constraint statement"))?);
        }
        Ok(stmts)
    }

    fn add_deps_on_relation_add_alter_if_necessary(&self, index: &Index) -> Vec<Dependency> {
        let Some(parent_table) = self.tables_in_new_schema_by_name.get(&index.owning_rel_name.get_name()) else {
            // The table is deleted: no alters to come before.
            return vec![];
        };
        // Forces the index drop before the table's add/alter statements.
        let deps = vec![run_before(&self.get_sql_vertex_id(index, DIFF_TYPE_DELETE), &build_table_vertex_id(&index.owning_rel_name, DIFF_TYPE_ADD_ALTER))];
        // Drop a primary key index before the table is altered (nullability changes).
        if index.is_pk() {
            return deps;
        }
        // Drop the index before the columns it uses are dropped.
        let columns = by_name(&parent_table.columns);
        if index.columns.iter().any(|c| !columns.contains_key(c)) {
            return deps;
        }
        vec![]
    }
}

fn add_index_constraint(index: &Index) -> Res<Statement> {
    let c = index.constraint.as_ref().unwrap();
    let typ = match c.typ.as_str() {
        "p" => "PRIMARY KEY",
        "u" => "UNIQUE",
        t => return Err(err(format!("getting constraint type as SQL: unknown/unsupported index constraint type: {t}"))),
    };
    Ok(stmt(format!("{} {typ} USING INDEX {}", add_constraint_prefix(&index.owning_rel_name, &c.escaped_constraint_name),
        index.get_schema_qualified_name().escaped_name), vec![]))
}

fn build_index_vertex_id(name: &SchemaQualifiedName, diff_type: &str) -> String {
    build_schema_obj_vertex_id("index", &name.get_fq_escaped_name(), diff_type)
}

// ---------------------------------------------------------------------------
// Check constraints

struct CheckConstraintSqlVertexGenerator {
    table_name: SchemaQualifiedName,
    new_schema_columns_by_name: HashMap<String, Column>,
    old_schema_columns_by_name: HashMap<String, Column>,
    added_columns_by_name: HashMap<String, Column>,
    deleted_columns_by_name: HashMap<String, Column>,
    is_new_table: bool,
}

impl CheckConstraintSqlVertexGenerator {
    fn add_check(&self, con: &CheckConstraint) -> Res<Vec<Statement>> {
        // Check constraints are not revalidated when a UDF changes: not supported.
        if !con.depends_on_functions.is_empty() {
            return Err(not_implemented("check constraints that depend on UDFs"));
        }
        if !con.is_valid || self.is_new_table {
            return Ok(vec![self.create_check_constraint_statement(con)]);
        }
        // A valid constraint on an existing table: add it NOT VALID, then validate.
        let mut invalid = con.clone();
        invalid.is_valid = false;
        Ok(vec![self.create_check_constraint_statement(&invalid), validate_constraint_statement(&self.table_name, &escape_identifier(&con.name))])
    }

    fn create_check_constraint_statement(&self, con: &CheckConstraint) -> Statement {
        let mut hazards = Vec::new();
        let mut sb = format!("{} CHECK({})", add_constraint_prefix(&self.table_name, &escape_identifier(&con.name)), con.expression);
        if !con.is_inheritable {
            sb += " NO INHERIT";
        }
        if !con.is_valid {
            sb += " NOT VALID";
        } else {
            hazards.push(hazard(HAZARD_ACQUIRES_ACCESS_EXCLUSIVE_LOCK, "This will lock reads and writes to the owning table while the constraint is being added. Instead, consider adding the constraint as NOT VALID and validating it later."));
        }
        stmt(sb, hazards)
    }
}

impl LegacySqlVertexGenerator<CheckConstraint, OldAndNew<CheckConstraint>> for CheckConstraintSqlVertexGenerator {
    fn add_stmts(&mut self, con: &CheckConstraint) -> Res<Vec<Statement>> {
        self.add_check(con)
    }

    fn delete_stmts(&mut self, con: &CheckConstraint) -> Res<Vec<Statement>> {
        if !con.depends_on_functions.is_empty() {
            return Err(not_implemented("check constraints that depend on UDFs"));
        }
        Ok(vec![stmt(drop_constraint_ddl(&self.table_name, &escape_identifier(&con.name)), vec![])])
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<CheckConstraint>) -> Res<Vec<Statement>> {
        let mut old = diff.old.clone();
        let mut stmts = Vec::new();
        if !diff.old.is_valid && diff.new.is_valid {
            stmts.push(validate_constraint_statement(&self.table_name, &escape_identifier(&diff.new.name)));
            old.is_valid = diff.new.is_valid;
        }
        // Key column order does not matter.
        old.key_columns.sort();
        let mut new = diff.new.clone();
        new.key_columns.sort();
        if old != new {
            return Err(not_implemented(format!("altering check constraint to resolve the following diff old={old:?} new={:?}", diff.new)));
        } else if !diff.old.depends_on_functions.is_empty() || !diff.new.depends_on_functions.is_empty() {
            return Err(not_implemented("check constraints that depend on UDFs"));
        }
        Ok(stmts)
    }

    fn get_sql_vertex_id(&self, con: &CheckConstraint, diff_type: &str) -> String {
        build_schema_obj_vertex_id("checkconstraint", &con.name, diff_type)
    }

    fn get_add_alter_dependencies(&self, con: &CheckConstraint, _: Option<&CheckConstraint>) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(con, DIFF_TYPE_ADD_ALTER);
        let mut deps = vec![run_before(&self.get_sql_vertex_id(con, DIFF_TYPE_DELETE), &id)];
        let target_columns = get_target_columns(&con.key_columns, &self.new_schema_columns_by_name).map_err(|e| e.wrap("getting target columns"))?;
        let on_valid_not_null_pre_existing_column =
            target_columns.len() == 1 && !self.added_columns_by_name.contains_key(&target_columns[0].name) && is_valid_not_null_cc(con);
        if on_valid_not_null_pre_existing_column {
            // Add a NOT NULL check constraint on an existing column before the column alter.
            deps.push(run_before(&id, &build_column_vertex_id(&target_columns[0].name, DIFF_TYPE_ADD_ALTER)));
        } else {
            for tc in &target_columns {
                deps.push(run_after(&id, &build_column_vertex_id(&tc.name, DIFF_TYPE_ADD_ALTER)));
            }
        }
        Ok(deps)
    }

    fn get_delete_dependencies(&self, con: &CheckConstraint) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(con, DIFF_TYPE_DELETE);
        let mut deps = Vec::new();
        let target_columns = get_target_columns(&con.key_columns, &self.old_schema_columns_by_name).map_err(|e| e.wrap("getting target columns"))?;
        // A NOT NULL check constraint goes after the column is altered (any
        // SET NULL stays backed by it), or before the column is deleted.
        // Other check constraints may rely on the column type: they go before
        // any column alter.
        if is_valid_not_null_cc(con) {
            let tc = &target_columns[0];
            if self.deleted_columns_by_name.contains_key(&tc.name) {
                deps.push(run_before(&id, &build_column_vertex_id(&tc.name, DIFF_TYPE_DELETE)));
            } else {
                deps.push(run_after(&id, &build_column_vertex_id(&tc.name, DIFF_TYPE_ADD_ALTER)));
            }
        } else {
            for tc in &target_columns {
                deps.push(run_before(&id, &build_column_vertex_id(&tc.name, DIFF_TYPE_ADD_ALTER)));
                // Only chain through the column delete if the column is deleted
                // (pg-schema-diff issue 84).
                if self.deleted_columns_by_name.contains_key(&tc.name) {
                    deps.push(run_before(&id, &build_column_vertex_id(&tc.name, DIFF_TYPE_DELETE)));
                }
            }
        }
        Ok(deps)
    }
}

fn get_target_columns<'a>(names: &[String], columns_by_name: &'a HashMap<String, Column>) -> Res<Vec<&'a Column>> {
    names.iter().map(|n| columns_by_name.get(n).ok_or_else(|| err(format!("could not find column with name {n}")))).collect()
}

// ---------------------------------------------------------------------------
// Foreign keys

pub struct ForeignKeyConstraintSqlVertexGenerator {
    new_schema_tables_by_name: HashMap<String, Table>,
    // Forces the constraint to be dropped before the index it depends on.
    index_in_old_schema_by_table_name: HashMap<String, Vec<Index>>,
    // Same, for adds.
    indexes_in_new_schema_by_table_name: HashMap<String, Vec<Index>>,
}

fn build_indexes_by_table_name_map(indexes: &[Index]) -> HashMap<String, Vec<Index>> {
    let mut out: HashMap<String, Vec<Index>> = HashMap::new();
    for idx in indexes {
        out.entry(idx.owning_rel_name.get_name()).or_default().push(idx.clone());
    }
    out
}

impl ForeignKeyConstraintSqlVertexGenerator {
    // Partitioned indexes (and so their children maps) are refused when the schema is read.
    pub fn new(old: &Schema, new: &Schema, _table_diffs: &ListDiff<Table, TableDiff>) -> Self {
        ForeignKeyConstraintSqlVertexGenerator {
            new_schema_tables_by_name: by_name(&new.tables),
            index_in_old_schema_by_table_name: build_indexes_by_table_name_map(&old.indexes),
            indexes_in_new_schema_by_table_name: build_indexes_by_table_name_map(&new.indexes),
        }
    }
}

impl LegacySqlVertexGenerator<ForeignKeyConstraint, OldAndNew<ForeignKeyConstraint>> for ForeignKeyConstraintSqlVertexGenerator {
    fn add_stmts(&mut self, con: &ForeignKeyConstraint) -> Res<Vec<Statement>> {
        if con.is_valid {
            if !self.new_schema_tables_by_name.contains_key(&con.owning_table.get_name()) {
                return Err(err(format!("could not find table with name {}", con.owning_table.get_name())));
            }
            // The table is never partitioned: add NOT VALID, then validate,
            // so no SHARE ROW EXCLUSIVE lock is held while validating.
            return Ok(vec![
                stmt(format!("{} {} NOT VALID", add_constraint_prefix(&con.owning_table, &con.escaped_name), con.constraint_def), vec![]),
                validate_constraint_statement(&con.owning_table, &con.escaped_name),
            ]);
        }
        Ok(vec![stmt(format!("{} {}", add_constraint_prefix(&con.owning_table, &con.escaped_name), con.constraint_def), vec![])])
    }

    fn delete_stmts(&mut self, con: &ForeignKeyConstraint) -> Res<Vec<Statement>> {
        // Always dropped, even with its table (circular FKs between dropped tables).
        Ok(vec![stmt(drop_constraint_ddl(&con.owning_table, &con.escaped_name), vec![])])
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<ForeignKeyConstraint>) -> Res<Vec<Statement>> {
        let mut stmts = Vec::new();
        let mut old = diff.old.clone();
        if !old.is_valid && diff.new.is_valid {
            old.is_valid = true;
            let Some(def) = old.constraint_def.strip_suffix(" NOT VALID") else {
                return Err(err(format!("expected the old constraint def to be suffixed with NOT VALID: {:?}", old.constraint_def)));
            };
            old.constraint_def = def.to_string();
            stmts.push(validate_constraint_statement(&diff.new.owning_table, &diff.new.escaped_name));
        }
        if old != diff.new {
            return Err(not_implemented(format!("altering foreign key constraint to resolve the following diff old={old:?} new={:?}", diff.new)));
        }
        Ok(stmts)
    }

    fn get_sql_vertex_id(&self, con: &ForeignKeyConstraint, diff_type: &str) -> String {
        build_schema_obj_vertex_id("fkconstraint", &con.get_name(), diff_type)
    }

    fn get_add_alter_dependencies(&self, con: &ForeignKeyConstraint, _: Option<&ForeignKeyConstraint>) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(con, DIFF_TYPE_ADD_ALTER);
        let mut deps = vec![
            run_after(&id, &self.get_sql_vertex_id(con, DIFF_TYPE_DELETE)),
            run_after(&id, &build_table_vertex_id(&con.owning_table, DIFF_TYPE_ADD_ALTER)),
            run_after(&id, &build_table_vertex_id(&con.foreign_table, DIFF_TYPE_ADD_ALTER)),
        ];
        // After every index of the referenced table is built.
        for i in self.indexes_in_new_schema_by_table_name.get(&con.foreign_table.get_name()).into_iter().flatten() {
            deps.push(run_after(&id, &build_index_vertex_id(&i.get_schema_qualified_name(), DIFF_TYPE_ADD_ALTER)));
        }
        Ok(deps)
    }

    fn get_delete_dependencies(&self, con: &ForeignKeyConstraint) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(con, DIFF_TYPE_DELETE);
        let mut deps = vec![
            run_before(&id, &build_table_vertex_id(&con.owning_table, DIFF_TYPE_DELETE)),
            run_before(&id, &build_table_vertex_id(&con.foreign_table, DIFF_TYPE_DELETE)),
        ];
        // Before any index of the referenced table is dropped.
        for i in self.index_in_old_schema_by_table_name.get(&con.foreign_table.get_name()).into_iter().flatten() {
            deps.push(run_before(&id, &build_index_vertex_id(&i.get_schema_qualified_name(), DIFF_TYPE_DELETE)));
        }
        Ok(deps)
    }
}

// ---------------------------------------------------------------------------
// Sequences

struct SequenceSqlVertexGenerator<'a> {
    deleted_tables_by_name: &'a HashMap<String, Table>,
    table_diffs_by_name: &'a HashMap<String, &'a TableDiff>,
}

impl LegacySqlVertexGenerator<Sequence, OldAndNew<Sequence>> for SequenceSqlVertexGenerator<'_> {
    fn add_stmts(&mut self, seq: &Sequence) -> Res<Vec<Statement>> {
        Ok(vec![build_add_alter_sequence_statement(seq, false)])
    }

    fn delete_stmts(&mut self, seq: &Sequence) -> Res<Vec<Statement>> {
        let mut hazards = vec![hazard(HAZARD_DELETES_DATA, "By deleting a sequence, its value will be permanently lost")];
        match &seq.owner {
            Some(owner) => {
                // Dropped with its table or column.
                let with_table = self.deleted_tables_by_name.contains_key(&owner.table_name.get_name());
                let with_column = self.table_diffs_by_name.get(&owner.table_name.get_name())
                    .is_some_and(|td| td.columns_diff.deletes.iter().any(|c| c.name == owner.column_name));
                if with_table || with_column {
                    return Ok(vec![]);
                }
            }
            None => hazards.push(hazard_sequence_cannot_track_dependencies()),
        }
        Ok(vec![stmt(format!("DROP SEQUENCE {}", seq.name.get_fq_escaped_name()), hazards)])
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<Sequence>) -> Res<Vec<Statement>> {
        let mut stmts = Vec::new();
        let mut old = diff.old.clone();
        let new = &diff.new;
        // Ownership changes: the sequence ownership generator.
        old.owner = new.owner.clone();
        if old.typ != new.typ || old.increment != new.increment || old.min_value != new.min_value || old.max_value != new.max_value
            || old.start_value != new.start_value || old.cache_size != new.cache_size || old.cycle != new.cycle {
            stmts.push(build_add_alter_sequence_statement(new, true));
            old.typ = new.typ.clone();
            old.increment = new.increment;
            old.min_value = new.min_value;
            old.max_value = new.max_value;
            old.start_value = new.start_value;
            old.cache_size = new.cache_size;
            old.cycle = new.cycle;
        }
        if old != *new {
            return Err(not_implemented(format!("altering sequence to resolve the following diff old={old:?} new={new:?}")));
        }
        Ok(stmts)
    }

    fn get_sql_vertex_id(&self, seq: &Sequence, diff_type: &str) -> String {
        build_sequence_vertex_id(&seq.name, diff_type)
    }

    fn get_add_alter_dependencies(&self, new: &Sequence, _: Option<&Sequence>) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(new, DIFF_TYPE_ADD_ALTER);
        let mut deps = vec![run_after(&id, &self.get_sql_vertex_id(new, DIFF_TYPE_DELETE))];
        if let Some(owner) = &new.owner {
            // Before the table that owns it is added/altered.
            deps.push(run_before(&id, &build_table_vertex_id(&owner.table_name, DIFF_TYPE_ADD_ALTER)));
        }
        Ok(deps)
    }

    fn get_delete_dependencies(&self, seq: &Sequence) -> Res<Vec<Dependency>> {
        let mut deps = Vec::new();
        if let Some(owner) = &seq.owner {
            deps.push(run_after(&self.get_sql_vertex_id(seq, DIFF_TYPE_DELETE), &build_table_vertex_id(&owner.table_name, DIFF_TYPE_DELETE)));
        }
        Ok(deps)
    }
}

fn build_add_alter_sequence_statement(seq: &Sequence, is_alter: bool) -> Statement {
    let action = if is_alter { "ALTER" } else { "CREATE" };
    let cycle_modifier = if seq.cycle { "" } else { "NO " };
    let ddl = format!("{action} SEQUENCE {}\n\tAS {}\n\tINCREMENT BY {}\n\tMINVALUE {} MAXVALUE {}\n\tSTART WITH {} CACHE {} {cycle_modifier}CYCLE\n",
        seq.name.get_fq_escaped_name(), seq.typ, seq.increment, seq.min_value, seq.max_value, seq.start_value, seq.cache_size);
    let mut hazards = Vec::new();
    if !is_alter && seq.owner.is_none() {
        hazards.push(hazard_sequence_cannot_track_dependencies());
    }
    stmt(ddl, hazards)
}

fn build_sequence_vertex_id(name: &SchemaQualifiedName, diff_type: &str) -> String {
    build_schema_obj_vertex_id("sequence", &name.get_fq_escaped_name(), diff_type)
}

struct SequenceOwnershipSqlVertexGenerator;

impl LegacySqlVertexGenerator<Sequence, OldAndNew<Sequence>> for SequenceOwnershipSqlVertexGenerator {
    fn add_stmts(&mut self, seq: &Sequence) -> Res<Vec<Statement>> {
        // No owner is the default.
        if seq.owner.is_none() {
            return Ok(vec![]);
        }
        Ok(vec![build_alter_ownership_stmt(seq)])
    }

    fn delete_stmts(&mut self, _: &Sequence) -> Res<Vec<Statement>> {
        Ok(vec![])
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<Sequence>) -> Res<Vec<Statement>> {
        if diff.new.owner == diff.old.owner {
            return Ok(vec![]);
        }
        Ok(vec![build_alter_ownership_stmt(&diff.new)])
    }

    fn get_sql_vertex_id(&self, seq: &Sequence, diff_type: &str) -> String {
        build_schema_obj_vertex_id("sequence_ownership", &seq.name.get_fq_escaped_name(), diff_type)
    }

    fn get_add_alter_dependencies(&self, new: &Sequence, old: Option<&Sequence>) -> Res<Vec<Dependency>> {
        let old_owner = old.and_then(|o| o.owner.as_ref());
        if old_owner == new.owner.as_ref() {
            return Ok(vec![]);
        }
        let id = self.get_sql_vertex_id(new, DIFF_TYPE_ADD_ALTER);
        // After the sequence is added/altered.
        let mut deps = vec![run_after(&id, &build_sequence_vertex_id(&new.name, DIFF_TYPE_ADD_ALTER))];
        if let Some(o) = old_owner {
            // Before the old owner is deleted.
            deps.push(run_before(&id, &build_table_vertex_id(&o.table_name, DIFF_TYPE_DELETE)));
        }
        if let Some(n) = &new.owner {
            // After the new owner is created.
            deps.push(run_after(&id, &build_table_vertex_id(&n.table_name, DIFF_TYPE_ADD_ALTER)));
        }
        Ok(deps)
    }

    fn get_delete_dependencies(&self, _: &Sequence) -> Res<Vec<Dependency>> {
        Ok(vec![])
    }
}

fn build_alter_ownership_stmt(new: &Sequence) -> Statement {
    let owner = match &new.owner {
        Some(o) => fq_escaped_column_name(&o.table_name, &o.column_name),
        None => "NONE".to_string(),
    };
    stmt(format!("ALTER SEQUENCE {} OWNED BY {owner}", new.name.get_fq_escaped_name()), vec![])
}

// ---------------------------------------------------------------------------
// Extensions

fn extension_add(e: &Extension) -> Res<Vec<Statement>> {
    let mut s = format!("CREATE EXTENSION {} WITH SCHEMA {}", e.name.escaped_name, escape_identifier(&e.name.schema_name));
    if !e.version.is_empty() {
        s += &format!(" VERSION {}", escape_identifier(&e.version));
    }
    Ok(vec![stmt(s, vec![])])
}

fn extension_delete(e: &Extension) -> Res<Vec<Statement>> {
    Ok(vec![stmt(format!("DROP EXTENSION {}", e.name.escaped_name), vec![hazard_extension_dropped_cannot_track_dependencies()])])
}

fn extension_alter(d: &OldAndNew<Extension>) -> Res<Vec<Statement>> {
    if d.new.version == d.old.version {
        return Ok(vec![]);
    }
    if d.new.version.is_empty() {
        // An implicit upgrade to the latest version.
        return Ok(vec![stmt(format!("ALTER EXTENSION {} UPDATE", d.new.name.escaped_name), vec![hazard_extension_altered_version_upgraded()])]);
    }
    Ok(vec![stmt(format!("ALTER EXTENSION {} UPDATE TO {}", d.new.name.escaped_name, escape_identifier(&d.new.version)),
        vec![hazard_extension_altered_version_upgraded()])])
}

// ---------------------------------------------------------------------------
// Functions

struct FunctionSqlVertexGenerator;

fn can_function_dependencies_be_tracked(f: &Function) -> bool {
    f.language == "sql"
}

impl LegacySqlVertexGenerator<Function, OldAndNew<Function>> for FunctionSqlVertexGenerator {
    fn add_stmts(&mut self, f: &Function) -> Res<Vec<Statement>> {
        let mut hazards = Vec::new();
        if !can_function_dependencies_be_tracked(f) {
            hazards.push(hazard(HAZARD_HAS_UNTRACKABLE_DEPENDENCIES, "Dependencies, i.e. other functions used in the function body, of non-sql functions cannot be tracked. As a result, we cannot guarantee that function dependencies are ordered properly relative to this statement. For adds, this means you need to ensure that all functions this function depends on are created/altered before this statement."));
        }
        Ok(vec![stmt(f.function_def.clone(), hazards)])
    }

    fn delete_stmts(&mut self, f: &Function) -> Res<Vec<Statement>> {
        let mut hazards = Vec::new();
        if !can_function_dependencies_be_tracked(f) {
            hazards.push(hazard(HAZARD_HAS_UNTRACKABLE_DEPENDENCIES, "Dependencies, i.e. other functions used in the function body, of non-sql functions cannot be tracked. As a result, we cannot guarantee that function dependencies are ordered properly relative to this statement. For drops, this means you need to ensure that all functions this function depends on are dropped after this statement."));
        }
        Ok(vec![stmt(format!("DROP FUNCTION {}", f.name.get_fq_escaped_name()), hazards)])
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<Function>) -> Res<Vec<Statement>> {
        if diff.old == diff.new {
            return Ok(vec![]);
        }
        self.add_stmts(&diff.new)
    }

    fn get_sql_vertex_id(&self, f: &Function, diff_type: &str) -> String {
        build_function_vertex_id(&f.name, diff_type)
    }

    fn get_add_alter_dependencies(&self, new: &Function, old: Option<&Function>) -> Res<Vec<Dependency>> {
        // CREATE OR REPLACE: a function is never added and dropped in the
        // same migration, so no dependency on its delete vertex.
        let id = self.get_sql_vertex_id(new, DIFF_TYPE_ADD_ALTER);
        let mut deps: Vec<Dependency> = new.depends_on_functions.iter().map(|d| run_after(&id, &build_function_vertex_id(d, DIFF_TYPE_ADD_ALTER))).collect();
        if let Some(old) = old {
            // Functions the old version called are deleted after the alter.
            deps.extend(old.depends_on_functions.iter().map(|d| run_before(&id, &build_function_vertex_id(d, DIFF_TYPE_DELETE))));
        }
        Ok(deps)
    }

    fn get_delete_dependencies(&self, f: &Function) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(f, DIFF_TYPE_DELETE);
        Ok(f.depends_on_functions.iter().map(|d| run_before(&id, &build_function_vertex_id(d, DIFF_TYPE_DELETE))).collect())
    }
}

fn build_function_vertex_id(name: &SchemaQualifiedName, diff_type: &str) -> String {
    build_schema_obj_vertex_id("function", &name.get_fq_escaped_name(), diff_type)
}

// ---------------------------------------------------------------------------
// Triggers

struct TriggerSqlVertexGenerator;

static TRIGGER_TO_OR_REPLACE_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new("^(CREATE )(.*)$").unwrap());

fn trigger_add_statements(t: &Trigger) -> Vec<Statement> {
    vec![stmt(t.get_trigger_def_stmt.clone(), vec![])]
}

fn trigger_delete_statements(t: &Trigger) -> Vec<Statement> {
    vec![stmt(format!("DROP TRIGGER {} ON {}", t.escaped_name, t.owning_table.get_fq_escaped_name()), vec![])]
}

impl LegacySqlVertexGenerator<Trigger, OldAndNew<Trigger>> for TriggerSqlVertexGenerator {
    fn add_stmts(&mut self, t: &Trigger) -> Res<Vec<Statement>> {
        Ok(trigger_add_statements(t))
    }

    fn delete_stmts(&mut self, t: &Trigger) -> Res<Vec<Statement>> {
        Ok(trigger_delete_statements(t))
    }

    fn alter_stmts(&mut self, diff: &OldAndNew<Trigger>) -> Res<Vec<Statement>> {
        if diff.old == diff.new {
            return Ok(vec![]);
        }
        if diff.old.is_constraint || diff.new.is_constraint {
            // Constraint triggers do not support CREATE OR REPLACE.
            let mut stmts = trigger_delete_statements(&diff.old);
            stmts.extend(trigger_add_statements(&diff.new));
            return Ok(stmts);
        }
        let def = &diff.new.get_trigger_def_stmt;
        if !TRIGGER_TO_OR_REPLACE_REGEX.is_match(def) {
            return Err(err(format!("modifying get trigger def statement to create or replace: {def} follows an unexpected structure")));
        }
        Ok(vec![stmt(TRIGGER_TO_OR_REPLACE_REGEX.replace_all(def, "${1}OR REPLACE ${2}").into_owned(), vec![])])
    }

    fn get_sql_vertex_id(&self, t: &Trigger, diff_type: &str) -> String {
        build_schema_obj_vertex_id("trigger", &t.get_name(), diff_type)
    }

    fn get_add_alter_dependencies(&self, new: &Trigger, old: Option<&Trigger>) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(new, DIFF_TYPE_ADD_ALTER);
        let mut deps = vec![
            run_after(&id, &build_function_vertex_id(&new.function, DIFF_TYPE_ADD_ALTER)),
            run_after(&id, &build_table_vertex_id(&new.owning_table, DIFF_TYPE_ADD_ALTER)),
        ];
        if let Some(old) = old {
            // A function the old version called is deleted after the alter.
            deps.push(run_before(&id, &build_function_vertex_id(&old.function, DIFF_TYPE_DELETE)));
        }
        Ok(deps)
    }

    fn get_delete_dependencies(&self, t: &Trigger) -> Res<Vec<Dependency>> {
        let id = self.get_sql_vertex_id(t, DIFF_TYPE_DELETE);
        Ok(vec![
            run_before(&id, &build_function_vertex_id(&t.function, DIFF_TYPE_DELETE)),
            run_before(&id, &build_table_vertex_id(&t.owning_table, DIFF_TYPE_DELETE)),
        ])
    }
}

// ---------------------------------------------------------------------------
// Views

struct ViewSqlGenerator;

impl SqlVertexGenerator<View, OldAndNew<View>> for ViewSqlGenerator {
    fn add(&mut self, v: &View) -> Res<PartialSqlGraph> {
        let mut sb = format!("CREATE VIEW {}", v.name.get_fq_escaped_name());
        if !v.options.is_empty() {
            let kvs: Vec<String> = v.options.iter().map(|(k, v)| format!("{k}={v}")).collect(); // sorted
            sb += &format!(" WITH ({})", kvs.join(", "));
        }
        sb += " AS\n";
        sb += &v.view_definition;

        // pg-schema-diff gives the add vertex a table id.
        let add_vertex_id = build_table_vertex_id(&v.name, DIFF_TYPE_ADD_ALTER);
        // After the view is dropped (if recreated) and after the tables it uses.
        let mut deps = vec![run_after(&add_vertex_id, &build_view_vertex_id(&v.name, DIFF_TYPE_DELETE))];
        for t in &v.table_dependencies {
            deps.push(run_after(&add_vertex_id, &build_table_vertex_id(&t.name, DIFF_TYPE_DELETE)));
            deps.push(run_after(&add_vertex_id, &build_table_vertex_id(&t.name, DIFF_TYPE_ADD_ALTER)));
        }
        Ok(PartialSqlGraph {
            vertices: vec![SqlVertex { id: add_vertex_id, priority: PRIORITY_SOONER, statements: vec![stmt(sb, vec![])] }],
            dependencies: deps,
        })
    }

    fn delete(&mut self, v: &View) -> Res<PartialSqlGraph> {
        let id = build_view_vertex_id(&v.name, DIFF_TYPE_DELETE);
        // Before the tables it uses are deleted or added/altered.
        let mut deps = Vec::new();
        for t in &v.table_dependencies {
            deps.push(run_before(&id, &build_table_vertex_id(&t.name, DIFF_TYPE_DELETE)));
            deps.push(run_before(&id, &build_table_vertex_id(&t.name, DIFF_TYPE_ADD_ALTER)));
        }
        Ok(PartialSqlGraph {
            vertices: vec![SqlVertex { id, priority: PRIORITY_LATER, statements: vec![stmt(format!("DROP VIEW {}", v.name.get_fq_escaped_name()), vec![])] }],
            dependencies: deps,
        })
    }

    fn alter(&mut self, d: &OldAndNew<View>) -> Res<PartialSqlGraph> {
        view_alter(d)
    }
}

/// Views are never altered in place: any change means recreate.
pub fn view_alter(d: &OldAndNew<View>) -> Res<PartialSqlGraph> {
    if d.old != d.new {
        return Err(Error { msg: "not implemented".into(), not_implemented: true });
    }
    Ok(PartialSqlGraph::default())
}

fn build_view_vertex_id(name: &SchemaQualifiedName, diff_type: &str) -> String {
    build_schema_obj_vertex_id("view", &name.get_fq_escaped_name(), diff_type)
}

// ---------------------------------------------------------------------------
// Helpers

fn add_constraint_prefix(table: &SchemaQualifiedName, escaped_constraint_name: &str) -> String {
    format!("{} ADD CONSTRAINT {escaped_constraint_name}", alter_table_prefix(table))
}

fn drop_constraint_ddl(table: &SchemaQualifiedName, escaped_constraint_name: &str) -> String {
    format!("{} DROP CONSTRAINT {escaped_constraint_name}", alter_table_prefix(table))
}

fn validate_constraint_statement(table: &SchemaQualifiedName, escaped_constraint_name: &str) -> Statement {
    stmt(format!("{} VALIDATE CONSTRAINT {escaped_constraint_name}", alter_table_prefix(table)), vec![])
}

fn alter_table_prefix(table: &SchemaQualifiedName) -> String {
    format!("ALTER TABLE {}", table.get_fq_escaped_name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_is_22_identifier_chars() {
        let u = random_uuid();
        assert_eq!(u.len(), 22);
        assert!(u.chars().all(|c| c.is_ascii_alphanumeric() || c == '$' || c == '_'), "{u}");
    }

    #[test]
    fn not_null_cc() {
        let cc = |e: &str| CheckConstraint { name: "c".into(), key_columns: vec!["a".into()], expression: e.into(), is_valid: true, is_inheritable: true, depends_on_functions: vec![] };
        assert!(is_valid_not_null_cc(&cc("(a IS NOT NULL)")));
        assert!(is_valid_not_null_cc(&cc("\"a b\" IS NOT NULL")));
        assert!(!is_valid_not_null_cc(&cc("(a > 0)")));
    }
}
