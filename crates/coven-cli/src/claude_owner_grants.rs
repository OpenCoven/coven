//! Owner-only extensions to the Claude scoped-write sandbox (#1834).
//!
//! A scoped-write launch builds its whole native policy and loads no settings
//! file, so the machine owner has no way to widen one familiar capability
//! without the administrator `managed-settings.json`, which reaches every
//! Claude session on the machine. This file is that narrower lever:
//! `$COVEN_HOME/claude-owner-grants.json` adds sandbox write and read paths,
//! macOS service lookups and excluded commands to the scoped `--settings` payload.
//!
//! It never relaxes `sandbox.enabled`, `failIfUnavailable` or
//! `allowUnsandboxedCommands`. Admission fails closed: a file a familiar could
//! have written, or one that is malformed, refuses the launch instead of being
//! ignored, because a silently dropped grant and a silently honoured forgery
//! are both wrong. An absent file changes nothing.
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

pub const OWNER_GRANTS_FILE: &str = "claude-owner-grants.json";
const MAX_BYTES: u64 = 16_384;
const MAX_ENTRIES: usize = 64;

/// A first word that would hand an excluded command a general interpreter.
/// This refuses the direct footgun; it is not a complete list of tools that
/// can run other code, which is why the owner must keep entries exact.
const INTERPRETERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "env",
    "sudo",
    "su",
    "doas",
    "exec",
    "eval",
    "command",
    "nohup",
    "xargs",
    "time",
    "python",
    "python3",
    "node",
    "deno",
    "bun",
    "ruby",
    "perl",
    "php",
    "osascript",
    "open",
    "launchctl",
];

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerGrants {
    pub version: u32,
    #[serde(default)]
    pub allow_write: Vec<String>,
    /// Files or folders a sandboxed command may read but not change (#2311).
    #[serde(default)]
    pub allow_read: Vec<String>,
    #[serde(default)]
    pub allow_mach_lookup: Vec<String>,
    #[serde(default)]
    pub excluded_commands: Vec<String>,
}

impl OwnerGrants {
    /// Merge into a scoped-write `--settings` payload built by
    /// `ClaudeWriteScope::native_args`. Only additive keys are touched.
    /// `allow_read` is merged earlier, by `claude_read_scope`.
    pub fn apply(&self, settings: &mut Value) {
        let sandbox = &mut settings["sandbox"];
        if !self.allow_write.is_empty() {
            let mut merged = sandbox["filesystem"]["allowWrite"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for path in &self.allow_write {
                let value = json!(path);
                if !merged.contains(&value) {
                    merged.push(value);
                }
            }
            sandbox["filesystem"]["allowWrite"] = Value::Array(merged);
        }
        if !self.allow_mach_lookup.is_empty() {
            sandbox["network"]["allowMachLookup"] = json!(self.allow_mach_lookup);
        }
        if !self.excluded_commands.is_empty() {
            sandbox["excludedCommands"] = json!(self.excluded_commands);
        }
    }
}

/// Load the owner grants for one launch, or `None` when the file is absent.
pub fn load(
    coven_home: &Path,
    writable_roots: &[String],
    protected_roots: &[String],
) -> Result<Option<OwnerGrants>> {
    let file = coven_home.join(OWNER_GRANTS_FILE);
    let metadata = match fs::symlink_metadata(&file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("could not inspect the Claude owner grants file"),
    };
    ensure!(
        metadata.file_type().is_file(),
        "Claude owner grants file must be a regular file, not a symlink or directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid() only reads the effective uid and cannot fail.
        let euid = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == euid,
            "Claude owner grants file must be owned by the user running Coven"
        );
        ensure!(
            metadata.mode() & 0o022 == 0,
            "Claude owner grants file must not be group- or world-writable"
        );
    }
    ensure!(
        metadata.len() <= MAX_BYTES,
        "Claude owner grants file exceeds {MAX_BYTES} bytes"
    );
    let canonical_file =
        fs::canonicalize(&file).context("could not resolve the Claude owner grants file")?;
    let canonical_home =
        fs::canonicalize(coven_home).context("could not resolve the Coven home directory")?;
    for root in writable_roots {
        ensure!(
            !canonical_file.starts_with(root),
            "Claude owner grants file is inside a folder this familiar can write; keep COVEN_HOME outside every granted folder"
        );
    }

