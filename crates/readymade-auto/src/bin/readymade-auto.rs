use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use readymade_auto::fetch::Source;
use readymade_auto::matching::{
    self, BlockDevice, MachineFacts, NetInterface, disk_type_name, human_size,
};
use readymade_auto::notify::{self, Phase, Report};
use readymade_auto::{AfterInstall, Error, HostSelection, OnFailure};

#[derive(Parser)]
#[command(version, about = "Check and inspect readymade-auto files")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Validate the base config and every [[host]] variant
    Validate { file: PathBuf },
    /// Print the JSON schema (for taplo/tombi)
    Schema,
    /// List this machine's disks and NICs, and show what a file would pick on it
    DeviceMatch {
        /// Show which [[host]], disks and NIC this file selects here
        file: Option<PathBuf>,
        /// Print every udev property, for writing `udev.<PROP>` rules
        #[arg(long)]
        udev: bool,
    },
    /// Run an unattended install from the RDM-AUTO partition, the ISO, or fetch.toml
    Install {
        /// Use this file instead of looking for one
        #[arg(long)]
        file: Option<PathBuf>,
        /// Don't reboot or power off afterwards, whatever the file says
        #[arg(long)]
        no_reboot: bool,
    },
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("READYMADE_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let result = match Cli::parse().cmd {
        Cmd::Schema => schema(),
        Cmd::Validate { file } => validate(&file),
        Cmd::DeviceMatch { file, udev } => device_match(file.as_deref(), udev),
        Cmd::Install { file, no_reboot } => install(file.as_deref(), no_reboot),
    };
    result.unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}

fn schema() -> Result<ExitCode, Error> {
    let schema = schemars::schema_for!(readymade_auto::Config);
    let json = serde_json::to_string_pretty(&schema)
        .map_err(|e| Error::Invalid(format!("couldn't serialize the schema: {e}")))?;
    println!("{json}");
    Ok(ExitCode::SUCCESS)
}

fn validate(file: &Path) -> Result<ExitCode, Error> {
    let mut ok = true;
    for (label, result) in readymade_auto::validate_all(file)? {
        match result {
            Ok(()) => println!("ok    {label}"),
            Err(e) => {
                ok = false;
                println!("FAIL  {label}: {e}");
            }
        }
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn device_match(file: Option<&Path>, show_udev: bool) -> Result<ExitCode, Error> {
    let facts = MachineFacts::from_system();
    let disks = matching::block_devices()?;
    let nics = matching::net_interfaces()?;

    println!("machine");
    println!("  macs:   {}", facts.macs.join(", "));
    println!("  serial: {}", facts.serial.as_deref().unwrap_or("unknown"));
    println!("\ndisks");
    for disk in &disks {
        print_disk(disk, show_udev);
    }
    println!("\nnetwork interfaces");
    for nic in &nics {
        print_nic(nic, show_udev);
    }

    let Some(file) = file else {
        return Ok(ExitCode::SUCCESS);
    };
    println!("\n{}", file.display());
    let (config, selection) = readymade_auto::load(file, &facts)?;
    match selection {
        HostSelection::Base => println!("  host:        none matched, using the base config"),
        HostSelection::Host(i) => println!("  host:        #{}", i + 1),
    }

    let resolved = matching::resolve_disks(&config, &disks)?;
    match &resolved.target {
        Some(target) => println!("  target-disk: {}", target.display()),
        None => println!("  target-disk: none, no [install] section"),
    }
    for (i, (disk, path)) in config.data_disks.iter().zip(&resolved.data).enumerate() {
        println!(
            "  data-disks #{}: {} -> {}",
            i + 1,
            path.display(),
            disk.mount.display()
        );
    }
    if let Some(network) = &config.network.static_ {
        let nic = matching::select_nic(
            network.matcher.as_ref(),
            &nics,
            !config.network.wifi.is_empty(),
        )?;
        println!("  network:     {} gets {}", nic.name, network.address);
    }
    Ok(ExitCode::SUCCESS)
}

fn install(file: Option<&Path>, no_reboot: bool) -> Result<ExitCode, Error> {
    let source = if let Some(file) = file {
        Source::from_file(file)
    } else if let Some(source) = Source::locate()? {
        source
    } else {
        // the ISO unit runs on every boot, so "nothing configured" isn't a failure
        println!("no readymade-auto config found, nothing to do");
        return Ok(ExitCode::SUCCESS);
    };
    tracing::info!(origin = ?source.origin, "using {}", source.config_path().display());

    let facts = MachineFacts::from_system();
    let mut resolved = readymade_auto::load_resolved(&source.config_path(), &facts)?;
    if let Some(fetched) = source.fetch_network() {
        resolved.inherit_network(fetched)?;
    }
    readymade_auto::network::bring_up_in_installer(&resolved.config.network, source.dir())?;
    let config = &resolved.config;
    let install = config
        .install
        .as_ref()
        .ok_or_else(|| Error::Invalid("this file has no [install] section".to_owned()))?;

    let result = libreadymade::config::get_cfg()
        .map_err(|e| Error::Invalid(format!("couldn't read readymade's config: {e:#}")))
        .and_then(|distro| readymade_auto::install::run(&source, &resolved, &distro));

    match result {
        Ok(outcome) => {
            tracing::info!(record = ?outcome.record, "install finished");
            if !no_reboot {
                match install.after_install {
                    AfterInstall::Reboot => power("reboot"),
                    AfterInstall::PowerOff => power("poweroff"),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            tracing::error!("install failed: {e}");
            let mut report = Report::new(Phase::Install, Err(&e), &config.system.hostname, &facts);
            report.matched_host = match resolved.selection {
                HostSelection::Base => None,
                HostSelection::Host(i) => Some(i),
            };
            match install.system_type {
                readymade_auto::SystemType::Normal => "normal",
                readymade_auto::SystemType::Mutable => "mutable",
            }
            .clone_into(&mut report.system_type);
            report.image.clone_from(&install.image);
            notify::send_best_effort(config.notify_when_done.as_ref(), &report);
            if !no_reboot && matches!(install.on_failure, OnFailure::Reboot) {
                power("reboot");
            }
            Err(e)
        }
    }
}

fn power(action: &str) {
    if let Err(e) = readymade_auto::sys::run(std::process::Command::new("systemctl").arg(action)) {
        tracing::error!("couldn't {action}: {e}");
    }
}

fn print_disk(disk: &BlockDevice, show_udev: bool) {
    println!(
        "  {}  model={:?} serial={:?} type={} size={}",
        disk.path.display(),
        disk.model.as_deref().unwrap_or("?"),
        disk.serial.as_deref().unwrap_or("?"),
        disk.kind.map_or("?", disk_type_name),
        human_size(disk.size),
    );
    if show_udev {
        for (key, value) in &disk.properties {
            println!("      {key}={value}");
        }
    }
}

fn print_nic(nic: &NetInterface, show_udev: bool) {
    println!(
        "  {}  mac={} link={}{}",
        nic.name,
        nic.mac.as_deref().unwrap_or("?"),
        if nic.has_link { "up" } else { "down" },
        if nic.wireless { " wifi" } else { "" },
    );
    if show_udev {
        for (key, value) in &nic.properties {
            println!("      {key}={value}");
        }
    }
}
