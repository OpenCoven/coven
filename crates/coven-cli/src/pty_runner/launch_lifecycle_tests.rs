//! Exercise the same strict launcher on Unix and Windows. All helpers are
//! children of this test, with no shell, model provider or user state.
use super::{spawn_strict_child_process_tree, StrictChildProcessTree};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Barrier};
use std::thread;
use std::time::Duration;

const ROLE: &str = "COVEN_TEST_1844_ROLE";
const GUARD: Duration = Duration::from_secs(30);

#[test]
fn pipe_peer() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    // Bound even an orphaned fixture if the outer test process dies.
    thread::spawn(|| {
        thread::sleep(GUARD * 3);
        std::process::exit(90);
    });
    eprintln!("ready-{role}");
    let mut payload = Vec::new();
    io::stdin().read_to_end(&mut payload).unwrap();
    assert_eq!(payload, role.as_bytes());
    // Exceed common pipe capacities on both streams while the peer stays live.
    println!("{}", "x".repeat(256 * 1024));
    eprintln!("{}", "y".repeat(256 * 1024));
    println!("finished-{role}");
}

struct Peer {
    child: Child,
    tree: StrictChildProcessTree,
    out: mpsc::Receiver<io::Result<String>>,
    err: mpsc::Receiver<io::Result<String>>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            self.tree.terminate(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

impl Peer {
    fn launch(role: &str, barrier: &Barrier) -> io::Result<Self> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args([
            "--exact",
            "pty_runner::launch_lifecycle_tests::pipe_peer",
            "--nocapture",
        ])
        .env(ROLE, role)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        barrier.wait();
        let (mut child, tree) = spawn_strict_child_process_tree(&mut cmd)?;
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, out) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(io::read_to_string(&mut stdout));
        });
        let (send, err) = mpsc::channel();
        thread::spawn(move || {
            use io::BufRead;
            for line in io::BufReader::new(stderr).lines() {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            tree,
            out,
            err,
        })
    }

    fn ready(&self, role: &str) {
        assert_eq!(
            self.err.recv_timeout(GUARD).unwrap().unwrap(),
            format!("ready-{role}")
        );
    }

    fn finish(&mut self, role: &str) -> anyhow::Result<()> {
        self.child
            .stdin
            .take()
            .unwrap()
            .write_all(role.as_bytes())?;
        let output = self.out.recv_timeout(GUARD)??;
        assert!(output.contains(&format!("finished-{role}")), "{output}");
        assert!(output.contains(&"x".repeat(256 * 1024)));
        assert_eq!(self.err.recv_timeout(GUARD)??, "y".repeat(256 * 1024));
        assert!(matches!(
            self.err.recv_timeout(GUARD),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(self.child.wait()?.success());
        Ok(())
    }
}

#[test]
fn concurrent_strict_children_observe_independent_eof_and_cancellation() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut missing = Command::new(dir.path().join("never-created"));
    assert!(
        matches!(spawn_strict_child_process_tree(&mut missing), Err(e) if e.kind() == io::ErrorKind::NotFound)
    );
    for cancel in [false, true] {
        let barrier = Barrier::new(2);
        let (left, right) = thread::scope(|s| {
            let left = s.spawn(|| Peer::launch("left", &barrier));
            let right = Peer::launch("right", &barrier);
            (left.join().unwrap(), right)
        });
        let (mut left, mut right) = (left?, right?);
        left.ready("left");
        right.ready("right");
        if cancel {
            left.tree.terminate(&mut left.child);
            assert!(!left.child.wait()?.success());
            left.out.recv_timeout(GUARD)??;
            assert!(matches!(
                left.err.recv_timeout(GUARD),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
        } else {
            left.finish("left")?;
        }
        assert!(right.child.try_wait()?.is_none());
        right.finish("right")?;
    }
    Ok(())
}

// The manual qualification uses a private Git repository and inert local
// children. Run this test alone so no other test can affect resource counts.
fn probe_command() -> (&'static str, Vec<String>) {
    #[cfg(windows)]
    return (
        "cmd.exe",
        ["/D", "/C", "echo", "codex", "1.2.3"]
            .map(String::from)
            .to_vec(),
    );
    #[cfg(not(windows))]
    ("/bin/echo", vec!["codex 1.2.3".into()])
}

fn setup_probe() -> anyhow::Result<()> {
    use crate::setup::{process::probe_version, LaunchRequest, ProviderId};
    let (program, args) = probe_command();
    let request = LaunchRequest {
        executable: program.into(),
        args: args.into_iter().map(Into::into).collect(),
        current_dir: None,
        env_overrides: Vec::new(),
    };
    let version = probe_version(&request, ProviderId::Codex, Duration::from_secs(2))?;
    anyhow::ensure!(
        version.as_deref() == Some("1.2.3"),
        "setup probe returned {version:?}"
    );
    Ok(())
}

fn executor_probe() -> anyhow::Result<()> {
    use crate::executor_node::{ExecutorTransport, LocalProcessTransport};
    let (program, args) = probe_command();
    let transport = LocalProcessTransport {
        program: program.into(),
        args,
    };
    let result = transport.run(&[], None, GUARD)?;
    anyhow::ensure!(!result.timed_out && result.exit_code == Some(0));
    anyhow::ensure!(result.stdout.trim() == "codex 1.2.3" && result.stderr.is_empty());
    Ok(())
}

fn pty_probe(root: &std::path::Path) -> anyhow::Result<()> {
    let (program, args) = probe_command();
    let command = super::HarnessCommand {
        program: program.into(),
        args,
        cwd: root.to_owned(),
        stdin_prompt: None,
        env_overrides: Vec::new(),
        clear_environment: false,
    };
    let (output, chunks) = mpsc::channel();
    let (done, exit) = mpsc::channel();
    let observer = super::DetachedPtyObserver {
        on_output: Box::new(move |chunk| {
            let _ = output.send(chunk);
        }),
        on_exit: Box::new(move |status| {
            let _ = done.send(status);
        }),
    };
    let mut session = super::spawn_detached_with_observer(&command, Some(observer))?;
    let status = exit.recv_timeout(GUARD).inspect_err(|_| {
        let _ = session.killer.kill();
    })?;
    anyhow::ensure!(status.exit_code == Some(0), "PTY exit {status:?}");
    let bytes: Vec<u8> = chunks.try_iter().flatten().collect();
    anyhow::ensure!(String::from_utf8_lossy(&bytes).contains("codex 1.2.3"));
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn detached_pty_drains_short_lived_child_before_reporting_exit() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    for _ in 0..16 {
        pty_probe(root.path())?;
    }
    Ok(())
}

#[test]
fn completed_pty_releases_startup_observer_before_deadline() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (program, args) = probe_command();
    let command = super::HarnessCommand {
        program: program.into(),
        args,
        cwd: root.path().to_owned(),
        stdin_prompt: None,
        env_overrides: Vec::new(),
        clear_environment: false,
    };
    // Only the output observer owns this sender. A timer that sleeps through
    // exit retains it (and the cancellation handles) until the full deadline.
    let (lifetime, released) = mpsc::channel::<()>();
    let (send, done) = mpsc::channel();
    let observer = super::DetachedPtyObserver {
        on_output: Box::new(move |_| {
            let _keep_alive = &lifetime;
        }),
        on_exit: Box::new(move |status| {
            let _ = send.send(status);
        }),
    };
    let mut session =
        super::spawn_detached_with_observer_and_timeout(&command, Some(observer), Some(GUARD * 4))?;
    let status = done.recv_timeout(GUARD).inspect_err(|_| {
        let _ = session.killer.kill();
    })?;
    assert_eq!(status.exit_code, Some(0));
    drop(session);
    assert_eq!(
        released.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected),
        "startup timer retained a completed PTY observer"
    );
    Ok(())
}

