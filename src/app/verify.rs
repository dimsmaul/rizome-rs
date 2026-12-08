//! rizome verify (CI).

use super::*;
use crate::postgres::FunctionIssue;
use crate::profile::{Profile, Resolution};

pub const CODE_FUNCTION_ERROR: &str = "FUNCTION_ERROR";
pub const CODE_REVISION_NOT_BUMPED: &str = "PROFILE_REVISION_NOT_BUMPED";
pub const CODE_REVISION_CONFLICT: &str = "PROFILE_REVISION_CONFLICT";

#[derive(Clone, Debug, Serialize)]
pub struct VerifyResult {
    pub check: CheckResult,
    #[serde(rename = "function_issues", skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<FunctionIssue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Resolution>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Errors,
}

impl Project {
    /// Everything CI needs: changesets match schema/, bases match the ref,
    /// the plan validates on scratch, plpgsql_check passes, every profile
    /// resolves and profile revisions were bumped.
    pub async fn verify(&self, reference: &str) -> Result<VerifyResult, Errors> {
        let chk = self.check(&CheckOptions { reference: reference.into(), no_plan: false }).await?;
        let mut errors = chk.errors.clone();
        let b = self.load_branch(reference).await?;
        let functions = self.check_functions(&b.cur).await?;
        for is in functions.iter().filter(|is| is.level == "error") {
            let pos = b.pos(&is.node);
            errors.push(model::Error::new(CODE_FUNCTION_ERROR, &is.node, pos.clone(),
                format!("plpgsql_check line {}: {}", is.line, is.message), format!("fix the function body in {pos}")));
        }
        let mut profiles = Vec::new();
        for name in b.cur.profiles.keys() {
            match profile::resolve(name, &b.cur.profiles, &b.cur.tree) {
                Ok((res, perrs)) => {
                    errors.extend(perrs);
                    profiles.push(res);
                }
                Err(perrs) => errors.extend(perrs),
            }
        }
        errors.extend(revision_errors(&b));
        Ok(VerifyResult { check: chk, functions, profiles, errors })
    }

    /// Builds the tree on scratch and runs plpgsql_check (FN-4).
    pub async fn check_functions(&self, l: &Loaded) -> Result<Vec<FunctionIssue>, Errors> {
        self.function_issues(l, None).await
    }
}

/// PF-3: an edited profile bumps its revision, and an edit based on an older
/// revision than the ref's is blocked.
fn revision_errors(b: &Branch) -> Errors {
    let mut errs = Errors::new();
    for (name, cur) in &b.cur.profiles {
        let Some(base) = b.base.profiles.get(name) else { continue };
        if same_selection(cur, base) {
            continue;
        }
        let pos = Pos { file: cur.file.clone(), line: 0 };
        if cur.revision <= base.revision {
            errs.push(model::Error::new(CODE_REVISION_NOT_BUMPED, "", pos.clone(),
                format!("profile {name} changed but its revision is still {}", cur.revision),
                format!("set revision = {} in {}", base.revision + 1, cur.file)));
        }
        if let Some(th) = b.theirs().profiles.get(name) {
            if th.revision != base.revision && !same_selection(th, cur) {
                errs.push(model::Error::new(CODE_REVISION_CONFLICT, "", pos,
                    format!("profile {name} was saved at revision {} on {} while this branch edits revision {}", th.revision, b.reference, base.revision),
                    format!("git rebase {}, merge the selections, set revision = {}", b.reference, th.revision + 1)));
            }
        }
    }
    errs
}

fn same_selection(a: &Profile, b: &Profile) -> bool {
    (&a.extends, &a.features, &a.nodes, &a.exclude, &a.description) == (&b.extends, &b.features, &b.nodes, &b.exclude, &b.description)
}

use crate::model::Pos;
