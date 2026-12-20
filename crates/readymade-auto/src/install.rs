use std::path::{Path, PathBuf};
use std::process::Command;

use libreadymade::backend::mounts::Mounts;
use libreadymade::backend::provisioners::DiskProvisioner;
use libreadymade::config::{CopyMode, InstallChoices, InstallationType, ReadymadeConfig};
use libreadymade::playbook::{Playbook, PlaybookProgress};
use tempfile::TempDir;

use crate::fetch::Source;
use crate::handoff::{self, InstallRecord, PreparedDataDisk};
use crate::matching::{self, ResolvedDisks};
use crate::{
    Config, DataDisk, Encryption, Error, Filesystem, HostSelection, Resolved, Storage, Swap,
    SystemType, parse_size, sys,
};

#[derive(Debug)]
pub struct Plan {
    pub playbook: Playbook,
    pub repart_dir: Option<TempDir>, // the playbook points in here, so it has to outlive the run
}

pub fn plan(config: &Config, distro: &ReadymadeConfig, target: PathBuf) -> Result<Plan, Error> {
    let install = config
        .install
        .as_ref()
        .ok_or_else(|| Error::Invalid("there's no [install] section".to_owned()))?;
    if config.storage.encryption == Encryption::Tpm {
        return Err(Error::Invalid(
            "`storage.encryption = \"tpm\"` isn't supported yet: libreadymade can't open a TPM-only LUKS volume during install".to_owned(),
        ));
    }

    let mut distro = distro.clone();
    match install.system_type {
        SystemType::Normal => {
            distro.install.copy_mode = CopyMode::Bootc;
            if let Some(image) = &install.image {
                distro.install.bootc_imgref = Some(image.clone());
            }
        }
        SystemType::Mutable => distro.install.copy_mode = CopyMode::Repart,
    }

    let mut playbook = distro
        .to_playbook(InstallChoices {
            installation_type: InstallationType::WholeDisk,
            destination_disk: target,
            encryption: None,
            custom_mounts: None,
        })
        .map_err(|e| Error::Invalid(format!("{e:#}")))?;

    let repart_dir = match &mut playbook.disk_provisioner {
        DiskProvisioner::Repart(repart) => {
            let generated = customize_repart(&repart.directory, &config.storage)?;
            if let Some(dir) = &generated {
                dir.path().clone_into(&mut repart.directory);
            }
            generated
        }
        DiskProvisioner::Manual(_) => None,
    };
    Ok(Plan {
        playbook,
        repart_dir,
    })
}

pub fn customize_repart(template_dir: &Path, storage: &Storage) -> Result<Option<TempDir>, Error> {
    // stock layouts keep using the distro's files untouched
    if storage.filesystem == Filesystem::Btrfs && storage.swap != Swap::Partition {
        return Ok(None);
    }
    let dir = tempfile::Builder::new()
        .prefix("readymade-auto-repart-")
        .tempdir()
        .map_err(|e| sys::io("couldn't create the repart dir", e))?;

    let entries = std::fs::read_dir(template_dir)
        .map_err(|e| Error::Read(template_dir.display().to_string(), e))?;
    let mut saw_root = false;
    for entry in entries {
        let entry = entry.map_err(|e| Error::Read(template_dir.display().to_string(), e))?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "conf") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Error::Read(path.display().to_string(), e))?;
        let text = if is_root_partition(&text) {
            saw_root = true;
            with_root_filesystem(&text, storage.filesystem)
        } else {
            text
        };
        std::fs::write(dir.path().join(entry.file_name()), text)
            .map_err(|e| sys::io("couldn't write a repart definition", e))?;
    }
    if !saw_root {
        return Err(Error::Invalid(format!(
            "{} has no root partition definition",
            template_dir.display()
        )));
    }

    if storage.swap == Swap::Partition {
        let size = parse_size(
            storage.swap_size.as_deref().unwrap_or_default(),
            "storage.swap-size",
        )?;
        // named to sort after root, bc libreadymade maps mounts to partitions by index
        // no fstab entry needed, systemd-gpt-auto-generator turns it on at boot
        let swap = format!(
            "[Partition]\nType=swap\nFormat=swap\nLabel=swap\nSizeMinBytes={size}\nSizeMaxBytes={size}\n"
        );
        std::fs::write(dir.path().join("90-readymade-auto-swap.conf"), swap)
            .map_err(|e| sys::io("couldn't write the swap definition", e))?;
    }
    Ok(Some(dir))
}

