use super::*;
use std::process::{Command, Stdio};

pub(super) const SUGGESTIONS: [&str; 3] =
    ["OpenCoven/coven", "zed-industries/gpui", "ratatui/ratatui"];

impl Browser {
    pub(in crate::tui::chat) fn open_project(&mut self, project: Project) {
        self.go(Tab::GitHub);
        self.notice = self.github.open(project).err().unwrap_or_default().into();
    }

    pub(in crate::tui::chat) fn project_input(&mut self, input: &str) {
        match input.trim().parse() {
            Ok(project) => self.open_project(project),
            Err(e) => self.notice = e.into(),
        }
    }

    pub(super) fn project_key(&mut self, key: K) -> bool {
        match key {
            K::Char('/' | 'o') => self.start(Mode::Project),
            K::Char('f') => self.start(Mode::Find),
            K::Char('r') if self.github.directory() => {
                self.notice = self.github.open_readme().err().unwrap_or_default().into()
            }
            K::Backspace | K::Char('[') => self.github.history(-1),
            K::Char(']') => self.github.history(1),
            K::Home => self.step(isize::MIN),
            K::End => self.step(isize::MAX),
            K::Char('w') => {
                let url = self.project_url();
                self.notice = match launch(&url) {
                    Ok(()) => format!("Opening {url}"),
                    Err(_) => format!("Open {url}"),
                };
            }
            _ => return false,
        }
        true
    }

    pub(super) fn project_url(&self) -> String {
        self.github
            .url()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{}", SUGGESTIONS[self.suggestion]))
    }
}

// Only the validated GitHub URL reaches the platform handler, never a shell.
fn launch(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("/usr/bin/open");
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = Command::new("rundll32.exe");
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut cmd = Command::new("xdg-open");
    let mut child = cmd
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
