//! Shell read limits for the Claude scoped-write launch (#2311).
//!
//! Claude's sandbox can read every file by default, so grants used to bound
//! shell writes only. This denies the user's home folder and re-opens what the
//! launch was granted, plus the short list below that a shell needs to work.
//! A granted repository's sibling worktree is a different folder: it needs its
//! own grant.
//!
//! Nothing here is derived from `PATH`, a `.git` pointer or repository
//! content, because a familiar can write those. File tools are not covered:
//! Claude refuses their ungranted reads because no rule allows them.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

#[derive(Debug, PartialEq, Eq)]
pub struct ReadPolicy {
    pub deny: Vec<String>,
    pub allow: Vec<String>,
}

/// Home-relative paths any scoped shell may read. Keep credentials out: name
/// the parts of a tool's folder, never a folder that also holds its tokens
/// (`.cargo/credentials.toml`, `.npmrc`, `.config/gh`, `Library/Keychains`).
/// The owner adds those deliberately, through `allowRead` in the owner grants.
const TOOL_PATHS: &[&str] = &[
    // Git identity and ignore rules, without `.config/git/credentials`.
    ".gitconfig",
    ".config/git/attributes",
    ".config/git/config",
    ".config/git/ignore",
    // Claude's shell functions run its own binary for `grep` and `find`.
    ".local/share/claude",
    ".local/bin",
    // Rust.
    ".cargo/bin",
    ".cargo/config.toml",
    ".cargo/env",
    ".cargo/git",
    ".cargo/registry",
    ".rustup",
    // JavaScript, including the Node that Cave installs.
    ".bun/bin",
    ".deno/bin",
    ".nvm",
    ".volta/bin",
    ".volta/tools",
    "Library/Application Support/OpenCoven/CovenCave/toolchains",
    "Library/pnpm",
    // Python, Ruby, Go and version managers.
    ".asdf",
    ".local/share/mise",
    ".local/share/uv",
    ".pyenv",
    ".rbenv",
    "Library/Python",
    "go/bin",
    "go/pkg",
];

/// Claude writes these outside the sandbox and every sandboxed shell sources
/// them. They may not exist until its first command.
const CLAUDE_SHELL_PATHS: &[&str] = &["session-env", "shell-snapshots"];

fn build(
    home: &Path,
    config_dir: &Path,
    granted: &[String],
    owner_paths: &[String],
) -> Result<ReadPolicy> {
    ensure!(
        home.is_absolute(),
        "writeScope cannot limit shell reads: the home folder is not an absolute path"
    );
    let home = home
        .canonicalize()
        .context("writeScope cannot limit shell reads: the home folder is unavailable")?;
    ensure!(
        home.is_dir() && home.parent().is_some(),
        "writeScope cannot limit shell reads: the home folder is not a usable directory"
    );
    let deny = rule_path(&home)?;

    let mut allow: BTreeSet<String> = granted.iter().cloned().collect();
    for path in owner_paths {
        ensure!(
            !home.starts_with(path),
            "Claude owner grants cannot make the whole home folder readable"
        );
        allow.insert(path.clone());
    }
    for tool in TOOL_PATHS {
        let path = home.join(tool);
        if is_real_path(&path) {
            allow.insert(rule_path(&path)?);
        }
    }
    // Before Claude's first run the config folder itself may be missing.
    let config_dir = config_dir
        .canonicalize()
        .unwrap_or_else(|_| match config_dir.file_name() {
            Some(name)
                if config_dir
                    .parent()
                    .is_some_and(|p| p.canonicalize().is_ok_and(|p| p == home)) =>
            {
                home.join(name)
            }
            _ => config_dir.to_path_buf(),
        });
    for name in CLAUDE_SHELL_PATHS {
        let path = config_dir.join(name);
        if path.symlink_metadata().is_err() || is_real_path(&path) {
            allow.insert(rule_path(&path)?);
        }
    }
    Ok(ReadPolicy {
        deny: vec![deny],
        allow: allow.into_iter().collect(),
    })
}

/// Exists, with no link anywhere on the way, so nobody chose its target.
fn is_real_path(path: &Path) -> bool {
    path.canonicalize().is_ok_and(|real| real == path)
}

fn rule_path(path: &Path) -> Result<String> {
    let value = path
        .to_str()
        .context("a shell read path is not UTF-8, so the sandbox cannot limit it")?;
    ensure!(
        crate::claude_write_scope::native_rule_path_is_supported(value, cfg!(windows)),
        "a shell read path contains unsupported native rule syntax"
    );
    Ok(value.to_owned())
}

