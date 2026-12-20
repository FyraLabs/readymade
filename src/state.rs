use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use ipc_channel::{IpcError, ipc::IpcOneShotServer};
use libreadymade::{
    backend::mounts::{Mount, Mounts},
    config::InstallChoices,
    disks::Disk,
    playbook::{EncryptionConfig, Playbook, PlaybookProgress},
};
use relm4::SharedState;

use crate::cfg::{InstallationType, ReadymadeConfig};
use crate::prelude::*;

#[derive(Default)]
pub struct ApplicationState {
    pub destination_disk: Option<Disk>,
    pub encrypt: bool,
    pub encryption_key: Option<String>,
    pub tpm: bool,
    pub lang: Option<String>,
    pub installation_type: Option<InstallationType>,
}

impl ApplicationState {
    pub fn to_playbook(
        &self,
        config: &ReadymadeConfig,
        custom_mounts: Option<Mounts>,
    ) -> Result<Playbook> {
        let destination_disk = self
            .destination_disk
            .as_ref()
            .ok_or_eyre("No destination disk selected")?
            .devpath
            .clone();
        let installation_type = self
            .installation_type
            .ok_or_eyre("No installation type selected")?;

        let encryption = if self.encrypt {
            Some(EncryptionConfig {
                tpm: self.tpm,
                encryption_key: self
                    .encryption_key
                    .clone()
                    .ok_or_eyre("Encryption was enabled but no passphrase was provided")?,
            })
        } else {
            None
        };

        config.to_playbook(InstallChoices {
            installation_type,
            destination_disk,
            encryption,
            custom_mounts,
        })
    }
}

impl From<&ReadymadeConfig> for ApplicationState {
    fn from(_value: &ReadymadeConfig) -> Self {
        Self::default()
    }
}

pub fn mount_from_custom_target(partition: &str, mountpoint: &str, options: &str) -> Mount {
    Mount::new(
        PathBuf::from(partition),
        PathBuf::from(mountpoint),
        options.to_owned(),
        None,
        None,
    )
}

pub fn install_using_subprocess<F>(playbook: &Playbook, mut on_progress: F) -> Result<()>
where
    F: FnMut(PlaybookProgress) + Send + 'static,
{
    let (server, channel_id) = IpcOneShotServer::new()?;
    let ipc_thread = std::thread::spawn(move || {
        let (receiver, _) = server.accept().expect("cannot accept ipc server");

        let mut msg;
        while {
            msg = receiver.recv().map(&mut on_progress);
            msg.is_ok()
        } {}

        if let Err(err) = msg {
            match err {
                IpcError::Disconnected => {}
                other => tracing::error!("Failed to receive progress from subprocess: {other:?}"),
            }
        }
    });

    let mut child = Command::new("pkexec")
        .args(["systemd-inhibit", "--who=Readymade", "--why=Installing OS"])
        .arg(std::env::current_exe()?)
        .args(["--non-interactive", &channel_id])
        .args(
            std::env::vars()
                .filter(|(key, _)| key.starts_with("REPART_") || key.starts_with("READYMADE_"))
                .map(|(key, value)| format!("{key}={value}")),
        )
        .arg("RUST_BACKTRACE=full")
        .arg("NO_COLOR=1")
        .arg(format!(
            "READYMADE_LOG={}",
            std::env::var("READYMADE_LOG").as_deref().unwrap_or("info")
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdin = child
        .stdin
        .as_mut()
        .ok_or_eyre("Failed to open subprocess stdin")?;
    stdin.write_all(serde_json::to_string(playbook)?.as_bytes())?;
    stdin.flush()?;

    let output = child.wait_with_output()?;
    ipc_thread.join().expect("cannot join ipc thread");
    if output.status.success() {
        return Ok(());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(eyre!("Readymade subprocess failed"))
        .with_note(|| output.status.to_string())
        .with_note(|| format!("stdout:\n{stdout}"))
        .with_note(|| format!("stderr:\n{stderr}"))
}

/// State related to the user's installation configuration
pub static APPLICATION_STATE: SharedState<ApplicationState> = SharedState::new();