fn is_root_partition(definition: &str) -> bool {
    definition.lines().any(|line| {
        line.trim()
            .strip_prefix("Type=")
            .is_some_and(|kind| kind.trim().starts_with("root"))
    })
}

fn with_root_filesystem(definition: &str, filesystem: Filesystem) -> String {
    const BTRFS_ONLY: &[&str] = &[
        "Format",
        "Subvolumes",
        "DefaultSubvolume",
        "MountPoint",
        "Compression",
        "CompressionLevel",
    ];
    if filesystem == Filesystem::Btrfs {
        return definition.to_owned();
    }
    let mut out = String::new();
    for line in definition.lines() {
        let key = line.split('=').next().unwrap_or_default().trim();
        if !BTRFS_ONLY.contains(&key) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("Format=");
    out.push_str(filesystem_name(filesystem));
    out.push_str("\nMountPoint=/:defaults\n");
    out
}

#[must_use]
pub const fn filesystem_name(filesystem: Filesystem) -> &'static str {
    match filesystem {
        Filesystem::Btrfs => "btrfs",
        Filesystem::Xfs => "xfs",
        Filesystem::Ext4 => "ext4",
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub disks: ResolvedDisks,
    pub record: InstallRecord,
}

pub fn run(
    source: &Source,
    resolved: &Resolved,
    distro: &ReadymadeConfig,
) -> Result<Outcome, Error> {
    let config = &resolved.config;
    let files = source.referenced_files(config)?;
    let disks = matching::resolve_disks(config, &matching::block_devices()?)?;
    let target = disks
        .target
        .clone()
        .ok_or_else(|| Error::Invalid("there's no [install] section".to_owned()))?;
    tracing::info!(target = %target.display(), data = ?disks.data, "disks picked");

    let plan = plan(config, distro, target.clone())?;
    let mounts = play(&plan.playbook)?;
    drop(plan.repart_dir);

    let data_disks = config
        .data_disks
        .iter()
        .zip(&disks.data)
        .map(|(disk, device)| format_data_disk(disk, device))
        .collect::<Result<_, _>>()?;
    let record = InstallRecord {
        matched_host: match resolved.selection {
            HostSelection::Base => None,
            HostSelection::Host(i) => Some(i),
        },
        target_disk: Some(stable_disk_path(&target)),
        data_disks,
    };

    with_target_mounted(&mounts, |root| {
        let state_dir = target_state_dir(root)?;
        handoff::stage(&state_dir, source.dir(), resolved, &files, &record)
    })?;
    Ok(Outcome { disks, record })
}

fn play(playbook: &Playbook) -> Result<Mounts, Error> {
    let (tx, rx) = Playbook::channel();
    let logger = std::thread::spawn(move || {
        for progress in rx {
            match progress {
                PlaybookProgress::Stage(stage) => tracing::info!("{stage}"),
                PlaybookProgress::StageProgress(detail) => tracing::info!("  {detail}"),
                PlaybookProgress::PostModule(module, i, total) => {
                    tracing::info!("postinstall {}/{total}: {module}", i + 1);
                }
            }
        }
    });
    let result = playbook.play(tx);
    _ = logger.join();
    result.map_err(|e| Error::Invalid(format!("install failed: {e:?}")))
}

fn format_data_disk(disk: &DataDisk, device: &Path) -> Result<PreparedDataDisk, Error> {
    let uuid = uuid::Uuid::new_v4().to_string();
    let mut mkfs = match disk.filesystem {
        Filesystem::Btrfs => {
            let mut c = Command::new("mkfs.btrfs");
            c.args(["-f", "-U", &uuid]);
            c
        }
        Filesystem::Xfs => {
            let mut c = Command::new("mkfs.xfs");
            c.args(["-f", "-m", &format!("uuid={uuid}")]);
            c
        }
        Filesystem::Ext4 => {
            let mut c = Command::new("mkfs.ext4");
            c.args(["-F", "-U", &uuid]);
            c
        }
    };
    // wipefs first so old RAID/LVM signatures can't make udev grab the disk after reboot
    sys::run(
        Command::new("wipefs")
            .args(["--all", "--force"])
            .arg(device),
    )?;
    sys::run(mkfs.arg(device))?;
    Ok(PreparedDataDisk {
        uuid,
        filesystem: filesystem_name(disk.filesystem).to_owned(),
        mount: disk.mount.clone(),
    })
}

fn with_target_mounted<T>(
    mounts: &Mounts,
    f: impl FnOnce(&Path) -> Result<T, Error>,
) -> Result<T, Error> {
    let root = tempfile::tempdir().map_err(|e| sys::io("couldn't create a mountpoint", e))?;
    mounts
        .mount_all(root.path(), None)
        .map_err(|e| Error::Invalid(format!("couldn't mount the installed system: {e:?}")))?;
    let result = f(root.path());
    let unmounted = mounts
        .umount_all(root.path())
        .map_err(|e| sys::io("couldn't unmount the installed system", e));
    let value = result?;
    unmounted?;
    Ok(value)
}

fn target_state_dir(root: &Path) -> Result<PathBuf, Error> {
    // bootc keeps /var per stateroot, under ostree/deploy/<stateroot>/var
    let deploy = root.join("ostree/deploy");
    let var = if deploy.is_dir() {
        let stateroots: Vec<_> = std::fs::read_dir(&deploy)
            .map_err(|e| Error::Read(deploy.display().to_string(), e))?
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("var"))
            .filter(|var| var.is_dir())
            .collect();
        match stateroots.as_slice() {
            [only] => only.clone(),
            other => {
                return Err(Error::Invalid(format!(
                    "expected one ostree stateroot on the target, found {}",
                    other.len()
                )));
            }
        }
    } else {
        root.join("var")
    };
    Ok(var.join(
        handoff::STATE_DIR
            .strip_prefix("/var/")
            .unwrap_or(handoff::STATE_DIR),
    ))
}

