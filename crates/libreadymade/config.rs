#![allow(clippy::str_to_string, clippy::missing_errors_doc)]
use crate::backend::postinstall::Module;
use crate::backend::provisioners::disk::{manual::Manual, repart::Repart};
use crate::backend::provisioners::filesystem::{Bootc, Copy};
use crate::backend::provisioners::{DiskProvisioner, FileSystemProvisioner};
use crate::consts::{LIVE_BASE, ROOTFS_BASE, repart_dir};
use crate::playbook::{EncryptionConfig, Playbook};
use crate::prelude::*;
use serde_valid::{Validate, toml::FromTomlStr};

#[cfg(not(debug_assertions))]
const DEFAULT_CFG_PATH: &str = "/etc/readymade.toml";

#[cfg(debug_assertions)]
const DEFAULT_CFG_PATH: &str = "crates/libreadymade/templates/ultramarine.toml";

#[derive(Deserialize, Serialize, Default, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CopyMode {
    #[default]
    Repart,
    Bootc,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstallationType {
    WholeDisk,
    DualBoot(u64),
    ChromebookInstall,
    Custom,
}

#[derive(Deserialize, Serialize, Validate, Default, Debug, Clone, PartialEq, Eq)]
pub struct Install {
    #[validate(min_items = 1)]
    pub allowed_installtypes: Vec<InstallationType>,
    #[serde(default)]
    pub copy_mode: CopyMode,
    pub bootc_imgref: Option<String>,
    pub bootc_target_imgref: Option<String>,
    #[serde(default)]
    pub bootc_enforce_sigpolicy: bool,
    pub bootc_kargs: Option<Vec<String>>,
    pub bootc_args: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct Distro {
    pub name: String,
    #[serde(default = "_default_icon")]
    pub icon: String,
    #[serde(default)]
    pub bios_support: bool,
}

fn _default_icon() -> String {
    "fedora-logo-icon".into()
}

#[derive(Deserialize, Serialize, Validate, Default, Debug, Clone, PartialEq, Eq)]
pub struct ReadymadeConfig {
    #[serde(default)]
    pub no_langpage: bool,
    pub distro: Distro,
    pub install: Install,
    pub postinstall: Vec<Module>,
    #[serde(rename = "bento")]
    pub bentos: [Bento; 3],
}

#[derive(Deserialize, Serialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct Bento {
    pub title: String,
    pub desc: String,
    pub link: String,
    pub icon: String,
}

impl ReadymadeConfig {
    pub fn to_playbook(&self, choices: InstallChoices) -> Result<Playbook> {
        let InstallChoices {
            installation_type,
            destination_disk,
            encryption,
            custom_mounts,
        } = choices;

        if matches!(installation_type, InstallationType::DualBoot(_)) {
            bail!("Dual boot installation is not wired into the new playbook flow yet");
        }

        let (disk_provisioner, filesystem_provisioner) = match installation_type {
            InstallationType::Custom => {
                let mounts = custom_mounts
                    .filter(|mounts| !mounts.0.is_empty())
                    .ok_or_eyre(
                        "Custom installation selected but no mount targets were configured",
                    )?;
                (
                    DiskProvisioner::Manual(Manual { mounts }),
                    Some(match self.install.copy_mode {
                        CopyMode::Bootc => FileSystemProvisioner::Bootc(self.bootc_provisioner()?),
                        CopyMode::Repart => FileSystemProvisioner::Copy(Copy {
                            copy_source: determine_copy_source(),
                        }),
                    }),
                )
            }
            InstallationType::WholeDisk | InstallationType::ChromebookInstall => {
                match self.install.copy_mode {
                    CopyMode::Bootc => (
                        DiskProvisioner::Repart(Repart {
                            directory: installation_type.cfgdir(true),
                            copy_source: None,
                        }),
                        Some(FileSystemProvisioner::Bootc(self.bootc_provisioner()?)),
                    ),
                    CopyMode::Repart => (
                        DiskProvisioner::Repart(Repart {
                            directory: installation_type.cfgdir(false),
                            copy_source: Some(PathBuf::from(determine_copy_source())),
                        }),
                        None,
                    ),
                }
            }
            InstallationType::DualBoot(_) => unreachable!(),
        };

        Ok(Playbook {
            destination_disk,
            encryption,
            disk_provisioner,
            filesystem_provisioner,
            postinstall: self.postinstall.clone(),
        })
    }

