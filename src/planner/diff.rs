//! Port of pg-schema-diff pkg/diff/diff.go, transform_diff.go and the diff
//! building half of sql_generator.go: which objects are added, deleted,
//! altered or recreated between two schemas.

use super::graph::LegacySqlVertexGenerator;
use super::schema::{CheckConstraint, Column, Extension, ForeignKeyConstraint, Function, Index, NamedSchema, Object, Schema, Sequence, Table, Trigger, View};
use super::sql_generator::{view_alter, ForeignKeyConstraintSqlVertexGenerator};
use super::{err, Res};
use std::collections::HashMap;

pub trait Diff<S> {
    fn old(&self) -> &S;
    fn new(&self) -> &S;
}

#[derive(Clone, Debug)]
pub struct OldAndNew<S> {
    pub old: S,
    pub new: S,
}

impl<S> Diff<S> for OldAndNew<S> {
    fn old(&self) -> &S {
        &self.old
    }
    fn new(&self) -> &S {
        &self.new
    }
}

#[derive(Clone, Debug)]
pub struct ColumnDiff {
    pub old: Column,
    pub new: Column,
    pub old_ordering: usize,
    pub new_ordering: usize,
}

impl Diff<Column> for ColumnDiff {
    fn old(&self) -> &Column {
        &self.old
    }
    fn new(&self) -> &Column {
        &self.new
    }
}

#[derive(Clone, Debug)]
pub struct TableDiff {
    pub old: Table,
    pub new: Table,
    pub columns_diff: ListDiff<Column, ColumnDiff>,
    pub check_constraint_diff: ListDiff<CheckConstraint, OldAndNew<CheckConstraint>>,
}

impl Diff<Table> for TableDiff {
    fn old(&self) -> &Table {
        &self.old
    }
    fn new(&self) -> &Table {
        &self.new
    }
}

/// The differences between two lists.
#[derive(Clone, Debug)]
pub struct ListDiff<S, D> {
    pub adds: Vec<S>,
    pub deletes: Vec<S>,
    // The diffs of objects that persisted between the two schemas.
    pub alters: Vec<D>,
}

/// Statements of a list diff grouped by effect.
pub struct SqlGroupedByEffect {
    pub adds: Vec<super::Statement>,
    pub deletes: Vec<super::Statement>,
    // Alters might contain adds and deletes.
    pub alters: Vec<super::Statement>,
}

pub struct SchemaDiff {
    pub old: Schema,
    pub new: Schema,
    pub named_schema_diffs: ListDiff<NamedSchema, OldAndNew<NamedSchema>>,
    pub extension_diffs: ListDiff<Extension, OldAndNew<Extension>>,
    pub table_diffs: ListDiff<Table, TableDiff>,
    pub index_diffs: ListDiff<Index, OldAndNew<Index>>,
    pub foreign_key_constraint_diffs: ListDiff<ForeignKeyConstraint, OldAndNew<ForeignKeyConstraint>>,
    pub sequence_diffs: ListDiff<Sequence, OldAndNew<Sequence>>,
    pub function_diffs: ListDiff<Function, OldAndNew<Function>>,
    pub trigger_diffs: ListDiff<Trigger, OldAndNew<Trigger>>,
    pub view_diffs: ListDiff<View, OldAndNew<View>>,
}

/// Diffs two lists by name. build returns None when the object must be
/// recreated (deleted, then added). Deletes come out sorted by name.
pub fn diff_lists<S: Object + Clone, D>(old: &[S], new: &[S], mut build: impl FnMut(&S, &S, usize, usize) -> Res<Option<D>>) -> Res<ListDiff<S, D>> {
    let mut name_to_old: HashMap<String, (usize, &S)> = HashMap::new();
    for (i, o) in old.iter().enumerate() {
        let name = o.get_name();
        if name_to_old.contains_key(&name) {
            return Err(err(format!("multiple objects have identifier {name}: duplicate identifier")));
        }
        name_to_old.insert(name, (i, o));
    }
    let mut out = ListDiff { adds: vec![], deletes: vec![], alters: vec![] };
    for (new_index, n) in new.iter().enumerate() {
        let name = n.get_name();
        let Some((old_index, o)) = name_to_old.remove(&name) else {
            out.adds.push(n.clone());
            continue;
        };
        match build(o, n, old_index, new_index).map_err(|e| e.wrap(format!("diffing for {name}")))? {
            None => {
                out.deletes.push(o.clone());
                out.adds.push(n.clone());
            }
            Some(d) => out.alters.push(d),
        }
    }
    out.deletes.extend(name_to_old.into_values().map(|(_, o)| o.clone()));
    out.deletes.sort_by_cached_key(|d| d.get_name());
    Ok(out)
}

