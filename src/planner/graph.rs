//! Port of pg-schema-diff internal/graph, pkg/diff/sql_graph.go and
//! pkg/diff/sql_vertex_generator.go: SQL statements as vertices of a
//! dependency graph, sorted topologically with priorities.

use super::diff::{Diff, ListDiff};
use super::schema::Object;
use super::{err, Res, Statement};
use std::collections::{BTreeSet, HashMap};

pub const DIFF_TYPE_DELETE: &str = "DELETE";
pub const DIFF_TYPE_ADD_ALTER: &str = "ADDALTER";

/// Whether a statement should run sooner or later in the topological sort.
pub const PRIORITY_SOONER: i64 = 1; // most adds
pub const PRIORITY_UNSET: i64 = 0;
pub const PRIORITY_LATER: i64 = -1; // most deletes

/// The vertex id of a schema object node: "objType:objId:diffType".
pub fn build_schema_obj_vertex_id(obj_type: &str, id: &str, diff_type: &str) -> String {
    format!("{obj_type}:{id}:{diff_type}")
}

#[derive(Clone, Debug)]
pub struct SqlVertex {
    pub id: String,
    pub priority: i64,
    pub statements: Vec<Statement>,
}

impl SqlVertex {
    /// The priority (a direction) weighted by the number of statements.
    fn get_priority(&self) -> i64 {
        self.statements.len() as i64 * self.priority
    }
}

/// An edge: source must run before target.
#[derive(Clone, Debug)]
pub struct Dependency {
    pub source: String,
    pub target: String,
}

/// mustRun(base).before(id)
pub fn run_before(base: &str, id: &str) -> Dependency {
    Dependency { source: base.to_string(), target: id.to_string() }
}

/// mustRun(base).after(id)
pub fn run_after(base: &str, id: &str) -> Dependency {
    Dependency { source: id.to_string(), target: base.to_string() }
}

/// SQL statements and their dependencies; a dependency may point at a
/// vertex of another part.
#[derive(Clone, Debug, Default)]
pub struct PartialSqlGraph {
    pub vertices: Vec<SqlVertex>,
    pub dependencies: Vec<Dependency>,
}

impl PartialSqlGraph {
    pub fn statements(&self) -> Vec<Statement> {
        self.vertices.iter().flat_map(|v| v.statements.iter().cloned()).collect()
    }

    pub fn concat(&mut self, other: PartialSqlGraph) {
        self.vertices.extend(other.vertices);
        self.dependencies.extend(other.dependencies);
    }
}

/// A directed graph of SQL vertices.
pub struct SqlGraph {
    vertices: HashMap<String, SqlVertex>,
    edges: HashMap<String, BTreeSet<String>>,
}

impl SqlGraph {
    fn has_vertex(&self, id: &str) -> bool {
        self.vertices.contains_key(id)
    }

    // Overrides an existing vertex, keeping its edges.
    fn add_vertex(&mut self, v: SqlVertex) {
        self.edges.entry(v.id.clone()).or_default();
        self.vertices.insert(v.id.clone(), v);
    }

    fn add_edge(&mut self, source: &str, target: &str) -> Res<()> {
        if !self.has_vertex(source) {
            return Err(err(format!("source {source} does not exist")));
        }
        if !self.has_vertex(target) {
            return Err(err(format!("target {target} does not exist")));
        }
        self.edges.get_mut(source).unwrap().insert(target.to_string());
        Ok(())
    }

    /// A deterministic topological sort that greedily takes the source with
    /// the highest priority (ties: the lowest id).
    pub fn to_ordered_statements(&self) -> Res<Vec<Statement>> {
        let mut incoming: HashMap<&str, usize> = self.vertices.keys().map(|k| (k.as_str(), 0)).collect();
        for targets in self.edges.values() {
            for t in targets {
                *incoming.get_mut(t.as_str()).unwrap() += 1;
            }
        }
        let mut out = Vec::new();
        while !incoming.is_empty() {
            let mut sources: Vec<&str> = incoming.iter().filter(|(_, c)| **c == 0).map(|(k, _)| *k).collect();
            sources.sort();
            let mut best: Option<&str> = None;
            for s in sources {
                if best.is_none_or(|b| self.vertices[b].get_priority() < self.vertices[s].get_priority()) {
                    best = Some(s);
                }
            }
            let Some(best) = best else {
                let mut left: Vec<&str> = incoming.keys().copied().collect();
                left.sort();
                return Err(err(format!("topologically sorting graph: cycle detected among {left:?}")));
            };
            out.extend(self.vertices[best].statements.iter().cloned());
            for t in &self.edges[best] {
                *incoming.get_mut(t.as_str()).unwrap() -= 1;
            }
            incoming.remove(best);
        }
        Ok(out)
    }
}

