use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use tempfile::TempDir;
use toml::{Table, Value};

use crate::{Config, Enterprise, Error, Network, Wifi, http, network, sys};

pub const CONFIG_LABEL: &str = "RDM-AUTO";
pub const CONFIG_FILE_NAME: &str = "readymade-auto.toml";
pub const BAKED_DIR: &str = "/etc/readymade-auto";
pub const FETCH_MODE_FILE: &str = "/etc/readymade-auto/fetch.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct FetchMode {
    pub url: String,

    pub cert_fingerprint: Option<String>,

    pub auth_token: Option<String>,

    #[serde(default)]
    pub wifi: Vec<Wifi>,

    pub wifi_country: Option<String>,

    #[serde(rename = "wired-8021x")]
    pub wired_8021x: Option<Enterprise>,
}

impl FetchMode {
    #[must_use]
    pub fn network(&self) -> Network {
        Network {
            wifi: self.wifi.clone(),
            wifi_country: self.wifi_country.clone(),
            wired_8021x: self.wired_8021x.clone(),
            ..Network::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Partition(PathBuf),
    Baked,
    Http(String),
    File,
}

#[derive(Debug)]
pub struct Source {
    pub origin: Origin,
    dir: PathBuf,
    mount: Option<ReadOnlyMount>,
    remote: Option<Remote>,
    fetch_network: Option<Network>,
    _staging: Option<TempDir>,
}

#[derive(Debug)]
struct Remote {
    client: reqwest::blocking::Client,
    base: reqwest::Url,
    token: Option<String>,
}

impl Source {
    pub fn locate() -> Result<Option<Self>, Error> {
        if let Some(device) = find_config_partition()? {
            let mount = ReadOnlyMount::new(&device)?;
            if mount.path().join(CONFIG_FILE_NAME).is_file() {
                return Ok(Some(Self {
                    origin: Origin::Partition(device),
                    dir: mount.path().to_owned(),
                    mount: Some(mount),
                    remote: None,
                    fetch_network: None,
                    _staging: None,
                }));
            }
            tracing::warn!(
                device = %device.display(),
                "{CONFIG_LABEL} partition has no {CONFIG_FILE_NAME}, ignoring it"
            );
        }
        if Path::new(BAKED_DIR).join(CONFIG_FILE_NAME).is_file() {
            return Ok(Some(Self::from_dir(BAKED_DIR, Origin::Baked)));
        }
        if Path::new(FETCH_MODE_FILE).is_file() {
            return Self::fetch(&read_fetch_mode(Path::new(FETCH_MODE_FILE))?).map(Some);
        }
        Ok(None)
    }

    #[must_use]
    pub fn from_file(file: &Path) -> Self {
        let dir = file.parent().unwrap_or_else(|| Path::new("."));
        Self::from_dir(dir, Origin::File)
    }

    fn from_dir(dir: impl Into<PathBuf>, origin: Origin) -> Self {
        Self {
            origin,
            dir: dir.into(),
            mount: None,
            remote: None,
            fetch_network: None,
            _staging: None,
        }
    }

    pub fn fetch(mode: &FetchMode) -> Result<Self, Error> {
        let base = reqwest::Url::parse(&mode.url)
            .map_err(|e| Error::Invalid(format!("fetch.toml: bad `url`: {e}")))?;
        let staging = tempfile::Builder::new()
            .prefix("readymade-auto-")
            .tempdir()
            .map_err(|e| sys::io("couldn't create a staging dir", e))?;
        let fetch_network = mode.network();
        let fetch_mode_dir = Path::new(FETCH_MODE_FILE)
            .parent()
            .unwrap_or_else(|| Path::new(BAKED_DIR));
        network::bring_up_in_installer(&fetch_network, fetch_mode_dir)?;
        for cert in enterprise_certs(&fetch_network) {
            let relative = safe_relative(cert)?;
            let from = fetch_mode_dir.join(relative);
            let contents =
                std::fs::read(&from).map_err(|e| Error::Read(from.display().to_string(), e))?;
            sys::write_private(&staging.path().join(relative), &contents)?;
        }
        let source = Self {
            origin: Origin::Http(mode.url.clone()),
            dir: staging.path().to_owned(),
            mount: None,
            remote: Some(Remote {
                client: http::client(mode.cert_fingerprint.as_deref())?,
                base,
                token: mode.auth_token.clone(),
            }),
            fetch_network: Some(fetch_network),
            _staging: Some(staging),
        };

        let body = source.download_url(&mode.url)?;
        sys::write_private(&source.config_path(), &body)?;
        let raw: Table = String::from_utf8_lossy(&body)
            .parse()
            .map_err(|e| Error::Parse(mode.url.clone(), e))?;
        if let Some(Value::String(secrets)) = raw.get("secrets") {
            source.download_relative(Path::new(secrets))?;
        }
        Ok(source)
    }

    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE_NAME)
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[must_use]
    pub const fn partition_mount(&self) -> Option<&ReadOnlyMount> {
        self.mount.as_ref()
    }

    // what fetch.toml used to get online, so a config without its own wifi can inherit it
    #[must_use]
    pub const fn fetch_network(&self) -> Option<&Network> {
        self.fetch_network.as_ref()
    }

    pub fn referenced_files(&self, config: &Config) -> Result<ReferencedFiles, Error> {
        let script = match &config.first_boot_script {
            Some(script) => {
                if self.remote.is_some() {
                    self.download_relative(&script.path)?;
                }
                let path = self.dir.join(&script.path);
                check_shebang(&path)?;
                Some(path)
            }
            None => None,
        };

        let mut quadlets = Vec::new();
        for pattern in &config.apps.quadlet_files {
            if self.remote.is_some() {
                if pattern.contains(['*', '?', '[']) {
                    return Err(Error::Invalid(format!(
                        "apps.quadlet-files: `{pattern}` is a glob, which can't be listed over HTTP. name each file instead"
                    )));
                }
                self.download_relative(Path::new(pattern))?;
            }
            let full = self.dir.join(pattern);
            let full = full.to_string_lossy();
            let matches: Vec<_> = glob::glob(&full)
                .map_err(|e| Error::Invalid(format!("apps.quadlet-files: `{pattern}`: {e}")))?
                .filter_map(Result::ok)
                .filter(|p| p.is_file())
                .collect();
            if matches.is_empty() {
                return Err(Error::Invalid(format!(
                    "apps.quadlet-files: `{pattern}` doesn't match any file"
                )));
            }
            quadlets.extend(matches);
        }
        let mut certs = Vec::new();
        for cert in enterprise_certs(&config.network) {
            {
                self.download_relative(cert)?;
                let path = self.dir.join(safe_relative(cert)?);
                if !path.is_file() {
                    return Err(Error::Invalid(format!(
                        "802.1X cert `{}` isn't next to the config",
                        cert.display()
                    )));
                }
                certs.push(path);
            }
        }
        Ok(ReferencedFiles {
            script,
            quadlets,
            certs,
        })
    }

    fn download_relative(&self, relative: &Path) -> Result<(), Error> {
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        let relative = safe_relative(relative)?;
        let url = remote
            .base
            .join(&relative.to_string_lossy())
            .map_err(|e| Error::Invalid(format!("`{}`: {e}", relative.display())))?;
        let body = self.download_url(url.as_str())?;
        sys::write_private(&self.dir.join(relative), &body)
    }

    fn download_url(&self, url: &str) -> Result<Vec<u8>, Error> {
        let remote = self
            .remote
            .as_ref()
            .ok_or_else(|| Error::Invalid("not an HTTP source".to_owned()))?;
        let response = http::send_with_retries(&format!("fetching {url}"), || {
            http::with_auth(remote.client.get(url), remote.token.as_deref())
        })?;
        response
            .bytes()
            .map(|b| b.to_vec())
            .map_err(|e| Error::Http(format!("reading {url}: {e}")))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReferencedFiles {
    pub script: Option<PathBuf>,
    pub quadlets: Vec<PathBuf>,
    pub certs: Vec<PathBuf>,
}

pub fn enterprise_certs(network: &Network) -> impl Iterator<Item = &PathBuf> {
    (network.wifi.iter())
        .filter_map(|wifi| wifi.enterprise.as_ref())
        .chain(network.wired_8021x.as_ref())
        .flat_map(|login| [&login.ca_cert, &login.client_cert, &login.private_key])
        .flatten()
}

pub fn read_fetch_mode(path: &Path) -> Result<FetchMode, Error> {
    let name = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|e| Error::Read(name.clone(), e))?;
    let mode: FetchMode = toml::from_str(&text).map_err(|e| Error::Parse(name, e))?;
    if let Some(fingerprint) = &mode.cert_fingerprint {
        http::parse_fingerprint(fingerprint)?;
    }
    crate::validate_wifi(
        &mode.wifi,
        mode.wifi_country.as_deref(),
        mode.wired_8021x.as_ref(),
        "fetch.toml",
    )?;
    Ok(mode)
}

// keeps a config from reaching outside its own directory
fn safe_relative(path: &Path) -> Result<&Path, Error> {
    if path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        Ok(path)
    } else {
        Err(Error::Invalid(format!(
            "`{}` must be a relative path inside the config directory",
            path.display()
        )))
    }
}

fn check_shebang(path: &Path) -> Result<(), Error> {
    let head = std::fs::read(path).map_err(|e| Error::Read(path.display().to_string(), e))?;
    if head.starts_with(b"#!") {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "first-boot-script `{}` needs a shebang (`#!/bin/sh` or similar)",
            path.display()
        )))
    }
}

