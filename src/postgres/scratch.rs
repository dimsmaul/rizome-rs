//! Scratch: a throwaway local Postgres server. Every build gets its own
//! database on it, dropped afterwards.

use super::Res;
use rand::RngCore;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, Connection, PgConnection, PgPool};
use std::net::IpAddr;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tokio::process::Command;

/// Embedded scratch image Dockerfile (stock Postgres + plpgsql_check + pgvector).
pub const SCRATCH_DOCKERFILE: &str = include_str!("../../scratch.Dockerfile");

#[derive(Clone, Debug)]
pub struct Scratch {
    pub url: String, // admin URL, database "postgres"
    pub major: i32,
}

/// Refuses URLs that point anywhere but this machine.
pub fn local_url(raw: &str) -> Res<()> {
    let u = url::Url::parse(raw).map_err(|e| format!("bad database URL: {e}"))?;
    let host = u.host_str().unwrap_or("");
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() || host == "localhost" || host.starts_with('/') {
        return Ok(());
    }
    if IpAddr::from_str(host).is_ok_and(|ip| ip.is_loopback()) {
        return Ok(());
    }
    Err(format!("scratch server {host:?} is not local; rizome only creates scratch databases on localhost").into())
}

async fn connect(url: &str) -> Res<PgConnection> {
    let opts = PgConnectOptions::from_str(url)?.disable_statement_logging();
    Ok(opts.connect().await?)
}

/// A pool on url (at most 4 connections, like the Go version).
pub async fn open_pool(url: &str) -> Res<PgPool> {
    let opts = PgConnectOptions::from_str(url)?.disable_statement_logging();
    Ok(PgPoolOptions::new().max_connections(4).connect_with(opts).await?)
}

/// Uses an existing local server.
pub async fn open_scratch(admin_url: &str) -> Res<Scratch> {
    local_url(admin_url)?;
    let mut c = connect(admin_url).await?;
    let major = server_major(&mut c).await.map_err(|e| format!("scratch server: {e}"))?;
    let _ = c.close().await;
    Ok(Scratch { url: admin_url.to_string(), major })
}

/// Starts (or reuses) the docker container rizome-scratch-<major> from image,
/// building the image from the embedded Dockerfile if missing.
pub async fn start_scratch(image: &str, major: i32) -> Res<Scratch> {
    let name = format!("rizome-scratch-{major}");
    let image = if image.is_empty() { format!("rizome-scratch:{major}") } else { image.to_string() };
    let running = docker(None, &["inspect", "-f", "{{.State.Running}}", &name]).await;
    if !matches!(running, Ok(ref out) if out.trim() == "true") {
        let _ = docker(None, &["rm", "-f", &name]).await;
        if docker(None, &["image", "inspect", &image]).await.is_err() {
            docker(Some(SCRATCH_DOCKERFILE), &["build", "-t", &image, "--build-arg", &format!("PG={major}"), "-"]).await
                .map_err(|e| format!("build scratch image {image}: {e}"))?;
        }
        docker(None, &["run", "-d", "--name", &name, "-e", "POSTGRES_PASSWORD=rizome", "-p", "127.0.0.1::5432", &image]).await
            .map_err(|e| format!("start scratch container: {e}"))?;
    }
    let addr = if std::env::var("RIZOME_SCRATCH_NETWORK").as_deref() == Ok("container") {
        // rizome itself runs in a container: connect over the bridge network.
        let out = docker(None, &["inspect", "-f", "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}", &name]).await?;
        format!("{}:5432", format!("{out} 127.0.0.1").split_whitespace().next().unwrap())
    } else {
        let out = docker(None, &["port", &name, "5432/tcp"]).await?;
        out.split('\n').next().unwrap_or("").trim().to_string()
    };
    let s = Scratch { url: format!("postgres://postgres:rizome@{addr}/postgres?sslmode=disable"), major };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match connect(&s.url).await {
            Ok(c) => {
                let _ = c.close().await;
                return Ok(s);
            }
            Err(e) if Instant::now() > deadline => return Err(format!("scratch container did not become ready: {e}").into()),
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// Removes the scratch container for major.
pub async fn stop_scratch(major: i32) -> Res<()> {
    docker(None, &["rm", "-f", &format!("rizome-scratch-{major}")]).await.map(|_| ())
}

async fn docker(stdin: Option<&str>, args: &[&str]) -> Res<String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut cmd = Command::new("docker");
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| format!("docker {}: {e}", args[0]))?;
    if let Some(input) = stdin {
        let mut w = child.stdin.take().unwrap();
        w.write_all(input.as_bytes()).await?;
        drop(w);
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        return Err(format!("docker {}: {}: {}", args[0], out.status, String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// One private database on the scratch server.
pub struct TempDB {
    pub name: String,
    pub url: String,
    pub db: PgPool,
    admin: String,
}

impl Scratch {
    /// Makes an empty database.
    pub async fn create(&self) -> Res<TempDB> {
        let mut b = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut b);
        let name = format!("rizome_{}", hex::encode(b));
        let mut admin = connect(&self.url).await?;
        sqlx::raw_sql(&format!("CREATE DATABASE {name}")).execute(&mut admin).await
            .map_err(|e| format!("create scratch database: {e}"))?;
        let _ = admin.close().await;
        let mut u = url::Url::parse(&self.url)?;
        u.set_path(&format!("/{name}"));
        let db = open_pool(u.as_str()).await?;
        Ok(TempDB { name, url: u.to_string(), db, admin: self.url.clone() })
    }
}

impl TempDB {
    /// Removes the database.
    pub async fn drop_db(self) {
        self.db.close().await;
        if let Ok(mut admin) = connect(&self.admin).await {
            let _ = sqlx::raw_sql(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name)).execute(&mut admin).await;
            let _ = admin.close().await;
        }
    }
}

/// The server's major version (14..18).
pub async fn server_major(c: &mut PgConnection) -> Res<i32> {
    let v: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int").fetch_one(c).await?;
    Ok(v / 10000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_only() {
        assert!(local_url("postgres://u@localhost:5432/x").is_ok());
        assert!(local_url("postgres://u@127.0.0.1/x").is_ok());
        assert!(local_url("postgres://u@[::1]/x").is_ok());
        assert!(local_url("postgres://u@db.example.com/x").is_err());
    }
}
