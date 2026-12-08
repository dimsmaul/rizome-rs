//! Profiles, versions and offline bundles.

use super::*;
use crate::graph;
use crate::model::Pos;
use crate::postgres::FunctionIssue;
use crate::profile::Resolution;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const CODE_DIRTY: &str = "UNCOMMITTED_SCHEMA";
pub const CODE_SIGNATURE: &str = "BAD_SIGNATURE";
pub const CODE_NO_KEY: &str = "SIGNING_KEY_MISSING";
pub const CODE_NO_VERSION: &str = "UNKNOWN_VERSION";
pub const CODE_VERIFY_FAIL: &str = "VERSION_NOT_VERIFIED";

fn hashes_of(t: &Tree) -> BTreeMap<String, String> {
    t.nodes.iter().map(|(id, n)| (id.clone(), n.hash.clone())).collect()
}

fn files_err(e: impl std::fmt::Display) -> Errors {
    fail(CODE_FILES, e.to_string(), "")
}

impl Project {
    /// Resolves one profile (or all) on the working tree (PF-4). Returns the
    /// resolutions and the problems found.
    pub async fn resolve(&self, names: &[String]) -> Result<(Vec<Resolution>, Errors), Errors> {
        let l = self.load(self.working_tree()).await?;
        let names: Vec<String> = if names.is_empty() { l.profiles.keys().cloned().collect() } else { names.to_vec() };
        let mut out = Vec::new();
        let mut problems = Errors::new();
        for n in &names {
            let (r, errs) = profile::resolve(n, &l.profiles, &l.tree)?;
            problems.extend(errs);
            out.push(r);
        }
        Ok((out, problems))
    }

    /// Tags a profile (VR-1, VR-2): resolve, build on scratch, plpgsql_check,
    /// then write the immutable version file.
    pub async fn create_version(&self, prof: &str, ver: &str) -> Result<Version, Errors> {
        let l = self.load(self.working_tree()).await?;
        let name = format!("{prof}/{ver}");
        if version::find(&l.versions, &name).is_some() {
            return Err(fail(CODE_EXISTS, format!("version {name} already exists; versions are immutable"), "pick the next version number"));
        }
        let mut v = Version {
            name: name.clone(), created: (self.now)().format("%Y-%m-%dT%H:%M:%S%:z").to_string(), created_by: self.author(),
            profile: prof.into(), ..Default::default()
        };
        if let Some(repo) = self.repo.as_ref().filter(|r| r.has_head()) {
            let head = repo.head().map_err(|e| fail(CODE_GIT, e, ""))?.to_string();
            let fs: Arc<dyn Fsys> = match self.at(&head) {
                Ok(s) => s.fs.unwrap(),
                Err(_) => Arc::new(DirFs::new(&self.dir)),
            };
            let committed = self.load(Source { name: "HEAD".into(), commit: head.clone(), fs: Some(fs) }).await?;
            if graph::snapshot(&hashes_of(&committed.tree)) != graph::snapshot(&hashes_of(&l.tree)) {
                return Err(fail(CODE_DIRTY, "schema/ has uncommitted changes; a version must be reproducible from its commit", "commit schema/ first"));
            }
            v.commit = head[..12].to_string();
            v.ref_ = repo.branch();
        }
        let (res, errs) = profile::resolve(prof, &l.profiles, &l.tree)?;
        if !errs.is_empty() {
            return Err(errs);
        }
        v.profile_revision = res.revision;
        for id in &res.shipped {
            let n = &l.tree.nodes[id];
            v.nodes.insert(id.clone(), n.hash.clone());
            v.requires.extend(n.requires.iter().map(|r| format!("{} | {}", r.sql, r.message)));
        }
        if v.nodes.is_empty() {
            return Err(fail(CODE_BAD_INPUT, format!("profile {prof} ships no nodes"), format!("rizome resolve {prof}")));
        }
        v.snapshot = graph::snapshot(&v.nodes);
        let ships = |id: &str| res.ships(id);
        let issues = self.function_issues(&l, Some(&ships)).await?;
        let errs: Errors = issues.iter().filter(|is| is.level == "error").map(|is| model::Error::new(CODE_VERIFY_FAIL, &is.node, Pos::default(),
            format!("plpgsql_check line {}: {}", is.line, is.message), "fix the function, then tag again")).collect();
        if !errs.is_empty() {
            return Err(errs);
        }
        v.verified = format!("{} nodes built on scratch DB · 0 function errors", v.nodes.len());
        if !l.tree.verified {
            v.verified += " · plpgsql_check unavailable";
        }
        let rel = format!("{}/{prof}/{ver}.version", self.cfg.project.versions_dir);
        let file = self.dir.join(&rel);
        std::fs::create_dir_all(file.parent().unwrap()).map_err(files_err)?;
        v.file = rel;
        std::fs::write(&file, version::format(&v, &format!("rizome version create {prof} {ver}"))).map_err(files_err)?;
        Ok(v)
    }

