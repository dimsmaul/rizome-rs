//! Integration tests on real Postgres (Docker). Run with:
//!   cargo test -- --ignored
//! They use the scratch containers rizome-scratch-<major> (images
//! rizome-scratch:14 and :18) and leave them running; `docker rm -f` them, or
//! later `rizome scratch stop`.

use rizome::fsys::DirFs;
use rizome::postgres::{self, Analysis, Scratch};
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

fn acme() -> rizome::model::Schema {
    postgres::parse_dir(&DirFs::new(root().join("testdata/acme-db")), "schema").unwrap()
}

async fn scratch(major: i32) -> Scratch {
    postgres::start_scratch("", major).await.unwrap()
}

async fn analyze(s: &Scratch, src: &rizome::model::Schema) -> Analysis {
    let db = s.create().await.unwrap();
    let a = postgres::analyze(&db, src).await;
    db.drop_db().await;
    match a {
        Ok(a) => a,
        Err(errs) => panic!("{}", rizome::model::errors_string(&errs)),
    }
}

fn describe(a: &Analysis) -> String {
    let mut b = String::new();
    for id in &a.order {
        let h = &a.hashes[id];
        b += &format!("{id} full={} iface={}\n", h.full, h.iface);
        for u in a.catalog.graph.uses(id) {
            b += &format!("    uses {u}\n");
        }
    }
    for w in &a.warnings {
        b += &format!("warning {w}\n");
    }
    b
}

/// GR-4/GR-5 parity: hashes and edges equal the Go implementation's golden files.
#[tokio::test]
#[ignore]
async fn acme_hashes_match_go() {
    for major in majors() {
        let s = scratch(major).await;
        let got = describe(&analyze(&s, &acme()).await);
        let want = std::fs::read_to_string(root().join(format!("testdata/golden/acme-graph-pg{major}.txt"))).unwrap();
        if got != want {
            let out = std::env::temp_dir().join(format!("rizome-acme-graph-pg{major}.txt"));
            std::fs::write(&out, &got).unwrap();
            panic!("pg{major}: graph differs from Go golden; got written to {}", out.display());
        }
        let again = describe(&analyze(&s, &acme()).await);
        assert_eq!(again, got, "pg{major}: second analysis differs (determinism)");
    }
}

/// Rendering the analysed catalog equals the Go golden render.
#[tokio::test]
#[ignore]
async fn acme_render_matches_go() {
    let s = scratch(18).await;
    let src = acme();
    let a = analyze(&s, &src).await;
    let ann = |id: &str| src.nodes.get(id).cloned();
    let got = postgres::script(&a.catalog.render(&a.order, None, Some(&ann)));
    let want = std::fs::read_to_string(root().join("testdata/golden/acme-render-pg18.sql")).unwrap();
    assert_eq!(got, want);
}