fn plain_probe(sealed: bool) -> anyhow::Result<()> {
    let (program, args) = probe_command();
    let mut cmd = if sealed {
        super::sealed_command(program)
    } else {
        Command::new(program)
    };
    let output = cmd.args(args).output()?;
    anyhow::ensure!(output.status.success() && output.stderr.is_empty());
    anyhow::ensure!(String::from_utf8_lossy(&output.stdout).trim() == "codex 1.2.3");
    Ok(())
}

#[cfg(windows)]
fn resources() -> io::Result<usize> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0;
    // SAFETY: only the current test process and a writable DWORD are supplied.
    if unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count as usize)
}

#[cfg(unix)]
fn resources() -> io::Result<usize> {
    std::fs::read_dir("/dev/fd")?.try_fold(0, |n, entry| entry.map(|_| n + 1))
}

// Compare an empty system console without cursor inheritance with the
// portable-pty console. Only handles created by this fixture are owned here.
#[cfg(windows)]
fn empty_system_console() -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, COORD};
    let (input, _writer) = io::pipe()?;
    let (mut reader, output) = io::pipe()?;
    let mut console = 0;
    let drain = thread::spawn(move || io::copy(&mut reader, &mut io::sink()));
    // SAFETY: Both pipe ends stay live during creation. On success we own
    // exactly one HPCON and close it while its output is still being drained.
    let result = unsafe {
        CreatePseudoConsole(
            COORD { X: 80, Y: 24 },
            input.as_raw_handle(),
            output.as_raw_handle(),
            0,
            &mut console,
        )
    };
    drop(input);
    drop(output);
    if result < 0 {
        return Err(io::Error::other(format!(
            "CreatePseudoConsole: {result:#x}"
        )));
    }
    // SAFETY: successful creation above transferred this console to us.
    unsafe { ClosePseudoConsole(console) };
    drain.join().unwrap()?;
    Ok(())
}

