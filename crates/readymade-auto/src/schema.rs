//! The readymade-auto file format.
//!
//! Doc comments here become descriptions in the generated JSON schema,
//! so they're what people see on hover in taplo/tombi.

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A readymade-auto file.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Schema version of this file. Currently `1`.
    pub version: u32,

    /// Optional file next to this one with secrets (password hashes, tokens).
    /// Merged into this file before host overrides are applied.
    pub secrets: Option<PathBuf>,

    /// Refuse to install if no `[[host]]` entry matches this machine.
    #[serde(default)]
    pub require_host_match: bool,

    /// Install phase. Leave out for flashed images, where only first-boot settings apply.
    pub install: Option<Install>,

    /// Disk the OS is installed to. Required when `[install]` is set.
    pub target_disk: Option<TargetDisk>,

    /// How the OS disk is laid out.
    #[serde(default)]
    pub storage: Storage,

    /// Extra disks to format and mount. Not touched by the OS install itself.
    #[serde(default)]
    pub data_disks: Vec<DataDisk>,

    pub system: System,

    #[serde(default)]
    pub root: Root,

    #[serde(default)]
    pub users: Vec<User>,

    #[serde(default)]
    pub network: Network,

    #[serde(default)]
    pub drivers: Drivers,

    #[serde(default)]
    pub server_oobe: ServerOobe,

    #[serde(default)]
    pub apps: Apps,

    pub first_boot_script: Option<FirstBootScript>,

    pub notify_when_done: Option<NotifyWhenDone>,

    /// Per-machine overrides. The first entry whose `match` fits this machine is
    /// merged over the base config: tables merge, everything else (arrays included)
    /// is replaced. Any key can be overridden except `version`, `secrets`,
    /// `require-host-match` and `host`.
    #[serde(default)]
    pub host: Vec<Host>,
}