pub fn graph_from_partials(parts: PartialSqlGraph) -> Res<SqlGraph> {
    let mut g = SqlGraph { vertices: HashMap::new(), edges: HashMap::new() };
    for mut v in parts.vertices {
        // The vertex may already exist: merge it.
        if let Some(old) = g.vertices.get(&v.id) {
            v = merge_vertices(old, v);
        }
        g.add_vertex(v);
    }
    for dep in parts.dependencies {
        // Missing vertices get a filler, so the graph stays correct.
        for id in [&dep.source, &dep.target] {
            if !g.has_vertex(id) {
                g.add_vertex(SqlVertex { id: id.clone(), priority: PRIORITY_UNSET, statements: vec![] });
            }
        }
        g.add_edge(&dep.source, &dep.target).map_err(|e| e.wrap(format!("adding edge from {} to {}", dep.source, dep.target)))?;
    }
    Ok(g)
}

fn merge_vertices(old: &SqlVertex, new: SqlVertex) -> SqlVertex {
    let mut priority = old.priority;
    if new.priority != PRIORITY_UNSET && (priority == PRIORITY_UNSET || new.priority > priority) {
        // If one is unset, use the other. If both are set, use the higher priority.
        priority = new.priority;
    }
    let mut statements = old.statements.clone();
    statements.extend(new.statements);
    SqlVertex { id: old.id.clone(), priority, statements }
}

/// Generates SQL vertices for a schema object and its diff.
pub trait SqlVertexGenerator<S, D> {
    fn add(&mut self, s: &S) -> Res<PartialSqlGraph>;
    fn delete(&mut self, s: &S) -> Res<PartialSqlGraph>;
    // Alter might produce add/delete statements.
    fn alter(&mut self, d: &D) -> Res<PartialSqlGraph>;
}

/// The "legacy" generator style: flat statements plus one vertex id and
/// the dependencies of the add/alter and delete vertices.
pub trait LegacySqlVertexGenerator<S, D> {
    fn add_stmts(&mut self, s: &S) -> Res<Vec<Statement>>;
    fn delete_stmts(&mut self, s: &S) -> Res<Vec<Statement>>;
    fn alter_stmts(&mut self, d: &D) -> Res<Vec<Statement>>;
    fn get_sql_vertex_id(&self, s: &S, diff_type: &str) -> String;
    // old is None for an add (Go's zero value).
    fn get_add_alter_dependencies(&self, new: &S, old: Option<&S>) -> Res<Vec<Dependency>>;
    fn get_delete_dependencies(&self, s: &S) -> Res<Vec<Dependency>>;
}

/// legacyToNewSqlVertexGenerator.
impl<S, D: Diff<S>, G: LegacySqlVertexGenerator<S, D>> SqlVertexGenerator<S, D> for G {
    fn add(&mut self, o: &S) -> Res<PartialSqlGraph> {
        let statements = self.add_stmts(o).map_err(|e| e.wrap("generating sql"))?;
        let deps = self.get_add_alter_dependencies(o, None).map_err(|e| e.wrap("getting dependencies"))?;
        Ok(PartialSqlGraph {
            vertices: vec![SqlVertex { id: self.get_sql_vertex_id(o, DIFF_TYPE_ADD_ALTER), priority: PRIORITY_SOONER, statements }],
            dependencies: deps,
        })
    }

    fn delete(&mut self, o: &S) -> Res<PartialSqlGraph> {
        let statements = self.delete_stmts(o).map_err(|e| e.wrap("generating sql"))?;
        let deps = self.get_delete_dependencies(o).map_err(|e| e.wrap("getting dependencies"))?;
        Ok(PartialSqlGraph {
            vertices: vec![SqlVertex { id: self.get_sql_vertex_id(o, DIFF_TYPE_DELETE), priority: PRIORITY_LATER, statements }],
            dependencies: deps,
        })
    }

    fn alter(&mut self, d: &D) -> Res<PartialSqlGraph> {
        let statements = self.alter_stmts(d).map_err(|e| e.wrap("generating sql"))?;
        let deps = self.get_add_alter_dependencies(d.new(), Some(d.old())).map_err(|e| e.wrap("getting dependencies"))?;
        Ok(PartialSqlGraph {
            vertices: vec![SqlVertex { id: self.get_sql_vertex_id(d.new(), DIFF_TYPE_ADD_ALTER), priority: PRIORITY_SOONER, statements }],
            dependencies: deps,
        })
    }
}

/// The partial graph of a list diff: adds, then deletes, then alters.
pub fn generate_partial_graph<S: Object, D: Diff<S>, G: SqlVertexGenerator<S, D>>(g: &mut G, ld: &ListDiff<S, D>) -> Res<PartialSqlGraph> {
    let mut out = PartialSqlGraph::default();
    for a in &ld.adds {
        out.concat(g.add(a).map_err(|e| e.wrap(format!("generating add statements for {}", a.get_name())))?);
    }
    for d in &ld.deletes {
        out.concat(g.delete(d).map_err(|e| e.wrap(format!("generating delete statements for {}", d.get_name())))?);
    }
    for a in &ld.alters {
        out.concat(g.alter(a).map_err(|e| e.wrap(format!("generating alter statements for {}", a.new().get_name())))?);
    }
    Ok(out)
}
