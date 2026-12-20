use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::process::Command;

use crate::Error;

pub fn run(command: &mut Command) -> Result<String, Error> {
    let shown = format!("{command:?}");
    let output = command.output().map_err(|e| Error::Command {
        command: shown.clone(),
        detail: e.to_string(),
    })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Command {
            command: shown,
            detail: format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        })
    }
}

pub fn io<S: Into<String>>(what: S, source: std::io::Error) -> Error {
    Error::Io {
        what: what.into(),
        source,
    }
}

pub fn create_private_dir(dir: &Path) -> Result<(), Error> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| io(format!("couldn't create {}", dir.display()), e))
}

pub fn write_private(path: &Path, contents: &[u8]) -> Result<(), Error> {
    write_with_mode(path, contents, 0o600)
}

pub fn write_with_mode(path: &Path, contents: &[u8], mode: u32) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let what = || format!("couldn't write {}", path.display());
    // remove first so the mode applies even if the file was already there
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(what(), e)),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|e| io(what(), e))?;
    file.write_all(contents).map_err(|e| io(what(), e))?;
    file.sync_all().map_err(|e| io(what(), e))
}