pub fn find_config_partition() -> Result<Option<PathBuf>, Error> {
    let mut enumerator = udev::Enumerator::new().map_err(Error::Udev)?;
    enumerator.match_subsystem("block").map_err(Error::Udev)?;
    let mut found: Vec<(PathBuf, PathBuf)> = enumerator
        .scan_devices()
        .map_err(Error::Udev)?
        .filter(|dev| {
            dev.property_value("ID_FS_LABEL")
                .is_some_and(|label| label.to_string_lossy().eq_ignore_ascii_case(CONFIG_LABEL))
        })
        .filter_map(|dev| {
            let node = dev.devnode()?.to_owned();
            let disk = dev
                .parent_with_subsystem_devtype("block", "disk")
                .ok()
                .flatten()
                .map_or_else(|| dev.syspath().to_owned(), |d| d.syspath().to_owned());
            Some((node, disk))
        })
        .collect();

    // a disk flashed earlier can still have its own RDM-AUTO, so the boot media wins
    if found.len() > 1 {
        let media = crate::matching::boot_media_disks();
        let on_media: Vec<_> = found
            .iter()
            .filter(|(_, disk)| media.contains(disk))
            .cloned()
            .collect();
        if !on_media.is_empty() {
            found = on_media;
        }
    }
    match found.as_slice() {
        [] => Ok(None),
        [(node, _)] => Ok(Some(node.clone())),
        several => Err(Error::Invalid(format!(
            "found several {CONFIG_LABEL} partitions ({}), unplug all but one",
            several
                .iter()
                .map(|(node, _)| node.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[derive(Debug)]
pub struct ReadOnlyMount {
    device: PathBuf,
    dir: TempDir,
}

impl ReadOnlyMount {
    pub fn new(device: &Path) -> Result<Self, Error> {
        let dir = tempfile::Builder::new()
            .prefix("rdm-auto-")
            .tempdir()
            .map_err(|e| sys::io("couldn't create a mountpoint", e))?;
        sys::run(
            Command::new("mount")
                .args(["-o", "ro,nosuid,nodev,noexec"])
                .arg(device)
                .arg(dir.path()),
        )?;
        Ok(Self {
            device: device.to_owned(),
            dir,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    #[must_use]
    pub fn device(&self) -> &Path {
        &self.device
    }

    pub fn remount_rw(&self) -> Result<(), Error> {
        sys::run(
            Command::new("mount")
                .args(["-o", "remount,rw"])
                .arg(self.path()),
        )
        .map(drop)
    }
}

impl Drop for ReadOnlyMount {
    fn drop(&mut self) {
        if let Err(e) = sys::run(Command::new("umount").arg(self.dir.path())) {
            tracing::warn!("couldn't unmount {}: {e}", self.device.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_mode_rejects_unknown_keys() {
        toml::from_str::<FetchMode>("url = \"https://x\"\nauth-tokn = \"t\"").unwrap_err();
        let mode: FetchMode =
            toml::from_str("url = \"https://x/readymade-auto.toml\"\nauth-token = \"t\"").unwrap();
        assert_eq!(mode.auth_token.as_deref(), Some("t"));
    }

    #[test]
    fn relative_paths_stay_inside() {
        safe_relative(Path::new("quadlets/web.container")).unwrap();
        safe_relative(Path::new("../etc/shadow")).unwrap_err();
        safe_relative(Path::new("/etc/shadow")).unwrap_err();
    }

    #[test]
    fn quadlet_globs_expand_relative_to_the_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("quadlets")).unwrap();
        std::fs::write(dir.path().join("quadlets/a.container"), "").unwrap();
        std::fs::write(dir.path().join("quadlets/b.container"), "").unwrap();
        std::fs::write(dir.path().join("boot.sh"), "#!/bin/sh\n").unwrap();
        let source = Source::from_dir(dir.path(), Origin::File);
        let table: Table = r#"
            version = 1
            system.hostname = "x"
            apps.quadlet-files = ["quadlets/*.container"]
            first-boot-script.path = "boot.sh"
        "#
        .parse()
        .unwrap();
        let (config, _) = crate::resolve(table, &crate::MachineFacts::default()).unwrap();
        let files = source.referenced_files(&config).unwrap();
        assert_eq!(files.quadlets.len(), 2);
        assert!(files.script.is_some());
    }

    #[test]
    fn script_without_shebang_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("boot.sh"), "echo hi\n").unwrap();
        check_shebang(&dir.path().join("boot.sh")).unwrap_err();
    }
}
