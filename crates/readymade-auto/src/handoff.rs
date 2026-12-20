use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::fetch::{CONFIG_FILE_NAME, ReferencedFiles};
use crate::{Error, Resolved, sys};

pub const STATE_DIR: &str = "/var/lib/readymade-auto";
// user files keep their original relative paths under here, so first boot loads the config
// exactly like the installer did, globs and all, without the USB
pub const FILES_DIR: &str = "files";
pub const INSTALL_RECORD: &str = "install.toml";
pub const APPLIED: &str = "applied.toml";
pub const DONE_STAMP: &str = "done";

// left in, first boot would look for a secrets file that's already merged, or fail
// require-host-match with no [[host]] left to match
const RESOLVE_ONLY_KEYS: &[&str] = &["secrets", "require-host-match", "host"];
const SECRET_KEYS: &[&str] = &[
    "password-hash",
    "auth-token",
    "secrets",
    "password",
    "private-key-password",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct InstallRecord {
    pub matched_host: Option<usize>,
    pub target_disk: Option<PathBuf>,
    #[serde(default)]
    pub data_disks: Vec<PreparedDataDisk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PreparedDataDisk {
    pub uuid: String,
    pub filesystem: String,
    pub mount: PathBuf,
}

#[must_use]
pub fn handoff_table(merged: &Table) -> Table {
    let mut table = merged.clone();
    for key in RESOLVE_ONLY_KEYS {
        table.remove(*key);
    }
    table
}

#[must_use]
pub fn redacted(merged: &Table) -> Table {
    fn strip(table: &mut Table) {
        for key in SECRET_KEYS {
            table.remove(*key);
        }
        for (_, value) in &mut *table {
            strip_value(value);
        }
    }
    fn strip_value(value: &mut Value) {
        match value {
            Value::Table(table) => strip(table),
            Value::Array(items) => items.iter_mut().for_each(strip_value),
            _ => {}
        }
    }
    let mut table = handoff_table(merged);
    strip(&mut table);
    table
}

pub fn stage(
    state_dir: &Path,
    source_dir: &Path,
    resolved: &Resolved,
    files: &ReferencedFiles,
    record: &InstallRecord,
) -> Result<(), Error> {
    sys::create_private_dir(state_dir)?;
    let files_dir = state_dir.join(FILES_DIR);
    let config = toml::to_string(&handoff_table(&resolved.merged))
        .map_err(|e| Error::Invalid(format!("couldn't serialize the resolved config: {e}")))?;
    sys::write_private(&files_dir.join(CONFIG_FILE_NAME), config.as_bytes())?;

    if let Some(script) = &files.script {
        copy_into(source_dir, script, &files_dir, 0o700)?;
    }
    for quadlet in &files.quadlets {
        copy_into(source_dir, quadlet, &files_dir, 0o600)?;
    }
    for cert in &files.certs {
        copy_into(source_dir, cert, &files_dir, 0o600)?;
    }

    let record = toml::to_string(record)
        .map_err(|e| Error::Invalid(format!("couldn't serialize install.toml: {e}")))?;
    sys::write_private(&state_dir.join(INSTALL_RECORD), record.as_bytes())
}

fn copy_into(source_dir: &Path, file: &Path, dest_dir: &Path, mode: u32) -> Result<(), Error> {
    let relative = file.strip_prefix(source_dir).map_err(|_| {
        Error::Invalid(format!(
            "`{}` is outside the config directory",
            file.display()
        ))
    })?;
    let contents = std::fs::read(file).map_err(|e| Error::Read(file.display().to_string(), e))?;
    sys::write_with_mode(&dest_dir.join(relative), &contents, mode)
}

pub fn read_record(state_dir: &Path) -> Result<InstallRecord, Error> {
    let path = state_dir.join(INSTALL_RECORD);
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|e| Error::Parse(path.display().to_string(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(InstallRecord::default()),
        Err(e) => Err(Error::Read(path.display().to_string(), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MachineFacts;

    fn resolved() -> Resolved {
        let table: Table = r#"
            version = 1
            secrets = "secrets.toml"
            require-host-match = true
            system.hostname = "base"
            root = { allow-login = true, password-hash = "$y$abc" }
            users = [{ name = "a", password-hash = "$y$def", ssh-keys = ["k"] }]
            notify-when-done = { url = "https://x", auth-token = "tok" }
            network.wifi = [{ ssid = "corp", enterprise = { method = "peap", identity = "a", password = "wifipass" } }]
            network.wired-8021x = { method = "tls", identity = "d", client-cert = "d.p12", private-key-password = "keypass" }
            first-boot-script.path = "scripts/boot.sh"
            [[host]]
            match.mac = "00:*"
            system.hostname = "matched"
        "#
        .parse()
        .unwrap();
        let facts = MachineFacts {
            macs: vec!["00:11:22:33:44:55".into()],
            serial: None,
        };
        crate::resolve_table(table, &facts).unwrap()
    }

    #[test]
    fn handoff_drops_resolve_only_keys_and_reloads() {
        let table = handoff_table(&resolved().merged);
        assert!(!table.contains_key("secrets"));
        assert!(!table.contains_key("require-host-match"));
        assert!(!table.contains_key("host"));
        let (config, _) = crate::resolve(table, &MachineFacts::default()).unwrap();
        assert_eq!(config.system.hostname, "matched");
        assert_eq!(config.root.password_hash.as_deref(), Some("$y$abc"));
    }

    #[test]
    fn applied_has_no_secrets() {
        let text = toml::to_string(&redacted(&resolved().merged)).unwrap();
        assert!(!text.contains("$y$"), "{text}");
        assert!(!text.contains("tok"), "{text}");
        assert!(!text.contains("wifipass"), "{text}");
        assert!(!text.contains("keypass"), "{text}");
        assert!(text.contains("corp"), "{text}");
        assert!(!text.contains("secrets"), "{text}");
        assert!(text.contains("matched"), "{text}");
    }

    #[test]
    fn stage_keeps_relative_paths_and_modes() {
        use std::os::unix::fs::PermissionsExt;

        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("scripts")).unwrap();
        let script = source.path().join("scripts/boot.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let target = tempfile::tempdir().unwrap();
        let state = target.path().join("var/lib/readymade-auto");
        let files = ReferencedFiles {
            script: Some(script),
            quadlets: Vec::new(),
            certs: Vec::new(),
        };
        let record = InstallRecord {
            matched_host: Some(0),
            target_disk: Some("/dev/nvme0n1".into()),
            data_disks: Vec::new(),
        };
        stage(&state, source.path(), &resolved(), &files, &record).unwrap();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join("files").join(CONFIG_FILE_NAME)), 0o600);
        assert_eq!(mode(&state.join("files/scripts/boot.sh")), 0o700);
        assert_eq!(read_record(&state).unwrap(), record);

        let reloaded = crate::load(
            &state.join("files").join(CONFIG_FILE_NAME),
            &MachineFacts::default(),
        )
        .unwrap()
        .0;
        assert_eq!(reloaded.system.hostname, "matched");
    }
}
