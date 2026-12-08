//! Planner integration tests on real Postgres (Docker), ports of
//! adapters/postgres/plan_test.go plus acme changeset reproductions. Run with:
//!   cargo test -- --ignored --test-threads=1

use rizome::fsys::DirFs;
use rizome::model::{errors_string, Schema};
use rizome::postgres::{self, Plan, Scratch, TempDB};
use std::collections::BTreeSet;
use std::path::Path;

fn majors() -> Vec<i32> {
    match std::env::var("RIZOME_TEST_PG") {
        Ok(v) => v.split(',').map(|s| s.trim().parse().unwrap()).collect(),
        Err(_) => vec![14, 18],
    }
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn acme() -> Schema {
    postgres::parse_dir(&DirFs::new(root().join("testdata/acme-db")), "schema").unwrap()
}

fn schema_of(src: &str) -> Schema {
    let (stmts, errs) = postgres::parse_file("a.sql", src);
    assert!(errs.is_empty(), "{}", errors_string(&errs));
    let mut s = Schema::default();
    for st in stmts {
        s.add(st).unwrap();
    }
    s
}

async fn built(s: &Scratch, sch: &Schema) -> TempDB {
    let db = s.create().await.unwrap();
    let errs = postgres::build(&db.db, sch).await;
    assert!(errs.is_empty(), "{}", errors_string(&errs));
    db
}

async fn plan(from: TempDB, to: TempDB, sch: &[&Schema], online: &BTreeSet<String>) -> Plan {
    let declared = |id: &str| sch.iter().any(|s| s.nodes.contains_key(id));
    let p = postgres::make_plan(&from, &to, Some(&declared), online).await;
    from.drop_db().await;
    to.drop_db().await;
    match p {
        Ok(p) => p,
        Err(errs) => panic!("{}", errors_string(&errs)),
    }
}

const ACCOUNT_TEXT: &str = "CREATE TABLE account (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  org text,
  email text
);
-- @rizome:online
CREATE INDEX account_org_email ON account (org, email);
CREATE VIEW account_view AS SELECT id, org, email FROM account;";

/// The PRD's running example: email text -> citext under a view and an
/// online index. The view is dropped and recreated in the transaction, the
/// index rebuilt CONCURRENTLY afterwards.
#[tokio::test]
#[ignore]
async fn plan_alter_with_dependents() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let before = schema_of(ACCOUNT_TEXT);
        let after = schema_of(&format!("CREATE EXTENSION citext;\n{}", ACCOUNT_TEXT.replacen("email text", "email citext", 1)));
        let online = BTreeSet::from(["index:public.account_org_email".to_string()]);
        let p = plan(built(&s, &before).await, built(&s, &after).await, &[&before, &after], &online).await;
        let hz: Vec<&str> = p.hazards.iter().map(|h| h.typ.as_str()).collect();
        let got = format!("{}-- cost: {}\n-- hazards: {}\n-- recreated: {}\n", p.sql(), p.cost, hz.join(", "), p.dropped.join(", "));
        let want = std::fs::read_to_string(root().join(format!("testdata/golden/plan-citext-pg{major}.txt"))).unwrap();
        assert_eq!(got, want, "pg{major}");
        assert!(p.steps.len() == 2 && p.steps[1].online && p.steps[1].statements[0].contains("CONCURRENTLY"), "want a transaction and an online step:\n{got}");
    }
}

#[tokio::test]
#[ignore]
async fn plan_no_change() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let sch = acme();
        let p = plan(built(&s, &sch).await, built(&s, &sch).await, &[&sch], &BTreeSet::new()).await;
        assert!(p.empty(), "pg{major}: plan for identical schemas:\n{}", p.sql());
    }
}

/// The nodes, plan, cost and hazards of a changeset file.
fn changeset(slug: &str) -> (BTreeSet<String>, String, String, String) {
    let text = std::fs::read_to_string(root().join(format!("testdata/acme-db/changes/{slug}.change"))).unwrap();
    let nodes = text.lines().filter_map(|l| l.trim().strip_prefix("node \"")).map(|l| l.split('"').next().unwrap().to_string()).collect();
    let field = |k: &str| text.lines().find_map(|l| l.trim().strip_prefix(k)).map(|v| v.trim_start().trim_start_matches("= ").to_string()).unwrap_or_default();
    let sql = text.split_once("plan = <<SQL\n").unwrap().1.split_once("\nSQL\n").unwrap().0.to_string() + "\n";
    (nodes, sql, field("cost "), field("hazards "))
}

fn hcl_hazards(p: &Plan) -> String {
    let hz: Vec<String> = p.hazards.iter().map(|h| format!("\"{}: {}\"", h.typ, h.message)).collect();
    format!("[{}]", hz.join(", "))
}

/// Reproduces a changeset recorded by the Go implementation (reference major 18):
/// to = acme, or acme pruned to the changeset (baseline); from = acme without the changeset's nodes.
async fn reproduce(slug: &str, baseline: bool) {
    let s = postgres::start_scratch("", 18).await.unwrap();
    let sch = acme();
    let online: BTreeSet<String> = sch.nodes.values().filter(|n| n.online).map(|n| n.id.clone()).collect();
    let (nodes, want_sql, want_cost, want_hazards) = changeset(slug);
    let declared = |id: &str| sch.nodes.contains_key(id);
    let (from, to) = if baseline {
        let to = built(&s, &sch).await;
        postgres::prune(&to.db, Some(&declared), &|id| nodes.contains(id)).await.unwrap();
        (s.create().await.unwrap(), to)
    } else {
        let from = built(&s, &sch).await;
        postgres::prune(&from.db, Some(&declared), &|id| !nodes.contains(id)).await.unwrap();
        (from, built(&s, &sch).await)
    };
    let p = plan(from, to, &[&sch], &online).await;
    assert_eq!(p.sql(), want_sql, "{slug}: plan");
    assert_eq!(format!("{:?}", p.cost), want_cost, "{slug}: cost");
    assert_eq!(hcl_hazards(&p), want_hazards, "{slug}: hazards");
}

#[tokio::test]
#[ignore]
async fn plan_init_baseline() {
    reproduce("init-baseline", true).await;
}

#[tokio::test]
#[ignore]
async fn plan_add_document_embeddings() {
    reproduce("add-document-embeddings", false).await;
}

#[tokio::test]
#[ignore]
async fn plan_add_email_audit() {
    reproduce("add-email-audit", false).await;
}