    let mut bytes = Vec::new();
    fs::File::open(&file)
        .context("could not read the Claude owner grants file")?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("could not read the Claude owner grants file")?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Claude owner grants file exceeds {MAX_BYTES} bytes"
    );
    let requested: OwnerGrants =
        serde_json::from_slice(&bytes).context("invalid Claude owner grants schema")?;
    validate(requested, &canonical_home, protected_roots).map(Some)
}

fn validate(
    requested: OwnerGrants,
    coven_home: &Path,
    protected_roots: &[String],
) -> Result<OwnerGrants> {
    ensure!(
        requested.version == 1,
        "unsupported Claude owner grants version"
    );
    ensure!(
        requested.allow_write.len() <= MAX_ENTRIES
            && requested.allow_read.len() <= MAX_ENTRIES
            && requested.allow_mach_lookup.len() <= MAX_ENTRIES
            && requested.excluded_commands.len() <= MAX_ENTRIES,
        "Claude owner grants lists are limited to {MAX_ENTRIES} entries each"
    );

    let mut allow_write = BTreeSet::new();
    for path in &requested.allow_write {
        let canonical = grant_path(path)?;
        let candidate = Path::new(&canonical);
        ensure!(
            !coven_home.starts_with(candidate) && !candidate.starts_with(coven_home),
            "Claude owner grants cannot make the Coven home or anything inside it writable"
        );
        for protected in protected_roots {
            let protected = Path::new(protected);
            ensure!(
                !protected.starts_with(candidate) && !candidate.starts_with(protected),
                "Claude owner grants cannot make a protected runtime root writable"
            );
        }
        allow_write.insert(canonical);
    }

    let allow_read = requested
        .allow_read
        .iter()
        .map(|path| read_path(path))
        .collect::<Result<BTreeSet<_>>>()?;

    let mut allow_mach_lookup = BTreeSet::new();
    for service in &requested.allow_mach_lookup {
        ensure!(
            mach_service_is_supported(service),
            "Claude owner grants mach service names must be reverse-DNS names without wildcards"
        );
        allow_mach_lookup.insert(service.clone());
    }

    let mut excluded_commands = BTreeSet::new();
    for command in &requested.excluded_commands {
        excluded_command_is_supported(command)?;
        excluded_commands.insert(command.clone());
    }

    Ok(OwnerGrants {
        version: 1,
        allow_read: allow_read.into_iter().collect(),
        allow_write: allow_write.into_iter().collect(),
        allow_mach_lookup: allow_mach_lookup.into_iter().collect(),
        excluded_commands: excluded_commands.into_iter().collect(),
    })
}

fn grant_path(path: &str) -> Result<String> {
    ensure!(
        !path.is_empty() && path.trim() == path && Path::new(path).is_absolute(),
        "Claude owner grants paths must be nonempty absolute paths"
    );
    let canonical: PathBuf =
        fs::canonicalize(path).context("a Claude owner grants path is unavailable")?;
    ensure!(
        canonical.is_dir() && canonical.parent().is_some(),
        "Claude owner grants paths must be directories narrower than the filesystem root"
    );
    let value = canonical
        .to_str()
        .context("a Claude owner grants path is not UTF-8")?;
    ensure!(
        crate::claude_write_scope::native_rule_path_is_supported(value, cfg!(windows)),
        "a Claude owner grants path contains unsupported native rule syntax"
    );
    Ok(value.to_owned())
}

/// Unlike a write path, this may be a single file such as `~/.npmrc`, and it
/// must already be its real location: a familiar that can write a link on the
/// way could otherwise re-point it at any file.
fn read_path(path: &str) -> Result<String> {
    ensure!(
        !path.is_empty() && path.trim() == path && Path::new(path).is_absolute(),
        "Claude owner grants paths must be nonempty absolute paths"
    );
    let canonical = fs::canonicalize(path).context("a Claude owner grants path is unavailable")?;
    ensure!(
        canonical.parent().is_some(),
        "Claude owner grants paths must be narrower than the filesystem root"
    );
    ensure!(
        canonical == Path::new(path),
        "Claude owner grants allowRead paths must name the real location, not a link"
    );
    let value = canonical
        .to_str()
        .context("a Claude owner grants path is not UTF-8")?;
    ensure!(
        crate::claude_write_scope::native_rule_path_is_supported(value, cfg!(windows)),
        "a Claude owner grants path contains unsupported native rule syntax"
    );
    Ok(value.to_owned())
}