    /// Compares a..b; b may omit the profile ("p/1.0..1.1").
    pub async fn diff_versions(&self, spec: &str) -> Result<version::Delta, Errors> {
        let Some((a, b)) = spec.split_once("..") else {
            return Err(fail(CODE_BAD_INPUT, "want <profile>/<a>..<b>", "rizome diff clinic-basic/2.3.0..2.4.0"));
        };
        let mut b = b.to_string();
        if !b.contains('/') {
            if let Some((prof, _)) = version::split(a) {
                b = format!("{prof}/{b}");
            }
        }
        let l = self.load(self.working_tree()).await?;
        match (version::find(&l.versions, a), version::find(&l.versions, &b)) {
            (Some(va), Some(vb)) => Ok(version::diff(va, vb)),
            _ => Err(fail(CODE_NO_VERSION, format!("unknown version {a} or {b}"), "list them in versions/")),
        }
    }
}

/// Describes a bundle.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub snapshot: String,
    pub profile: String,
    pub profile_revision: i64,
    #[serde(default, rename = "ref", skip_serializing_if = "String::is_empty")]
    pub reference: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub commit: String,
    pub rizome_version: String,
    pub postgres: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upgrades_from: Vec<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>, // path -> sha256
    #[serde(default, deserialize_with = "crate::model::null_vec")]
    pub usage: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct BundleOptions {
    pub version: String,
    pub out: String, // directory for <profile>-<x.y.z>.bundle
    pub key: String, // ed25519 private key (PEM)
    pub rizome_version: String,
}

fn sha_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

impl Project {
    /// Packages a version for offline install (BD-1): the selected schema
    /// subset rendered as state files, the changesets touching it, the version
    /// file, a minimal rizome.hcl, a manifest and an ed25519 signature.
    pub async fn bundle(&self, o: &BundleOptions) -> Result<PathBuf, Errors> {
        let key = load_private_key(&o.key)?;
        let l = self.load(self.working_tree()).await?;
        let Some(v) = version::find(&l.versions, &o.version) else {
            return Err(fail(CODE_NO_VERSION, format!("unknown version {}", o.version), "rizome version create <profile> <x.y.z> first"));
        };
        let d = self.version_desired(v).await?;
        let keep = |id: &str| d.keeps(id);
        let db = self.build(self.cfg.major(), &d.loaded.schema, Some(&keep)).await?;
        let declared = |id: &str| d.loaded.schema.nodes.contains_key(id);
        let cat = postgres::read_catalog(&db.db, Some(&declared)).await;
        db.drop_db().await;
        let cat = cat.map_err(scratch_err)?;
        let order = cat.graph.order().map_err(|e| fail(CODE_BAD_INPUT, e.to_string(), ""))?;
        let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let ann = |id: &str| d.loaded.schema.nodes.get(id).cloned();
        for st in cat.render(&order, None, Some(&ann)) {
            files.entry(format!("schema/{}", st.file)).or_default().extend(format!("{};\n\n", st.sql).into_bytes());
        }
        for c in &d.loaded.changesets {
            if c.nodes.iter().any(|n| v.nodes.contains_key(&n.id)) {
                files.insert(format!("changes/{}.change", c.slug), changeset::format(c, &format!("rizome bundle {} (copy)", v.name)).into_bytes());
            }
        }
        files.insert(format!("versions/{}.version", v.name), version::format(v, "rizome version create (copy in bundle)").into_bytes());
        let flat = v.name.replace('/', "-");
        files.insert("rizome.hcl".into(), format!("# Bundle {}. Generated by rizome bundle; do not edit (signed).\n\nproject {:?} {{\n  postgres = {:?}\n}}\n",
            v.name, flat, self.cfg.project.postgres).into_bytes());
        let name = format!("{flat}.bundle");
        let m = Manifest {
            version: v.name.clone(), snapshot: v.snapshot.clone(), profile: v.profile.clone(), profile_revision: v.profile_revision,
            reference: v.ref_.clone(), commit: v.commit.clone(), rizome_version: o.rizome_version.clone(), postgres: self.cfg.project.postgres.clone(),
            upgrades_from: l.versions.iter().filter(|x| x.profile == v.profile && version::compare(&x.name, &v.name).is_lt()).map(|x| x.name.clone()).collect(),
            files: files.iter().map(|(f, b)| (f.clone(), sha_hex(b))).collect(),
            usage: vec![format!("rizome plan  --bundle {name} --pubkey rizome-signing.pub --db $CUSTOMER_DB"),
                format!("rizome apply --bundle {name} --pubkey rizome-signing.pub --db $CUSTOMER_DB")],
        };
        let mb = state::go_json_indent(&m).expect("manifest serializes").into_bytes();
        let sig = key.sign(&mb);
        let out = if o.out.is_empty() { self.dir.join("dist") } else { PathBuf::from(&o.out) };
        let dir = out.join(&name);
        match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(files_err(e)),
            _ => {}
        }
        files.insert("manifest.json".into(), mb);
        files.insert("SIGNATURE".into(), format!("{}\n", base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())).into_bytes());
        for (f, b) in &files {
            let fp = dir.join(f);
            std::fs::create_dir_all(fp.parent().unwrap()).map_err(files_err)?;
            std::fs::write(&fp, b).map_err(files_err)?;
        }
        Ok(dir)
    }

    /// Loads a bundle (this project is the bundle directory).
    pub(super) async fn bundle_desired(&self, o: &DesiredOptions) -> Result<Desired, Errors> {
        let m = verify_bundle(Path::new(&o.bundle), &o.pub_key)?;
        let src = Source { name: format!("bundle {}", m.version), commit: String::new(), fs: Some(Arc::new(DirFs::new(&o.bundle))) };
        let l = self.load(src).await?;
        let Some(v) = version::find(&l.versions, &m.version).cloned() else {
            return Err(fail(CODE_SIGNATURE, format!("bundle has no version file for {}", m.version), ""));
        };
        let d = Desired::new(format!("bundle {}", m.version), v.profile.clone(), v.name.clone(), l, Some(v.nodes.keys().cloned().collect()));
        let errs = pin_errors(&v, &d.hashes);
        if !errs.is_empty() {
            return Err(errs);
        }
        Ok(d)
    }

    /// Builds the schema (pruned to keep) on scratch and runs plpgsql_check.
    pub(super) async fn function_issues(&self, l: &Loaded, keep: Option<&dyn Fn(&str) -> bool>) -> Result<Vec<FunctionIssue>, Errors> {
        let db = self.build(self.cfg.major(), &l.schema, keep).await?;
        let res = async {
            if !postgres::ensure_plpgsql_check(&db.db).await {
                return Ok(vec![]);
            }
            let declared = |id: &str| l.schema.nodes.contains_key(id);
            let cat = postgres::read_catalog(&db.db, Some(&declared)).await.map_err(scratch_err)?;
            cat.check_functions(&db.db).await.map_err(scratch_err)
        }.await;
        db.drop_db().await;
        res
    }
}