fn old_and_new<S: Clone>(old: &S, new: &S) -> OldAndNew<S> {
    OldAndNew { old: old.clone(), new: new.clone() }
}

pub fn by_name<S: Object + Clone>(objs: &[S]) -> HashMap<String, S> {
    objs.iter().map(|o| (o.get_name(), o.clone())).collect()
}

pub fn build_schema_diff(old: Schema, new: Schema) -> Res<SchemaDiff> {
    // Normalize, so statements come out in a consistent order.
    let old = old.normalize();
    let new = new.normalize();

    let named_schema_diffs = diff_lists(&old.named_schemas, &new.named_schemas, |o, n, _, _| Ok(Some(old_and_new(o, n))))
        .map_err(|e| e.wrap("diffing schemas"))?;
    let extension_diffs = diff_lists(&old.extensions, &new.extensions, |o, n, _, _| Ok(Some(old_and_new(o, n))))
        .map_err(|e| e.wrap("diffing extensions"))?;
    let table_diffs = diff_lists(&old.tables, &new.tables, build_table_diff).map_err(|e| e.wrap("diffing tables"))?;

    let new_schema_tables_by_name = by_name(&new.tables);
    let added_tables_by_name = by_name(&table_diffs.adds);
    let deleted_tables_by_name = by_name(&table_diffs.deletes);
    let table_diffs_by_name: HashMap<String, &TableDiff> = table_diffs.alters.iter().map(|d| (d.new.get_name(), d)).collect();

    let index_diffs = diff_lists(&old.indexes, &new.indexes, |o, n, _, _| build_index_diff(&new_schema_tables_by_name, &added_tables_by_name, o, n))
        .map_err(|e| e.wrap("diffing indexes"))?;

    let mut fsg = ForeignKeyConstraintSqlVertexGenerator::new(&old, &new, &table_diffs);
    let foreign_key_constraint_diffs = diff_lists(&old.foreign_key_constraints, &new.foreign_key_constraints, |o, n, _, _| {
        build_foreign_key_constraint_diff(&mut fsg, &added_tables_by_name, o, n)
    }).map_err(|e| e.wrap("diffing foreign key constraints"))?;

    let sequence_diffs = diff_lists(&old.sequences, &new.sequences, |o, n, _, _| {
        if let Some(owner) = &n.owner {
            if o.owner.as_ref() == Some(owner) && added_tables_by_name.contains_key(&owner.table_name.get_name()) {
                // Recreate the sequence if the owning table is recreated: no
                // ownership change to NONE and back.
                return Ok(None);
            }
        }
        Ok(Some(old_and_new(o, n)))
    }).map_err(|e| e.wrap("diffing sequences"))?;

    let function_diffs = diff_lists(&old.functions, &new.functions, |o, n, _, _| Ok(Some(old_and_new(o, n))))
        .map_err(|e| e.wrap("diffing functions"))?;

    let trigger_diffs = diff_lists(&old.triggers, &new.triggers, |o, n, _, _| {
        if added_tables_by_name.contains_key(&n.owning_table.get_name()) {
            // A trigger must be recreated if its owning table is recreated.
            return Ok(None);
        }
        Ok(Some(old_and_new(o, n)))
    }).map_err(|e| e.wrap("diffing triggers"))?;

    let view_diffs = diff_lists(&old.views, &new.views, |o, n, _, _| build_view_diff(&deleted_tables_by_name, &table_diffs_by_name, o, n))
        .map_err(|e| e.wrap("diffing views"))?;

    Ok(SchemaDiff {
        old,
        new,
        named_schema_diffs,
        extension_diffs,
        table_diffs,
        index_diffs,
        foreign_key_constraint_diffs,
        sequence_diffs,
        function_diffs,
        trigger_diffs,
        view_diffs,
    })
}