// Isolate command construction, ConPTY allocation and the complete launcher.
// Run these controls in their own process, before the measured trials.
#[cfg(windows)]
#[test]
#[ignore = "manual native handle qualification, requires an isolated process"]
fn windows_pty_resource_phases() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    for phase in ["builder", "detached", "system", "child", "console"] {
        for i in 0..12 {
            let before = resources()?;
            match phase {
                "builder" => drop(portable_pty::CommandBuilder::new("cmd.exe")),
                "system" => empty_system_console()?,
                "console" | "child" => {
                    let pair = portable_pty::native_pty_system().openpty(super::terminal_size())?;
                    let mut reader = pair.master.try_clone_reader()?;
                    let writer = super::spawn_shared_pty_writer(pair.master.take_writer()?);
                    // ConPTY can block waiting for a cursor report. Drain and
                    // answer queries concurrently even on the no-child path.
                    let drain = thread::spawn(move || {
                        let mut reply = |bytes: &'static [u8]| writer.queue_terminal_reply(bytes);
                        super::drain_detached_pty_output(&mut reader, &mut reply, None);
                    });
                    let child = if phase == "child" {
                        let (program, args) = probe_command();
                        let mut command = portable_pty::CommandBuilder::new(program);
                        command.args(args);
                        command.cwd(root.path());
                        Some(pair.slave.spawn_command(command)?)
                    } else {
                        None
                    };
                    drop(pair.slave);
                    if let Some(mut child) = child {
                        anyhow::ensure!(child.wait()?.success());
                    }
                    drop(pair.master);
                    drain.join().unwrap();
                }
                "detached" => pty_probe(root.path())?,
                _ => unreachable!(),
            }
            println!("handles,{phase},{i},{before},{}", resources()?);
        }
        thread::sleep(Duration::from_secs(1));
        println!("settled,{phase},{}", resources()?);
    }
    Ok(())
}

#[test]
#[ignore = "manual native launch qualification, run alone with --exact --ignored --nocapture"]
fn sustained_launch_qualification() -> anyhow::Result<()> {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    anyhow::ensure!(Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(root)
        .status()?
        .success());
    // Separate the first CSV record from libtest's test-name prefix.
    println!();
    let mut baseline = 0;
    for i in 0..105 {
        let mut cases = [
            "plain",
            "sealed",
            "maintenance",
            "setup",
            "executor",
            "pty",
            "overlap",
            "peers",
        ];
        if i % 2 == 1 {
            cases.reverse();
        }
        for case in cases {
            let start = std::time::Instant::now();
            match case {
                "plain" | "sealed" => plain_probe(case == "sealed")?,
                "maintenance" => {
                    crate::maintenance_gate::MaintenanceGate::discover(root)?;
                }
                "setup" => setup_probe()?,
                "executor" => executor_probe()?,
                "pty" => pty_probe(root)?,
                "overlap" => thread::scope(|s| -> anyhow::Result<()> {
                    let setup = s.spawn(setup_probe);
                    let executor = s.spawn(executor_probe);
                    pty_probe(root)?;
                    setup.join().unwrap()?;
                    executor.join().unwrap()?;
                    Ok(())
                })?,
                "peers" => concurrent_strict_children_observe_independent_eof_and_cancellation()?,
                _ => unreachable!(),
            }
            println!(
                "launch,{i},{case},{},{}",
                start.elapsed().as_micros(),
                resources()?
            );
        }
        if i == 4 {
            baseline = resources()?;
        }
    }
    let final_count = resources()?;
    println!("resources,warm={baseline},final={final_count}");
    anyhow::ensure!(
        final_count <= baseline,
        "resources grew from {baseline} to {final_count}"
    );
    Ok(())
}