fn mach_service_is_supported(service: &str) -> bool {
    !service.is_empty()
        && service.len() <= 255
        && service.contains('.')
        && !service.starts_with('.')
        && !service.ends_with('.')
        && service
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

fn excluded_command_is_supported(command: &str) -> Result<()> {
    ensure!(
        !command.is_empty()
            && command.len() <= 512
            && command.trim() == command
            && !command.chars().any(|c| c.is_control()),
        "Claude owner grants excluded commands must be nonempty single-line text"
    );
    let first = command.split_whitespace().next().unwrap_or_default();
    ensure!(
        !first.is_empty() && !first.chars().any(|c| "*?[]{}()$`;|&<>".contains(c)),
        "Claude owner grants excluded commands must start with a literal program name"
    );
    let program = Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(first);
    ensure!(
        !INTERPRETERS.contains(&program),
        "Claude owner grants cannot exclude a shell or interpreter from the sandbox"
    );
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Tests choose the Coven home explicitly, so a grants file on the
    /// machine running them never changes their launch policy.
    pub static TEST_COVEN_HOME: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The owner grants for a launch, from the real Coven home outside tests.
pub fn for_launch(
    writable_roots: &[String],
    protected_roots: &[String],
) -> Result<Option<OwnerGrants>> {
    #[cfg(test)]
    {
        TEST_COVEN_HOME.with(|home| match home.borrow().as_ref() {
            Some(home) => load(home, writable_roots, protected_roots),
            None => Ok(None),
        })
    }
    #[cfg(not(test))]
    {
        let home = crate::paths::coven_home_dir()?;
        load(&home, writable_roots, protected_roots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["home", "work", "derived", "protected"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        let home = root.join("home");
        Fixture {
            _temp: temp,
            root,
            home,
        }
    }

    #[cfg(unix)]
    fn write_grants(home: &Path, value: Value) -> PathBuf {
        let file = home.join(OWNER_GRANTS_FILE);
        let _ = fs::remove_file(&file);
        fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        file
    }

    fn roots(fixture: &Fixture) -> (Vec<String>, Vec<String>) {
        let s = |name: &str| fixture.root.join(name).to_str().unwrap().to_owned();
        (vec![s("work")], vec![s("protected")])
    }

    #[test]
    fn absent_file_grants_nothing() {
        let f = fixture();
        let (write, protected) = roots(&f);
        assert_eq!(load(&f.home, &write, &protected).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn valid_file_is_canonicalized_and_merged_without_relaxing_the_sandbox() {
        let f = fixture();
        let (write, protected) = roots(&f);
        write_grants(
            &f.home,
            json!({"version":1,
                "allowWrite":[f.root.join("derived"), f.root.join("derived")],
                "allowMachLookup":["com.apple.CoreSimulator.CoreSimulatorService"],
                "excludedCommands":["git worktree remove -- /repo/.worktrees/*"]}),
        );
        let grants = load(&f.home, &write, &protected).unwrap().unwrap();
        assert_eq!(grants.allow_write.len(), 1, "duplicates collapse");
        let mut settings = json!({"sandbox":{"enabled":true,"failIfUnavailable":true,
            "allowUnsandboxedCommands":false,
            "filesystem":{"allowWrite":[write[0]],"denyWrite":[]},
            "network":{"allowedDomains":["*"]}}});
        grants.apply(&mut settings);
        let sandbox = &settings["sandbox"];
        assert_eq!(sandbox["enabled"], json!(true));
        assert_eq!(sandbox["failIfUnavailable"], json!(true));
        assert_eq!(sandbox["allowUnsandboxedCommands"], json!(false));
        let allow: Vec<&str> = sandbox["filesystem"]["allowWrite"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(allow[0], write[0], "scope roots keep their place");
        assert!(allow.iter().any(|p| p.ends_with("/derived")));
        assert_eq!(
            sandbox["network"]["allowMachLookup"],
            json!(["com.apple.CoreSimulator.CoreSimulatorService"])
        );
        assert_eq!(sandbox["network"]["allowedDomains"], json!(["*"]));
        assert_eq!(
            sandbox["excludedCommands"],
            json!(["git worktree remove -- /repo/.worktrees/*"])
        );
    }

    #[cfg(unix)]
    fn refused(f: &Fixture, value: Value) -> String {
        let (write, protected) = roots(f);
        write_grants(&f.home, value);
        format!("{:#}", load(&f.home, &write, &protected).unwrap_err())
    }

    #[cfg(unix)]
    #[test]
    fn malformed_or_widening_grants_refuse_the_launch() {
        let f = fixture();
        let cases = [
            (json!({"version":2}), "version"),
            (json!({"version":1,"bogus":[]}), "schema"),
            (
                json!({"version":1,"allowWrite":["relative/path"]}),
                "absolute",
            ),
            (
                json!({"version":1,"allowWrite":[f.root.join("missing")]}),
                "unavailable",
            ),
            (
                json!({"version":1,"allowWrite":[f.home.clone()]}),
                "Coven home",
            ),
            (
                json!({"version":1,"allowWrite":[f.root.clone()]}),
                "Coven home",
            ),
            (
                json!({"version":1,"allowWrite":[f.root.join("protected")]}),
                "protected",
            ),
            (
                json!({"version":1,"allowMachLookup":["com.apple.*"]}),
                "mach",
            ),
            (json!({"version":1,"allowMachLookup":["nodots"]}), "mach"),
            (
                json!({"version":1,"excludedCommands":["* --version"]}),
                "literal",
            ),
            (
                json!({"version":1,"excludedCommands":["bash -c *"]}),
                "interpreter",
            ),
            (
                json!({"version":1,"excludedCommands":["/bin/zsh *"]}),
                "interpreter",
            ),
            (
                json!({"version":1,"excludedCommands":["git status\nrm -rf /"]}),
                "single-line",
            ),
        ];
        for (value, needle) in cases {
            let message = refused(&f, value.clone());
            assert!(message.contains(needle), "{value}: {message}");
        }
    }

    /// A path that goes through a link could be re-pointed by a familiar that
    /// can write the link, so read grants must name the real location.
    #[cfg(unix)]
    #[test]
    fn read_grants_name_real_files_or_folders() {
        let f = fixture();
        let (write, protected) = roots(&f);
        let file = f.root.join("derived/npmrc");
        fs::write(&file, "").unwrap();
        write_grants(
            &f.home,
            json!({"version":1,"allowRead":[file, f.root.join("derived"), file]}),
        );
        let grants = load(&f.home, &write, &protected).unwrap().unwrap();
        assert_eq!(
            grants.allow_read,
            [f.root.join("derived"), file].map(|p| p.to_str().unwrap().to_owned())
        );

        let link = f.root.join("work/link");
        std::os::unix::fs::symlink(f.root.join("derived"), &link).unwrap();
        for (path, needle) in [
            (link.clone(), "real location"),
            (link.join("npmrc"), "real location"),
            (f.root.join("missing"), "unavailable"),
            (PathBuf::from("relative/path"), "absolute"),
            (PathBuf::from("/"), "narrower"),
        ] {
            let message = refused(&f, json!({"version":1,"allowRead":[path]}));
            assert!(message.contains(needle), "{}: {message}", path.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_a_familiar_could_have_written_refuses_the_launch() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let (write, protected) = roots(&f);

        // Inside a writable root.
        let writable = vec![f.home.to_str().unwrap().to_owned()];
        write_grants(&f.home, json!({"version":1}));
        let message = format!("{:#}", load(&f.home, &writable, &protected).unwrap_err());
        assert!(message.contains("can write"), "{message}");

        // Group- or world-writable.
        let file = write_grants(&f.home, json!({"version":1}));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o664)).unwrap();
        let message = format!("{:#}", load(&f.home, &write, &protected).unwrap_err());
        assert!(message.contains("writable"), "{message}");

        // A symlink to an owner-looking file elsewhere.
        fs::remove_file(&file).unwrap();
        let elsewhere = f.root.join("work/grants.json");
        fs::write(&elsewhere, br#"{"version":1}"#).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        let message = format!("{:#}", load(&f.home, &write, &protected).unwrap_err());
        assert!(message.contains("regular file"), "{message}");
    }
}