    fn bootc_provisioner(&self) -> Result<Bootc> {
        Ok(Bootc {
            imgref: self.to_bootc_copy_source().ok_or_eyre(
                "Bootc copy mode selected but no source image reference is configured",
            )?,
            target_imgref: self.to_bootc_target_copy_source(),
            enforce_sigpolicy: self.install.bootc_enforce_sigpolicy,
            kargs: self.install.bootc_kargs.clone().unwrap_or_default(),
            args: self.install.bootc_args.clone().unwrap_or_default(),
        })
    }

    #[must_use]
    pub fn to_bootc_copy_source(&self) -> Option<String> {
        let s = self.install.bootc_imgref.clone();
        s.filter(|_| self.install.copy_mode == CopyMode::Bootc)
            .or_else(|| std::env::var("COPY_SOURCE").ok())
    }
    #[must_use]
    pub fn to_bootc_target_copy_source(&self) -> Option<String> {
        let s = self.install.bootc_target_imgref.clone();
        s.filter(|_| self.install.copy_mode == CopyMode::Bootc)
            .or_else(|| std::env::var("TARGET_COPY_SOURCE").ok())
    }
}

impl InstallationType {
    #[must_use]
    pub fn cfgdir(&self, is_bootc: bool) -> PathBuf {
        match self {
            Self::ChromebookInstall => repart_dir().join("chromebookinstall"),
            Self::WholeDisk if is_bootc => repart_dir().join("bootcwholedisk"),
            Self::WholeDisk => repart_dir().join("wholedisk"),
            Self::DualBoot(_) => repart_dir().join("dualboot"),
            Self::Custom => unreachable!("custom installs do not use repart templates"),
        }
    }
}

/// # Errors
/// - cannot read config file
#[allow(clippy::module_name_repetitions)]
#[tracing::instrument]
pub fn get_cfg() -> Result<ReadymadeConfig> {
    let path = std::env::var("READYMADE_CONFIG");
    match &path {
        Err(std::env::VarError::NotUnicode(s)) => {
            tracing::error!(
                ?s,
                "Cannot parse READYMADE_CONFIG due to invalid unicode; falling back to {DEFAULT_CFG_PATH}"
            );
        }
        Ok(p) => tracing::debug!("Using READYMADE_CONFIG={p}"),
        Err(std::env::VarError::NotPresent) => tracing::trace!("Using {DEFAULT_CFG_PATH}"),
    }
    let path = path.as_deref().unwrap_or(DEFAULT_CFG_PATH);
    let toml = std::fs::read_to_string(path)
        .map_err(|e| eyre!("Cannot read config file at {path:?}").wrap_err(e))?;
    Ok(ReadymadeConfig::from_toml_str(&toml)?)
}

#[derive(Debug, Clone)]
pub struct InstallChoices {
    pub installation_type: InstallationType,
    pub destination_disk: PathBuf,
    pub encryption: Option<EncryptionConfig>,
    pub custom_mounts: Option<Mounts>,
}

