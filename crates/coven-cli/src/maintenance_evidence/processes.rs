//! Match the Cave strict guard's host-visible cwd observation. Only candidate
//! occupancy and the coverage count cross the producer boundary.
use anyhow::Result;
#[cfg(unix)]
use anyhow::{ensure, Context};
use std::path::Path;

#[cfg(unix)]
pub(super) fn observe(target: &Path, absent: bool) -> Result<(usize, bool)> {
    let output = std::process::Command::new("lsof")
        .args(["-nP", "-d", "cwd", "-F0pfn"])
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .output()?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "process inspection incomplete"
    );
    if absent {
        parse(target, &output.stdout)
    } else {
        parse(&target.canonicalize()?, &output.stdout)
    }
}

#[cfg(unix)]
fn parse(target: &Path, mut input: &[u8]) -> Result<(usize, bool)> {
    use std::os::unix::ffi::OsStrExt;
    let mut observed = 0;
    let mut occupied = false;
    while !input.is_empty() {
        let record = input.strip_prefix(b"p").context("missing process record")?;
        let end = record
            .iter()
            .position(|b| *b == 0)
            .context("unterminated pid")?;
        ensure!(
            end > 0 && record[..end].iter().all(u8::is_ascii_digit),
            "invalid pid"
        );
        let path = record[end..]
            .strip_prefix(b"\0\nfcwd\0n")
            .context("missing cwd descriptor")?;
        let end = path
            .iter()
            .position(|b| *b == 0)
            .context("unterminated cwd")?;
        let cwd = Path::new(std::ffi::OsStr::from_bytes(&path[..end]));
        ensure!(cwd.is_absolute(), "cwd unavailable");
        occupied |= inside(target, cwd)?;
        observed += 1;
        input = path[end..]
            .strip_prefix(b"\0\n")
            .context("incomplete cwd record")?;
    }
    ensure!(observed > 0, "empty process inventory");
    Ok((observed, occupied))
}

// A process can retain a cwd after it was unlinked. Resolve its nearest
// existing ancestor before deciding whether the missing path affects scope.
#[cfg(unix)]
fn inside(target: &Path, cwd: &Path) -> Result<bool> {
    for ancestor in cwd.ancestors() {
        match ancestor.canonicalize() {
            Ok(base) => {
                let suffix = cwd.strip_prefix(ancestor)?;
                let resolved = base.join(suffix);
                let inside = resolved.starts_with(target)
                    || resolved
                        .strip_prefix(target.parent().context("no parent")?)
                        .is_ok_and(|suffix| {
                            suffix.components().next().is_some_and(|leaf| {
                                let name = leaf.as_os_str().to_string_lossy();
                                let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
                                target
                                    .file_name()
                                    .is_some_and(|t| t.eq_ignore_ascii_case(name))
                            })
                        });
                ensure!(
                    !inside || ancestor == cwd,
                    "unresolved process cwd inside target"
                );
                return Ok(inside);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("unresolved process cwd")
}

#[cfg(not(unix))]
pub(super) fn observe(_: &Path, _: bool) -> Result<(usize, bool)> {
    anyhow::bail!("host process coverage unavailable")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn process_snapshot_requires_complete_records() {
        for bytes in [
            &b""[..],
            b"p42\0\n",
            b"p42\0\nfcwd\0n/\0",
            b"p42\0\nfcwd\0n(relative)\0\n",
        ] {
            assert!(parse(Path::new("/"), bytes).is_err());
        }
        assert_eq!(
            parse(Path::new("/"), b"p42\0\nfcwd\0n/\0\n").unwrap(),
            (1, true)
        );
    }
}
