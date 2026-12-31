//! Preserve the filesystem meaning of the reviewed arguments. The script
//! enumerates workspace names without following links, but reads journal
//! entries and the board by name.
use super::*;

impl Invocation {
    pub(super) fn check_paths(&self) -> Result<()> {
        let [_, journal, workspace, board] = &self.args;
        let root = Path::new(journal);
        ensure!(
            root.is_dir() && root.canonicalize()?.as_os_str() == root.as_os_str(),
            "journal requires a canonical directory"
        );
        for item in std::fs::read_dir(root)? {
            let entry = item?;
            if entry.path().extension().is_some_and(|ext| ext == "md") {
                ensure!(
                    entry.file_type()?.is_file(),
                    "journal entry is not a regular file"
                );
            }
        }
        if workspace != "-" {
            let path = Path::new(workspace);
            ensure!(
                path.is_dir() && path.canonicalize()?.as_os_str() == path.as_os_str(),
                "invalid workspace root"
            );
        }
        if board != "-" {
            let path = Path::new(board);
            let scripts = Path::new(&self.script)
                .parent()
                .and_then(Path::parent)
                .context("missing Cave root")?;
            ensure!(
                path == scripts.join("board.json")
                    && scripts.canonicalize()?.as_os_str() == scripts.as_os_str(),
                "wrong Cave board"
            );
            match path.symlink_metadata() {
                Ok(meta) => ensure!(meta.is_file(), "invalid board"),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        let script = Path::new(&self.script);
        ensure!(
            script.canonicalize()?.as_os_str() == script.as_os_str(),
            "journal script path changed"
        );
        Ok(())
    }
}