#[must_use]
pub fn determine_copy_source() -> String {
    const FALLBACK: &str = "/mnt/live-base";

    std::env::var("REPART_COPY_SOURCE").unwrap_or_else(|_| {
        if std::fs::metadata(ROOTFS_BASE).is_ok_and(|m| m.is_dir()) {
            tracing::info!("Using {ROOTFS_BASE} as copy source");
            ROOTFS_BASE.to_owned()
        } else {
            match mount_live_base(LIVE_BASE) {
                Ok(path) => {
                    let path = path.to_string_lossy().to_string();
                    tracing::info!("Mounted live-base at {path}");
                    path
                }
                Err(err) => {
                    tracing::warn!(
                        "Failed to mount `{LIVE_BASE}`, using `{FALLBACK}` as copy source anyway... ({err})"
                    );
                    FALLBACK.to_owned()
                }
            }
        }
    })
}

fn mount_live_base(dev: &str) -> std::io::Result<PathBuf> {
    const MOUNTPOINT: &str = "/mnt/live-base";
    std::fs::create_dir_all(MOUNTPOINT)?;
    let status = Command::new("mount").arg(dev).arg(MOUNTPOINT).status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "mount returned status {status}"
        )));
    }
    Ok(Path::new(MOUNTPOINT).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_cfg() {
        assert_eq!(
            ReadymadeConfig::from_toml_str(
                r#"
                [distro]
                name = "Ultramarine Linux"

                [install]
                allowed_installtypes = ["chromebookinstall"]
                copy_mode = "bootc"

                [[bento]]
                title = "bento1"
                desc = "bento1-desc"
                link = "https://wiki.ultramarine-linux.org/en/welcome/"
                icon = "explore-symbolic"

                [[bento]]
                title = "bento2"
                desc = "bento2-desc"
                link = "https://wiki.ultramarine-linux.org/en/community/community/"
                icon = "chat-symbolic"

                [[bento]]
                title = "bento3"
                desc = "bento3-desc"
                link = "https://wiki.ultramarine-linux.org/en/contributing/contributorguide/"
                icon = "applications-development-symbolic"

                [[postinstall]]
                module = "GRUB2"

                [[postinstall]]
                module = "CleanupBoot"

                [[postinstall]]
                module = "ReinstallKernel"

                [[postinstall]]
                module = "Dracut"

                [[postinstall]]
                module = "PrepareFedora"

                [[postinstall]]
                module = "SELinux"
                "#
            )
            .unwrap(),
            ReadymadeConfig {
                no_langpage: false,
                distro: Distro {
                    name: "Ultramarine Linux".into(),
                    icon: "fedora-logo-icon".into(),
                    bios_support: false,
                },
                install: Install {
                    allowed_installtypes: vec![InstallationType::ChromebookInstall],
                    copy_mode: CopyMode::Bootc,
                    bootc_imgref: None,
                    bootc_target_imgref: None,
                    bootc_enforce_sigpolicy: false,
                    bootc_kargs: None,
                    bootc_args: None,
                },
                postinstall: vec![
                    crate::backend::postinstall::grub2::GRUB2.into(),
                    crate::backend::postinstall::cleanup_boot::CleanupBoot.into(),
                    crate::backend::postinstall::reinstall_kernel::ReinstallKernel.into(),
                    crate::backend::postinstall::dracut::Dracut.into(),
                    crate::backend::postinstall::prepare_fedora::PrepareFedora.into(),
                    crate::backend::postinstall::selinux::SELinux.into(),
                ],
                bentos: [
                    Bento {
                        title: "bento1".into(),
                        desc: "bento1-desc".into(),
                        link: "https://wiki.ultramarine-linux.org/en/welcome/".to_owned(),
                        icon: "explore-symbolic".into()
                    },
                    Bento {
                        title: "bento2".into(),
                        desc: "bento2-desc".into(),
                        link: "https://wiki.ultramarine-linux.org/en/community/community/"
                            .to_owned(),
                        icon: "chat-symbolic".into()
                    },
                    Bento {
                        title: "bento3".into(),
                        desc: "bento3-desc".into(),
                        link:
                            "https://wiki.ultramarine-linux.org/en/contributing/contributorguide/"
                                .to_owned(),
                        icon: "applications-development-symbolic".into(),
                    },
                ]
            },
        );
    }
}