// Partitioned tables are refused when the schema is read, so the partition
// checks of buildTableDiff never apply.
fn build_table_diff(old: &Table, new: &Table, _: usize, _: usize) -> Res<Option<TableDiff>> {
    let columns_diff = diff_lists(&old.columns, &new.columns, |o, n, oi, ni| {
        Ok(Some(ColumnDiff { old: o.clone(), new: n.clone(), old_ordering: oi, new_ordering: ni }))
    }).map_err(|e| e.wrap("diffing columns"))?;
    let check_constraint_diff = diff_lists(&old.check_constraints, &new.check_constraints, |o, n, _, _| {
        let recreate = o.expression != n.expression || (o.is_valid && !n.is_valid) || o.is_inheritable != n.is_inheritable;
        Ok(if recreate { None } else { Some(old_and_new(o, n)) })
    }).map_err(|e| e.wrap("diffing check cons"))?;
    Ok(Some(TableDiff { old: old.clone(), new: new.clone(), columns_diff, check_constraint_diff }))
}

// Indexes of partitions are refused when the schema is read, so the
// parent-index checks of buildIndexDiff never apply.
fn build_index_diff(new_tables: &HashMap<String, Table>, added_tables: &HashMap<String, Table>, old: &Index, new: &Index) -> Res<Option<OldAndNew<Index>>> {
    let mut updated_old = old.clone();
    if added_tables.contains_key(&new.owning_rel_name.get_name()) {
        // An index must be recreated if its owning table is recreated.
        return Ok(None);
    }
    is_index_on_partitioned_table(new_tables, new)?;
    // Attach the constraint using the existing index.
    if old.constraint.is_none() && new.constraint.is_some() {
        updated_old.constraint = new.constraint.clone();
    }
    if let (Some(oc), Some(nc)) = (&old.constraint, &new.constraint) {
        if oc.is_local && !nc.is_local {
            updated_old.constraint.as_mut().unwrap().is_local = nc.is_local;
        }
    }
    if updated_old != *new {
        return Ok(None);
    }
    Ok(Some(old_and_new(old, new)))
}

/// Whether the index's table is partitioned: never, since partitioned tables
/// are refused, but the table must exist in the new schema.
pub fn is_index_on_partitioned_table(new_tables: &HashMap<String, Table>, index: &Index) -> Res<bool> {
    if !new_tables.contains_key(&index.owning_rel_name.get_name()) {
        return Err(err(format!("could not find table in new schema with name {}", index.owning_rel_name.get_name())));
    }
    Ok(false)
}

fn build_foreign_key_constraint_diff(fsg: &mut ForeignKeyConstraintSqlVertexGenerator, added_tables: &HashMap<String, Table>,
    old: &ForeignKeyConstraint, new: &ForeignKeyConstraint) -> Res<Option<OldAndNew<ForeignKeyConstraint>>> {
    if added_tables.contains_key(&new.owning_table.get_name()) || added_tables.contains_key(&new.foreign_table.get_name()) {
        // Recreated with the owning or the referenced table.
        return Ok(None);
    }
    let d = old_and_new(old, new);
    if let Err(e) = fsg.alter_stmts(&d) {
        if e.not_implemented {
            // The diff cannot be reconciled by alter statements: recreate.
            return Ok(None);
        }
        return Err(e.wrap("generating foreign key alter statements"));
    }
    Ok(Some(d))
}

fn build_view_diff(deleted_tables: &HashMap<String, Table>, table_diffs: &HashMap<String, &TableDiff>, old: &View, new: &View) -> Res<Option<OldAndNew<View>>> {
    // Always recreate the view if a table or column it depends on is
    // deleted or recreated.
    for t in &old.table_dependencies {
        if deleted_tables.contains_key(&t.get_name()) {
            return Ok(None);
        }
        let Some(td) = table_diffs.get(&t.get_name()) else {
            let mut have: Vec<&String> = table_diffs.keys().collect();
            have.sort();
            return Err(err(format!("processing view table dependencies: expected a table diff to exist for {:?}. have=\n{have:?}", t.get_name())));
        };
        if t.columns.iter().any(|c| td.columns_diff.deletes.iter().any(|d| &d.name == c)) {
            return Ok(None);
        }
    }
    // Recreate if the view SQL generator cannot alter the view.
    let d = old_and_new(old, new);
    if let Err(e) = view_alter(&d) {
        if e.not_implemented {
            return Ok(None);
        }
        return Err(e.wrap("generating view alter statements"));
    }
    Ok(Some(d))
}

/// Ignores changes to column ordering (ignoreChangesToColOrder).
pub fn remove_changes_to_column_ordering(mut s: SchemaDiff) -> SchemaDiff {
    for td in &mut s.table_diffs.alters {
        for cd in &mut td.columns_diff.alters {
            cd.old_ordering = cd.new_ordering;
        }
    }
    s
}
