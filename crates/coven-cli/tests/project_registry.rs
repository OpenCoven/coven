//! Exercise Project management and typed reads across an actual daemon restart.
#![cfg(any(unix, windows))]

use anyhow::{ensure, Context, Result};
use coven_client::projects::{ProjectRecord, ProjectRef};
use coven_client::{DaemonClient, DaemonEndpoint};
use std::fs;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::TcpStream;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
    #[cfg(unix)]
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
        .env_remove("COVEN_MAINTENANCE_PARTICIPANT")
        .env("HOME", home.parent().unwrap())
        .env("COVEN_HOME", home)
        .stdin(Stdio::null());
    command
}

fn start(home: &Path, tcp: Option<SocketAddr>) -> Result<(Daemon, DaemonClient)> {
    let log = home.with_extension("log");
    let mut command = cli(home);
    command.args(["daemon", "serve"]);
    if let Some(address) = tcp {
        command.arg("--tcp").arg(address.to_string());
    }
    let mut daemon = Daemon(
        command
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log)?)
            .spawn()?,
    );
    // Readiness is the daemon answering health. The bound only stops a
    // daemon that never answers from hanging the test; an early exit fails
    // at once, and either failure reports how long it waited.
    let started = Instant::now();
    let deadline = started + Duration::from_secs(60);
    loop {
        if let Ok(endpoint) = DaemonEndpoint::discover(home) {
            let mut client = DaemonClient::new(endpoint);
            if let Ok(health) = client.health() {
                ensure!(health.capabilities.projects_v1);
                return Ok((daemon, client));
            }
        }
        ensure!(
            daemon.0.try_wait()?.is_none() && Instant::now() < deadline,
            "Project daemon failed to become ready after {:?}: {}",
            started.elapsed(),
            fs::read_to_string(&log)?
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn record(output: Output) -> Result<ProjectRecord> {
    ensure!(
        output.status.success(),
        "Project command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("read the Project returned by the CLI")
}

#[test]
fn a_move_and_restart_preserve_the_project_and_its_cave_reference() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let home = scratch.path().join("home");
    let checkout = scratch.path().join("checkout");
    let moved = scratch.path().join("relocated");
    let sibling = scratch.path().join("second-checkout");
    fs::create_dir(&checkout)?;
    fs::create_dir(&sibling)?;
    let port = TcpListener::bind("127.0.0.1:0")?;
    let address = port.local_addr()?;
    drop(port);
    let (daemon, mut client) = start(&home, Some(address))?;
    // Windows serves owner-local IPC through its named pipe only.
    #[cfg(unix)]
    for (method, route) in [
        ("GET", "projects"),
        ("POST", "projects/lookup"),
        ("POST", "internal/projects/manage"),
    ] {
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        write!(stream, "{method} /api/v1/{route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
        let mut reply = String::new();
        stream.take(64 * 1024).read_to_string(&mut reply)?;
        assert!(
            reply.starts_with("HTTP/1.1 403") && reply.contains("owner_local_required"),
            "{route}: {reply}"
        );
    }
    let project = record(
        cli(&home)
            .args(["project", "create", "--name", "Field notes", "--root"])
            .arg(&checkout)
            .output()?,
    )?;
    let id = &project.project_id;
    let first = &project.roots[0].workspace_id;
    let cave = ProjectRef {
        source: "cave".into(),
        reference: "pilot/field notes".into(),
    };
    assert_eq!(project.schema_version, 1);
    assert_eq!(client.resolve_project(&cave)?, None);
    for _ in 0..2 {
        let mapped = record(
            cli(&home)
                .args(["project", "associate", id, "cave", &cave.reference])
                .output()?,
        )?;
        assert_eq!(&mapped.project_id, id);
        assert_eq!(mapped.refs.iter().filter(|r| *r == &cave).count(), 1);
    }

    let shared = record(
        cli(&home)
            .args(["project", "bind", id])
            .arg(&sibling)
            .output()?,
    )?;
    assert_eq!(shared.roots.len(), 2);
    let second = shared
        .roots
        .iter()
        .find(|r| &r.workspace_id != first)
        .context("a distinct sibling enrollment")?;
    fs::rename(&checkout, &moved)?;
    assert_eq!(client.get_project(id)?, shared);
    let relocated = record(
        cli(&home)
            .args(["project", "relocate", id, first])
            .arg(&moved)
            .output()?,
    )?;
    assert_eq!(&relocated.project_id, id);
    assert_eq!(relocated.roots.len(), 2);
    assert!(relocated.roots.contains(second));
    assert!(relocated.roots.iter().all(|r| &r.workspace_id != first));
    let reused = cli(&home)
        .args(["project", "relocate", id, first])
        .arg(&moved)
        .output()?;
    assert!(!reused.status.success());
    let renamed = record(
        cli(&home)
            .args(["project", "rename", id, "Lab notes"])
            .output()?,
    )?;
    assert_eq!(renamed.roots, relocated.roots);
    assert_eq!(renamed.display_name, "Lab notes");

    drop(client);
    drop(daemon);
    let (_daemon, mut client) = start(&home, None)?;
    assert_eq!(client.get_project(id)?, renamed);
    // Associating the same reference again after the restart is still the
    // same Project, and still one reference.
    let again = record(
        cli(&home)
            .args(["project", "associate", id, "cave", &cave.reference])
            .output()?,
    )?;
    assert_eq!(again, renamed);
    assert_eq!(client.resolve_project(&cave)?, Some(renamed.clone()));
    assert_eq!(
        client.resolve_project(&ProjectRef {
            source: "coven".into(),
            reference: id.clone()
        })?,
        Some(renamed.clone())
    );
    let page = client.list_projects(1, None)?;
    assert_eq!(page.projects, [renamed]);
    assert_eq!(page.next_cursor, None);
    Ok(())
}