fn walk_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        if e.file_type()?.is_dir() {
            walk_files(root, &p, out)?;
        } else {
            let rel = p.strip_prefix(root).unwrap().components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
            out.push(rel);
        }
    }
    Ok(())
}

/// Checks the signature and every file hash of a bundle.
pub fn verify_bundle(dir: &Path, pub_key: &str) -> Result<Manifest, Errors> {
    let mf = dir.join("manifest.json");
    let mb = std::fs::read(&mf).map_err(|e| fail(CODE_SIGNATURE, format!("bundle has no manifest.json: {}", super::apply::go_io_err(&mf.to_string_lossy(), &e)), ""))?;
    let m: Manifest = serde_json::from_slice(&mb).map_err(|e| fail(CODE_SIGNATURE, format!("manifest.json: {e}"), ""))?;
    if !pub_key.is_empty() {
        let pk = load_public_key(pub_key)?;
        let sb = std::fs::read(dir.join("SIGNATURE")).map_err(|_| fail(CODE_SIGNATURE, "bundle is not signed", "ask for a signed bundle"))?;
        let ok = base64::engine::general_purpose::STANDARD.decode(String::from_utf8_lossy(&sb).trim()).ok()
            .and_then(|s| ed25519_dalek::Signature::from_slice(&s).ok())
            .is_some_and(|s| pk.verify(&mb, &s).is_ok());
        if !ok {
            return Err(fail(CODE_SIGNATURE, "the bundle signature does not match the public key", "do not install this bundle; ask the vendor for a new one"));
        }
    }
    let bad = |msg: String| fail(CODE_SIGNATURE, msg, "do not install this bundle; ask the vendor for a new one");
    let mut all = Vec::new();
    walk_files(dir, dir, &mut all).map_err(|e| bad(e.to_string()))?;
    let mut seen = 0;
    for rel in all {
        // .rizome/ is a local cache, never trusted (see Project::use_cache)
        if rel == "manifest.json" || rel == "SIGNATURE" || rel.starts_with(".rizome/") {
            continue;
        }
        seen += 1;
        let b = std::fs::read(dir.join(&rel)).map_err(|e| bad(e.to_string()))?;
        if m.files.get(&rel).map(String::as_str) != Some(sha_hex(&b).as_str()) {
            return Err(bad(format!("{rel} was modified or added after signing")));
        }
    }
    if seen != m.files.len() {
        return Err(bad("files listed in the manifest are missing".into()));
    }
    Ok(m)
}