#[cfg(test)]
thread_local! {
    /// The installed-Claude tests give Claude a disposable config folder.
    pub static TEST_CONFIG_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

pub fn for_launch(granted: &[String], owner_paths: &[String]) -> Result<ReadPolicy> {
    let home = dirs_next::home_dir()
        .context("writeScope cannot limit shell reads without a home folder")?;
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    #[cfg(test)]
    let config_dir = TEST_CONFIG_DIR
        .with(|dir| dir.borrow().clone())
        .or(config_dir);
    let config_dir = config_dir.unwrap_or_else(|| home.join(".claude"));
    build(&home, &config_dir, granted, owner_paths)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap().join("home");
        for dir in ["repo", "repo.worktrees/task", "private"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        Fixture { _temp: temp, home }
    }

    impl Fixture {
        fn path(&self, relative: &str) -> String {
            self.home.join(relative).to_str().unwrap().to_owned()
        }
        fn policy(&self, granted: &[&str], owner: &[String]) -> Result<ReadPolicy> {
            let granted: Vec<String> = granted.iter().map(|root| self.path(root)).collect();
            build(&self.home, &self.home.join(".claude"), &granted, owner)
        }
    }

    /// Component-wise, as the sandbox's subpath rules match.
    fn readable(policy: &ReadPolicy, path: &str) -> bool {
        !policy
            .deny
            .iter()
            .any(|deny| Path::new(path).starts_with(deny))
            || policy
                .allow
                .iter()
                .any(|allow| Path::new(path).starts_with(allow))
    }

    #[test]
    fn home_is_denied_and_only_granted_folders_are_reopened() {
        let f = fixture();
        let policy = f.policy(&["repo"], &[]).unwrap();
        assert_eq!(policy.deny, [f.home.to_str().unwrap()]);
        assert!(readable(&policy, &f.path("repo/src/main.rs")));
        for ungranted in [
            "private/notes.txt",
            "repo.worktrees/task/file",
            ".zsh_history",
            ".claude/projects/chat.jsonl",
        ] {
            assert!(!readable(&policy, &f.path(ungranted)), "{ungranted}");
        }
    }

    #[test]
    fn a_shell_can_start_before_claude_has_created_its_snapshot_folders() {
        let f = fixture();
        let policy = f.policy(&["repo"], &[]).unwrap();
        assert!(readable(
            &policy,
            &f.path(".claude/shell-snapshots/snapshot.sh")
        ));
        assert!(readable(&policy, &f.path(".claude/session-env/id/hook.sh")));
    }

    #[test]
    fn existing_tools_are_readable_but_the_credentials_beside_them_are_not() {
        let f = fixture();
        for dir in [
            ".cargo/bin",
            ".cargo/registry",
            ".rustup",
            ".local/share/claude",
        ] {
            fs::create_dir_all(f.home.join(dir)).unwrap();
        }
        fs::write(f.home.join(".gitconfig"), "").unwrap();
        let policy = f.policy(&["repo"], &[]).unwrap();
        for tool in [
            ".cargo/bin/cargo",
            ".cargo/registry/index",
            ".rustup/toolchains",
            ".local/share/claude/versions/1",
            ".gitconfig",
        ] {
            assert!(readable(&policy, &f.path(tool)), "{tool}");
        }
        for closed in [
            ".cargo/credentials.toml",
            ".npmrc",
            ".git-credentials",
            ".config/gh/hosts.yml",
            ".config/git/credentials",
            ".ssh/id_ed25519",
            ".aws/credentials",
            ".docker/config.json",
            "Library/Keychains/login.keychain-db",
        ] {
            assert!(!readable(&policy, &f.path(closed)), "{closed}");
            assert!(
                !TOOL_PATHS
                    .iter()
                    .any(|tool| Path::new(closed).starts_with(tool)),
                "{closed} is under a built-in tool path"
            );
        }
        assert!(
            !policy.allow.contains(&f.path(".nvm")),
            "absent tools are left out"
        );
    }

    /// `~/.config` can be a writable grant. A familiar that swaps a tool path
    /// for a link must not choose what the next launch can read.
    #[test]
    fn a_redirected_tool_path_opens_nothing() {
        let f = fixture();
        fs::create_dir_all(f.home.join(".config/git")).unwrap();
        fs::write(f.home.join("private/notes.txt"), "secret").unwrap();
        symlink(
            f.home.join("private/notes.txt"),
            f.home.join(".config/git/config"),
        )
        .unwrap();
        symlink(f.home.join("private"), f.home.join(".rustup")).unwrap();
        fs::create_dir_all(f.home.join(".claude")).unwrap();
        symlink(
            f.home.join("private"),
            f.home.join(".claude/shell-snapshots"),
        )
        .unwrap();
        let policy = f.policy(&["repo"], &[]).unwrap();
        for path in [".config/git/config", ".rustup", ".claude/shell-snapshots"] {
            assert!(!policy.allow.contains(&f.path(path)), "{path}");
        }
        assert!(!readable(&policy, &f.path("private/notes.txt")));
    }

    #[test]
    fn owner_paths_reopen_exactly_what_they_name() {
        let f = fixture();
        let policy = f.policy(&["repo"], &[f.path(".npmrc")]).unwrap();
        assert!(readable(&policy, &f.path(".npmrc")));
        assert!(!readable(&policy, &f.path(".npmrc-backup")));
        for wide in [f.home.clone(), f.home.parent().unwrap().to_path_buf()] {
            let error = f
                .policy(&["repo"], &[wide.to_str().unwrap().to_owned()])
                .unwrap_err();
            assert!(format!("{error:#}").contains("whole home"), "{error:#}");
        }
    }

    #[test]
    fn a_home_that_cannot_be_denied_refuses_the_launch() {
        let f = fixture();
        let granted = [f.path("repo")];
        let odd = f.home.join("odd[1]");
        fs::create_dir_all(&odd).unwrap();
        for home in [
            f.home.join("missing"),
            PathBuf::from("relative"),
            PathBuf::from("/"),
            odd,
        ] {
            assert!(
                build(&home, &home.join(".claude"), &granted, &[]).is_err(),
                "{}",
                home.display()
            );
        }
    }

    #[test]
    fn a_linked_home_is_denied_where_it_really_is() {
        let f = fixture();
        let link = f.home.parent().unwrap().join("home-link");
        symlink(&f.home, &link).unwrap();
        let policy = build(&link, &link.join(".claude"), &[f.path("repo")], &[]).unwrap();
        assert_eq!(policy.deny, [f.home.to_str().unwrap()]);
        assert!(policy.allow.contains(&f.path(".claude/shell-snapshots")));
    }
}
