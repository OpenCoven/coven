//! Real owner IPC and disposable homes shared by the CLI fault driver and the
//! ordinary, uninstrumented binary integration tests.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub const CONTRACT: &str = "psyche.adoption_resolution.v1";
pub struct Home(pub tempfile::TempDir);
impl Home {
    pub fn new() -> Result<Self> {
        let home = tempfile::Builder::new().prefix("o4-").tempdir_in("/tmp")?;
        let path = home.path();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        fs::create_dir(path.join("project"))?;
        fs::write(path.join("familiars.toml"), "[[familiar]]\nid = \"familiar-1\"\ndisplay_name = \"Synthetic\"\nrole = \"Code\"\ndescription = \"Test fixture\"\n")?;
        let stub = path.join("codex");
        fs::write(&stub,"#!/bin/sh\necho invoked >> \"$HOME/invoked\"\nwhile read -r line; do echo read >> \"$HOME/read\"; done\n")?;
        fs::set_permissions(stub, fs::Permissions::from_mode(0o700))?;
        Ok(Self(home))
    }
    pub fn path(&self) -> &Path {
        self.0.path()
    }
    pub fn start(&self, mut command: Command) -> Result<Daemon> {
        let path = self.path();
        let child = command
            .current_dir(path)
            .env_clear()
            .env("HOME", path)
            .env("COVEN_HOME", path)
            .env("PATH", format!("{}:/usr/bin:/bin", path.display()))
            .env("TMPDIR", path)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut daemon = Daemon {
            child,
            path: path.into(),
            id: String::new(),
        };
        daemon
            .until("health", || {
                let Ok((200, health)) = call(path, "health", None) else {
                    return Ok(None);
                };
                ensure!(health["ok"] == true && health["apiVersion"] == "coven.daemon.v1");
                let caps = &health["capabilities"];
                if path.join("adoption-resolution.quarantine").exists() {
                    ensure!(caps["adoptionResolutionContracts"] == json!([]));
                    ensure!(caps["adoptionResolutionAuthorityId"].is_null());
                    ensure!(caps["adoptionResolutionRetention"].is_null());
                    return Ok(Some(String::new()));
                }
                ensure!(
                    caps["adoptionResolutionContracts"] == json!([CONTRACT])
                        && caps["adoptionResolutionRetention"] == "indefinite",
                    "missing O4: {caps}"
                );
                Ok(Some(
                    caps["adoptionResolutionAuthorityId"]
                        .as_str()
                        .context("authority")?
                        .to_owned(),
                ))
            })
            .map(|id| {
                daemon.id = id;
                daemon
            })
    }

    pub fn counts(&self) -> Result<[i64; 4]> {
        let conn = rusqlite::Connection::open_with_flags(
            self.path().join("coven.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(conn.query_row("SELECT (SELECT count(*) FROM sessions),(SELECT count(*) FROM request_adoptions),(SELECT count(*) FROM adoption_exclusions),(SELECT count(*) FROM events WHERE kind='input')",[],|r|Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?]))?)
    }
    pub fn signals(&self, name: &str) -> usize {
        fs::read_to_string(self.path().join(name))
            .unwrap_or_default()
            .lines()
            .count()
    }
    pub fn launch(&self, proof: &Value) -> Value {
        let mut value = json!({"expectedAuthorityId":proof["expectedAuthorityId"],"executionBinding":proof["executionBinding"],"requestAdoption":proof["requestAdoption"],"projectRoot":self.path().join("project"),"harness":"codex","familiarId":"familiar-1","prompt":"synthetic"});
        if !proof["executionBinding"]["parent"].is_null() {
            value["callerFamiliarId"] = json!("familiar-1");
        }
        value
    }
}

pub struct Daemon {
    pub child: Child,
    pub path: PathBuf,
    pub id: String,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Daemon {
    pub fn until<T>(
        &mut self,
        label: &str,
        mut probe: impl FnMut() -> Result<Option<T>>,
    ) -> Result<T> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("daemon exited before {label}: {status}")
            }
            if let Some(value) = probe()? {
                return Ok(value);
            }
            // Readiness selects the boundary. This guard only diagnoses a wedged worker.
            ensure!(
                start.elapsed() < Duration::from_secs(120),
                "waiting for {label} after {:?}",
                start.elapsed()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    pub fn post(&self, route: &str, body: &Value, status: u16) -> Result<Value> {
        let (code, data) = call(&self.path, route, Some(body))?;
        ensure!(code == status, "{route}: {code} expected {status}: {data}");
        Ok(data)
    }
}

pub fn proof(id: &str, key: &str) -> Value {
    let digest = format!("sha256:{}", "c".repeat(64));
    json!({"contract":CONTRACT,"expectedAuthorityId":id,"operation":"launch","sessionId":null,
    "executionBinding":{"contract":"psyche.execution_binding.v1","principalRef":"principal","familiarId":"familiar-1","familiarSnapshotDigest":format!("sha256:{}","a".repeat(64)),
        "projectDigest":format!("sha256:{}","b".repeat(64)),"graphId":"graph","nodeId":key,"attemptId":"attempt","requestDigest":digest,"policyRevision":"policy:1","expiresAt":"2099-01-01T00:00:00Z","parent":null,"delegationDigest":null},
    "requestAdoption":{"contract":"psyche.request_adoption.v1","key":key,"requestDigest":digest}})
}
pub fn query(proof: &Value, parent: Option<&str>) -> Value {
    json!({"contract":CONTRACT,"expectedAuthorityId":proof["expectedAuthorityId"],"selector":{"principalRef":"principal","projectDigest":proof["executionBinding"]["projectDigest"],"graphId":"graph","parentSessionId":parent},"limit":1,"cursor":null})
}

pub fn submit(home: &Path, route: &str, body: Option<&Value>) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(home.join("coven.sock"))?;
    stream.set_read_timeout(Some(Duration::from_secs(90)))?;
    stream.set_write_timeout(Some(Duration::from_secs(90)))?;
    let path = if body.is_none() {
        "GET /api/v1/health".to_owned()
    } else {
        format!("POST /api/v1/adoption-resolution/{route}")
    };
    let raw = body.map(Value::to_string).unwrap_or_default();
    write!(stream,"{path} HTTP/1.1\r\nHost: coven\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{raw}",raw.len())?;
    Ok(stream)
}

pub fn call(home: &Path, route: &str, body: Option<&Value>) -> Result<(u16, Value)> {
    let mut stream = submit(home, route, body)?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let (headers, data) = reply.split_once("\r\n\r\n").context("reply lost")?;
    Ok((
        headers
            .split_ascii_whitespace()
            .nth(1)
            .context("status")?
            .parse()?,
        serde_json::from_str(data)?,
    ))
}