// ───────────────────────────── install phase ─────────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Install {
    #[serde(default)]
    pub system_type: SystemType,

    /// bootc image ref to install, e.g. `ghcr.io/you/server:43`.
    /// Only for `system-type = "normal"`. Defaults to the image on the install media.
    pub image: Option<String>,

    #[serde(default)]
    pub after_install: AfterInstall,

    #[serde(default)]
    pub on_failure: OnFailure,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SystemType {
    #[default]
    /// The default: image-based (bootc). Updates replace the whole OS image and can be rolled back.
    Normal,
    /// Traditional, packages updated individually with dnf.
    Mutable,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AfterInstall {
    #[default]
    Reboot,
    PowerOff,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum OnFailure {
    /// Stay on the error screen so logs can be read.
    #[default]
    Stop,
    Reboot,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct TargetDisk {
    /// Must be `true`. The target disk is fully erased.
    pub erase_existing_data: bool,

    /// Exact disk, e.g. `/dev/disk/by-id/nvme-...`. Use this or `match`, not both.
    pub path: Option<PathBuf>,

    /// Describe the disk instead of naming it. Use this or `path`, not both.
    #[serde(rename = "match")]
    pub matcher: Option<DiskMatch>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct DiskMatch {
    /// Disk model, glob allowed (`Samsung SSD 990*`).
    pub model: Option<String>,

    /// Disk serial, glob allowed.
    pub serial: Option<String>,

    #[serde(rename = "type")]
    pub kind: Option<DiskType>,

    /// Smallest acceptable size, e.g. `500G`.
    pub min_size: Option<String>,

    /// Largest acceptable size, e.g. `4T`.
    pub max_size: Option<String>,

    /// Raw udev properties, globs allowed. E.g. `udev.ID_WWN = "0x5002*"`.
    #[serde(default)]
    pub udev: BTreeMap<String, String>,

    #[serde(default)]
    pub require: Require,

    #[serde(default)]
    pub if_several_match: IfSeveralMatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DiskType {
    Nvme,
    Ssd,
    Hdd,
    Mmc,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Require {
    /// Every rule must match.
    #[default]
    All,
    /// At least one rule must match.
    Any,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum IfSeveralMatch {
    /// Fail the install.
    #[default]
    Stop,
    UseFirst,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
#[derive(Default)]
pub struct Storage {
    #[serde(default)]
    pub filesystem: Filesystem,

    #[serde(default)]
    pub encryption: Encryption,

    #[serde(default)]
    pub swap: Swap,

    /// Only used with `swap = "partition"`, e.g. `8G`.
    pub swap_size: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Filesystem {
    #[default]
    Btrfs,
    Xfs,
    Ext4,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Encryption {
    #[default]
    None,
    /// Unlocks automatically with this machine's TPM.
    Tpm,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Swap {
    /// Compressed swap in RAM, nothing on disk.
    #[default]
    Zram,
    Partition,
    None,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct DataDisk {
    /// Must be `true`. The disk is fully erased.
    pub erase_existing_data: bool,

    pub path: Option<PathBuf>,

    #[serde(rename = "match")]
    pub matcher: Option<DiskMatch>,

    #[serde(default)]
    pub filesystem: Filesystem,

    /// Where to mount it, e.g. `/var/srv/data`.
    pub mount: PathBuf,
}

// ──────────────────────────── first-boot phase ───────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct System {
    pub hostname: String,

    /// Prefer the hostname from DHCP; `hostname` is the fallback.
    #[serde(default)]
    pub use_dhcp_hostname: bool,

    /// tzdata name, e.g. `America/Denver`.
    #[serde(default = "default_timezone")]
    pub timezone: String,

    #[serde(default = "default_keyboard")]
    pub keyboard: String,

    #[serde(default = "default_language")]
    pub language: String,
}

fn default_timezone() -> String {
    "UTC".into()
}
fn default_keyboard() -> String {
    "us".into()
}
fn default_language() -> String {
    "en_US.UTF-8".into()
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Root {
    /// Root is locked unless this is `true`. Needs `password-hash` or `ssh-keys`.
    #[serde(default)]
    pub allow_login: bool,

    /// yescrypt/sha512 hash, e.g. from `mkpasswd -m yescrypt`.
    pub password_hash: Option<String>,

    /// If set, SSH password login is disabled for root.
    #[serde(default)]
    pub ssh_keys: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct User {
    pub name: String,

    /// Adds the user to `wheel`. Defaults to `true` for the first user, `false` for the rest.
    pub admin: Option<bool>,

    /// Extra groups.
    #[serde(default)]
    pub groups: Vec<String>,

    /// yescrypt/sha512 hash, e.g. from `mkpasswd -m yescrypt`. Plaintext isn't accepted.
    pub password_hash: Option<String>,

    /// If set, SSH password login is disabled for this user.
    #[serde(default)]
    pub ssh_keys: Vec<String>,

    pub shell: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Network {
    #[serde(default)]
    pub config: NetworkConfig,

    /// Required with `config = "static"`.
    #[serde(rename = "static")]
    pub static_: Option<StaticNetwork>,

    /// Wifi networks to join. Used by the installer too when it needs the network (fetching
    /// over HTTP or pulling `install.image`). With several in range, higher `priority` wins.
    #[serde(default)]
    pub wifi: Vec<Wifi>,

    /// Wifi regulatory domain, a two-letter country code like `US` or `DE`.
    /// Some channels stay off until this is set.
    pub wifi_country: Option<String>,

    /// 802.1X login for wired ethernet.
    #[serde(rename = "wired-8021x")]
    pub wired_8021x: Option<Enterprise>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Wifi {
    /// Network name, 1-32 bytes.
    pub ssid: String,

    /// WPA passphrase (8-63 characters) or a raw 64-hex-digit PSK. Leave out for an open
    /// or enterprise network. Good candidate for `secrets`.
    pub password: Option<String>,

    /// Defaults to `wpa2-enterprise` with `[network.wifi.enterprise]`, `wpa2` with a
    /// password, and `open` otherwise.
    pub security: Option<WifiSecurity>,

    /// 802.1X login, for `wpa2-enterprise` and `wpa3-enterprise-192`.
    pub enterprise: Option<Enterprise>,

    /// Set for networks that don't broadcast their SSID.
    #[serde(default)]
    pub hidden: bool,

    /// Higher is tried first when several configured networks are in range.
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum WifiSecurity {
    Open,
    /// WPA2-Personal. Also joins WPA2/WPA3 transition-mode networks.
    Wpa2,
    /// WPA3-Personal (SAE) only networks. Needs the passphrase, not a raw PSK.
    Wpa3,
    /// WPA2/WPA3-Enterprise (802.1X).
    Wpa2Enterprise,
    /// WPA3-Enterprise 192-bit mode (Suite B). Needs `method = "tls"`.
    #[serde(rename = "wpa3-enterprise-192")]
    Wpa3Enterprise192,
}

/// An 802.1X login. Cert and key paths are relative to the config, like `first-boot-script`.
/// Without `ca-cert` or `system-ca-certs`, the server's certificate isn't checked at all.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Enterprise {
    pub method: EapMethod,

    /// Username, e.g. `alice@corp.example`. For `tls`, the name in the client cert.
    pub identity: String,

    /// Outer identity sent in the clear for `peap`/`ttls`, e.g. `anonymous@corp.example`.
    pub anonymous_identity: Option<String>,

    /// Needed for everything but `tls`. Good candidate for `secrets`.
    pub password: Option<String>,

    /// Inner authentication for `peap` (default `mschapv2`) and `ttls` (required).
    pub inner: Option<InnerAuth>,

    /// Force PEAP version 0 or 1. Left out, it's negotiated.
    pub peap_version: Option<u8>,

    /// CA certificate (PEM or DER) to check the RADIUS server against.
    pub ca_cert: Option<PathBuf>,

    /// Check the RADIUS server against the system's CA store.
    #[serde(default)]
    pub system_ca_certs: bool,

    /// Only accept a server cert for this domain or a subdomain of it. Needs a CA.
    pub domain: Option<String>,

    /// Client certificate for `tls`. A `.p12`/`.pfx` bundle can also hold the key.
    pub client_cert: Option<PathBuf>,

    /// Private key for `tls`, if it isn't in `client-cert`.
    pub private_key: Option<PathBuf>,

    /// Password for the private key or bundle. Good candidate for `secrets`.
    pub private_key_password: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EapMethod {
    Peap,
    Ttls,
    Tls,
    Pwd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum InnerAuth {
    /// `ttls` only.
    Pap,
    /// `ttls` only.
    Chap,
    /// `ttls` only.
    Mschap,
    /// `MSCHAPv2`. Inside `ttls` this is the plain (non-EAP) form.
    Mschapv2,
    /// `ttls` only: `MSCHAPv2` wrapped in EAP.
    EapMschapv2,
    Gtc,
    Md5,
}

impl Wifi {
    #[must_use]
    pub fn security(&self) -> WifiSecurity {
        self.security.unwrap_or_else(|| {
            if self.enterprise.is_some() {
                WifiSecurity::Wpa2Enterprise
            } else if self.password.is_some() {
                WifiSecurity::Wpa2
            } else {
                WifiSecurity::Open
            }
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkConfig {
    #[default]
    Dhcp,
    Static,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct StaticNetwork {
    /// Address with prefix, e.g. `10.0.0.5/24`.
    pub address: String,
    pub gateway: Option<String>,
    #[serde(default)]
    pub dns: Vec<String>,

    /// Which interface to configure. Defaults to the first one with a link, or the first
    /// wifi interface when `[[network.wifi]]` is set and no wired one has a link.
    #[serde(rename = "match")]
    pub matcher: Option<NicMatch>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct NicMatch {
    /// MAC address, glob allowed.
    pub mac: Option<String>,

    /// Interface name, glob allowed (`enp*`).
    pub name: Option<String>,

    /// Raw udev properties, globs allowed.
    #[serde(default)]
    pub udev: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Drivers {
    #[serde(default)]
    pub nvidia: NvidiaDriver,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NvidiaDriver {
    #[default]
    IfDetected,
    Always,
    Never,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ServerOobe {
    #[serde(default)]
    pub show: ShowOobe,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ShowOobe {
    /// Fully unattended; anything not set here uses defaults.
    Never,
    /// Only ask for settings this file didn't provide.
    #[default]
    ForMissing,
    /// Always show the full OOBE, prefilled from this file.
    Always,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Apps {
    /// Install the web management UI (pult).
    #[serde(default = "yes")]
    pub install_dashboard: bool,

    /// Quadlet files on the config partition, globs allowed.
    /// Copied to `/etc/containers/systemd/` and started on first boot.
    #[serde(default)]
    pub quadlet_files: Vec<String>,
}

impl Default for Apps {
    fn default() -> Self {
        Self {
            install_dashboard: true,
            quadlet_files: Vec::new(),
        }
    }
}

const fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct FirstBootScript {
    /// Relative to the config partition. Needs a shebang.
    pub path: PathBuf,

    #[serde(default)]
    pub run_after: RunAfter,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RunAfter {
    BeforeNetwork,
    #[default]
    NetworkUp,
    EverythingStarted,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct NotifyWhenDone {
    /// Gets a JSON POST with the install result and machine info.
    pub url: String,

    /// Sent along so the server knows the request is legit. Good candidate for `secrets`.
    pub auth_token: Option<String>,

    /// SHA-256 fingerprint to pin a self-signed cert.
    pub cert_fingerprint: Option<String>,
}

// ───────────────────────────── host overrides ────────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct Host {
    #[serde(rename = "match")]
    pub matcher: HostMatch,

    /// Any other top-level key, with the same shape as in the base config.
    #[serde(flatten)]
    #[schemars(with = "BTreeMap<String, serde_json_value::Value>")]
    pub overrides: toml::Table,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct HostMatch {
    /// Any of this machine's MAC addresses, glob allowed.
    pub mac: Option<String>,

    /// System serial, glob allowed. Read from DMI (`/sys/class/dmi/id/product_serial`),
    /// falling back to the device tree's `serial-number` on boards without one. Empty and
    /// placeholder DMI values like `To Be Filled By O.E.M.` count as missing.
    pub serial: Option<String>,
}

/// Stand-in so the schema says "any value" for override keys.
mod serde_json_value {
    use schemars::JsonSchema;

    pub struct Value;

    impl JsonSchema for Value {
        fn schema_name() -> std::borrow::Cow<'static, str> {
            "AnyValue".into()
        }
        fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            schemars::json_schema!(true)
        }
    }
}