// DER prefixes of Go's x509.MarshalPKCS8PrivateKey / MarshalPKIXPublicKey for
// ed25519 (RFC 8410); the key bytes follow.
const PKCS8_PREFIX: [u8; 16] = [0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
const SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

fn pem_encode(typ: &str, der: &[u8]) -> String {
    let b = base64::engine::general_purpose::STANDARD.encode(der);
    let mut s = format!("-----BEGIN {typ}-----\n");
    for chunk in b.as_bytes().chunks(64) {
        s += std::str::from_utf8(chunk).unwrap();
        s.push('\n');
    }
    s + &format!("-----END {typ}-----\n")
}

/// The DER bytes of the first PEM block.
fn pem_decode(text: &str) -> Option<Vec<u8>> {
    let start = text.find("-----BEGIN ")?;
    let body = &text[start..];
    let body = &body[body.find('\n')? + 1..];
    let end = body.find("-----END ")?;
    let b64: String = body[..end].lines().filter(|l| !l.contains(':')).collect::<Vec<_>>().join("");
    base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()
}

/// Writes an ed25519 key pair for signing bundles.
pub fn keygen(base: &str) -> Result<(String, String), Errors> {
    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
    let sk = SigningKey::from_bytes(&seed);
    let (key_file, pub_file) = (format!("{base}.key"), format!("{base}.pub"));
    if Path::new(&key_file).exists() {
        return Err(fail(CODE_EXISTS, format!("{key_file} exists"), "remove it first or pick another name"));
    }
    let priv_pem = pem_encode("PRIVATE KEY", &[&PKCS8_PREFIX[..], &seed].concat());
    let pub_pem = pem_encode("PUBLIC KEY", &[&SPKI_PREFIX[..], sk.verifying_key().as_bytes()].concat());
    write_mode(&key_file, priv_pem.as_bytes(), 0o600).map_err(files_err)?;
    write_mode(&pub_file, pub_pem.as_bytes(), 0o644).map_err(files_err)?;
    Ok((key_file, pub_file))
}

pub(super) fn write_mode(path: impl AsRef<Path>, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, mode);
    #[cfg(not(unix))]
    let _ = mode;
    o.open(path)?.write_all(data)
}

fn load_private_key(file: &str) -> Result<SigningKey, Errors> {
    let file = if file.is_empty() { std::env::var("RIZOME_SIGNING_KEY").unwrap_or_default() } else { file.to_string() };
    if file.is_empty() {
        return Err(fail(CODE_NO_KEY, "no signing key", "rizome keygen, then pass --key rizome-signing.key (or set RIZOME_SIGNING_KEY)"));
    }
    let b = std::fs::read_to_string(&file).map_err(|e| fail(CODE_NO_KEY, super::apply::go_io_err(&file, &e), ""))?;
    let der = pem_decode(&b).ok_or_else(|| fail(CODE_NO_KEY, format!("{file} is not a PEM key"), ""))?;
    // ponytail: only the plain RFC 8410 form (what Go and openssl write); PKCS#8 v2 with an embedded public key is refused.
    match der.strip_prefix(&PKCS8_PREFIX[..]).and_then(|s| <[u8; 32]>::try_from(s).ok()) {
        Some(seed) => Ok(SigningKey::from_bytes(&seed)),
        None => Err(fail(CODE_NO_KEY, format!("{file} is not an ed25519 private key"), "rizome keygen")),
    }
}

fn load_public_key(file: &str) -> Result<VerifyingKey, Errors> {
    let b = std::fs::read_to_string(file).map_err(|e| fail(CODE_NO_KEY, super::apply::go_io_err(file, &e), ""))?;
    let der = pem_decode(&b).ok_or_else(|| fail(CODE_NO_KEY, format!("{file} is not a PEM key"), ""))?;
    der.strip_prefix(&SPKI_PREFIX[..]).and_then(|s| <[u8; 32]>::try_from(s).ok()).and_then(|k| VerifyingKey::from_bytes(&k).ok())
        .ok_or_else(|| fail(CODE_NO_KEY, format!("{file} is not an ed25519 public key"), ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_and_sign() {
        let dir = std::env::temp_dir().join(format!("rizome-keygen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("k").to_string_lossy().into_owned();
        let (k, p) = keygen(&base).unwrap();
        let sk = load_private_key(&k).unwrap();
        let pk = load_public_key(&p).unwrap();
        let sig = sk.sign(b"manifest");
        assert!(pk.verify(b"manifest", &sig).is_ok());
        assert!(keygen(&base).is_err(), "existing key is kept");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