fn stable_disk_path(device: &Path) -> PathBuf {
    // /dev/sdX names can move between boots, by-id links don't
    let Ok(entries) = std::fs::read_dir("/dev/disk/by-id") else {
        return device.to_owned();
    };
    let mut links: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|link| std::fs::canonicalize(link).is_ok_and(|real| real == device))
        .collect();
    // wwn- and nvme-eui. links survive firmware and cable changes best
    links.sort_by_key(|link| {
        let name = link
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        (
            !(name.starts_with("wwn-") || name.starts_with("nvme-eui.")),
            name,
        )
    });
    links
        .into_iter()
        .next()
        .unwrap_or_else(|| device.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn templates() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../libreadymade/templates/wholedisk")
    }

    #[test]
    fn defaults_keep_stock_templates() {
        assert!(
            customize_repart(&templates(), &Storage::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn xfs_root_drops_btrfs_bits() {
        let storage = Storage {
            filesystem: Filesystem::Xfs,
            ..Storage::default()
        };
        let dir = customize_repart(&templates(), &storage).unwrap().unwrap();
        let root = std::fs::read_to_string(dir.path().join("50-root.conf")).unwrap();
        assert!(root.contains("Format=xfs"), "{root}");
        assert!(root.contains("MountPoint=/:defaults"), "{root}");
        assert!(!root.contains("Subvolumes"), "{root}");
        assert!(!root.contains("subvol="), "{root}");
        assert!(root.contains("CopyFiles=/:/"), "{root}");
        assert!(dir.path().join("20-efi.conf").is_file());
    }

    #[test]
    fn swap_partition_is_added_after_root() {
        let storage = Storage {
            swap: Swap::Partition,
            swap_size: Some("8G".into()),
            ..Storage::default()
        };
        let dir = customize_repart(&templates(), &storage).unwrap().unwrap();
        let swap = std::fs::read_to_string(dir.path().join("90-readymade-auto-swap.conf")).unwrap();
        assert!(
            swap.contains(&format!("SizeMinBytes={}", 8u64 << 30)),
            "{swap}"
        );
        let root = std::fs::read_to_string(dir.path().join("50-root.conf")).unwrap();
        assert!(root.contains("Format=btrfs"), "{root}");
    }

    #[test]
    fn bootc_state_dir_is_under_the_stateroot() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("ostree/deploy/default/var")).unwrap();
        assert_eq!(
            target_state_dir(root.path()).unwrap(),
            root.path()
                .join("ostree/deploy/default/var/lib/readymade-auto")
        );
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(
            target_state_dir(plain.path()).unwrap(),
            plain.path().join("var/lib/readymade-auto")
        );
    }
}
