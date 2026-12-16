use std::process::{self, Command};
use std::thread;
use std::time::Duration;

fn main() {
    let executable = std::env::current_exe().expect("resolve probe executable");
    let invoked_as = executable
        .file_stem()
        .and_then(|name| name.to_str())
        .expect("probe executable name")
        .to_ascii_lowercase();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args == ["--hold-version-stdout"] {
        thread::sleep(Duration::from_secs(20));
        return;
    }
    if args == ["--hold-stdout"] {
        thread::sleep(Duration::from_secs(60));
        return;
    }
    record_invocation(&invoked_as, &args);

    if invoked_as != "coven-code" {
        // Provider executables exist so Doctor can discover them, but Doctor
        // must never launch one. A launch is recorded above before failing.
        process::exit(91);
    }

    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["--version"] => {
            match std::env::var("COVEN_DOCTOR_PROBE_MODE").as_deref() {
                Ok("version-timeout") => thread::sleep(Duration::from_secs(20)),
                Ok("combined-timeout") => thread::sleep(Duration::from_secs(2)),
                Ok("version-descendant") => {
                    let descendant = Command::new(&executable)
                        .arg("--hold-version-stdout")
                        .spawn()
                        .expect("spawn version stdout holder");
                    record_descendant_pid(descendant.id());
                }
                Ok("version-flood") => {
                    // A valid tail must not make an oversized response acceptable.
                    print!("{} ", "private-version-sentinel".repeat(100_000));
                }
                Ok("version-malformed") => {
                    println!("private-version-sentinel");
                    return;
                }
                Ok("version-nonzero") => {
                    println!("coven-code 0.6.1 private-version-sentinel");
                    process::exit(2);
                }
                _ => {}
            }
            println!("coven-code 0.6.1");
        }
        ["auth", "status", "--json"] => match std::env::var("COVEN_DOCTOR_PROBE_MODE")
            .as_deref()
            .unwrap_or("configured")
        {
            "configured" => println!(r#"{{"loggedIn":true}}"#),
            "version-timeout" | "version-descendant" | "version-flood"
            | "version-malformed" | "version-nonzero" => {
                println!(r#"{{"loggedIn":true}}"#);
            }
            "combined-timeout" => {
                thread::sleep(Duration::from_secs(20));
                println!(r#"{{"loggedIn":true}}"#);
            }
            "unconfigured" => {
                println!(r#"{{"loggedIn":false}}"#);
                process::exit(1);
            }
            "exit2" => {
                println!(r#"{{"loggedIn":false}}"#);
                process::exit(2);
            }
            "timeout" => {
                thread::sleep(Duration::from_secs(60));
                record_timeout_completion();
                println!(r#"{{"loggedIn":true}}"#);
            }
            "descendant" => {
                let descendant = Command::new(&executable)
                    .arg("--hold-stdout")
                    .spawn()
                    .expect("spawn stdout-holding descendant");
                record_descendant_pid(descendant.id());
                println!(r#"{{"loggedIn":true}}"#);
            }
            other => panic!("unknown probe mode: {other}"),
        },
        _ => process::exit(92),
    }
}

fn record_descendant_pid(pid: u32) {
    let path = std::env::var_os("COVEN_DOCTOR_DESCENDANT_PID_FILE")
        .expect("descendant pid file path");
    std::fs::write(path, pid.to_string()).expect("record descendant pid");
}

fn record_invocation(invoked_as: &str, args: &[String]) {
    send_record(&format!(
        "{invoked_as}\t{}\t{}\n",
        process::id(),
        args.join("\u{1f}")
    ));
}

fn record_timeout_completion() {
    send_record(&format!("timeout-completed\t{}\t\n", process::id()));
}

fn send_record(record: &str) {
    let path = std::env::var_os("COVEN_DOCTOR_PROBE_LOG").expect("probe log path");
    #[cfg(unix)]
    {
        let socket = std::os::unix::net::UnixDatagram::unbound().expect("create local recorder");
        let sent = socket
            .send_to(record.as_bytes(), path)
            .expect("send probe invocation");
        assert_eq!(sent, record.len());
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open probe log")
            .write_all(record.as_bytes())
            .expect("record probe invocation");
    }
}
