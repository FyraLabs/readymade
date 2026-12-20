//! readymade-auto: automated installs for readymade.
//!
//! Loading goes: raw base file → merge secrets → pick and merge the matching
//! `[[host]]` → deserialize → validate. Validation always runs on the merged
//! result, so an override can't produce a half-valid config.

#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

#[cfg(feature = "runtime")]
pub mod fetch;
#[cfg(feature = "runtime")]
pub mod handoff;
#[cfg(feature = "runtime")]
pub mod http;
#[cfg(feature = "install")]
pub mod install;
pub mod matching;
#[cfg(feature = "runtime")]
pub mod network;
#[cfg(feature = "runtime")]
pub mod notify;
pub mod schema;
pub mod sys;

use std::path::Path;

use glob::Pattern;
pub use matching::MachineFacts;
pub use schema::*;
use serde::Deserialize;
use toml::{Table, Value};

pub const SCHEMA_VERSION: u32 = 1;

/// Keys a `[[host]]` entry isn't allowed to override.
const TOP_LEVEL_ONLY: &[&str] = &["version", "secrets", "require-host-match", "host"];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("couldn't read {0}: {1}")]
    Read(String, std::io::Error),
    #[error("couldn't parse {0}: {1}")]
    Parse(String, toml::de::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("no [[host]] entry matches this machine (MACs: {macs}, serial: {serial})")]
    NoHostMatch { macs: String, serial: String },
    #[error("{0}")]
    Http(String),
    #[error("{what}: {source}")]
    Io {
        what: String,
        source: std::io::Error,
    },
    #[error("`{command}` failed: {detail}")]
    Command { command: String, detail: String },
    #[error("couldn't list devices: {0}")]
    Udev(std::io::Error),
    #[error("no {what} matches the rules. found:\n{found}")]
    NoDeviceMatch { what: String, found: String },
    #[error(
        "{what} matches several devices, set `if-several-match = \"use-first\"` or tighten the rules. matched:\n{found}"
    )]
    SeveralDevicesMatch { what: String, found: String },
}

pub type VariantReport = (String, Result<(), Error>);

/// Which `[[host]]` entry was used, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSelection {
    Base,
    Host(usize),
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub config: Config,
    pub selection: HostSelection,
    // kept so first boot gets exactly what the installer saw, secrets included
    pub merged: Table,
}

/// Load a file from disk, resolving secrets relative to it.
impl Resolved {
    // fill in network settings the config left out, e.g. the wifi fetch.toml used to download
    // it, so the installed system doesn't come up offline
    pub fn inherit_network(&mut self, fallback: &Network) -> Result<(), Error> {
        let network = self
            .merged
            .entry("network")
            .or_insert_with(|| Value::Table(Table::new()));
        let Value::Table(network) = network else {
            return Err(Error::Invalid("`network` must be a table".to_owned()));
        };
        if !network.contains_key("wifi") && !fallback.wifi.is_empty() {
            network.insert("wifi".to_owned(), to_toml(&fallback.wifi)?);
        }
        if let Some(country) = &fallback.wifi_country {
            network
                .entry("wifi-country")
                .or_insert_with(|| Value::String(country.clone()));
        }
        if let Some(wired) = &fallback.wired_8021x
            && !network.contains_key("wired-8021x")
        {
            network.insert("wired-8021x".to_owned(), to_toml(wired)?);
        }
        self.config = deserialize(self.merged.clone(), "merged config")?;
        self.config.validate()
    }
}

fn to_toml<T: serde::Serialize>(value: &T) -> Result<Value, Error> {
    Value::try_from(value)
        .map_err(|e| Error::Invalid(format!("couldn't carry over network settings: {e}")))
}

pub fn load(path: &Path, facts: &MachineFacts) -> Result<(Config, HostSelection), Error> {
    load_resolved(path, facts).map(|r| (r.config, r.selection))
}

pub fn load_resolved(path: &Path, facts: &MachineFacts) -> Result<Resolved, Error> {
    let raw = read_table(path)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let raw = with_secrets(raw, dir)?;
    resolve_table(raw, facts)
}

/// Merge the matching host into the base table, then deserialize and validate.
pub fn resolve(raw: Table, facts: &MachineFacts) -> Result<(Config, HostSelection), Error> {
    resolve_table(raw, facts).map(|r| (r.config, r.selection))
}

pub fn resolve_table(mut raw: Table, facts: &MachineFacts) -> Result<Resolved, Error> {
    let require = raw
        .get("require-host-match")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let hosts = match raw.remove("host") {
        Some(Value::Array(a)) => a,
        Some(_) => {
            return Err(Error::Invalid(
                "`host` must be an array of tables ([[host]])".into(),
            ));
        }
        None => Vec::new(),
    };

    let mut selection = HostSelection::Base;
    for (i, h) in hosts.iter().enumerate() {
        let Value::Table(h) = h else {
            return Err(Error::Invalid(format!("host #{} must be a table", i + 1)));
        };
        if host_matches(h, facts, i)? {
            apply_host(&mut raw, h, i)?;
            selection = HostSelection::Host(i);
            break;
        }
    }

    if require && selection == HostSelection::Base {
        return Err(Error::NoHostMatch {
            macs: facts.macs.join(", "),
            serial: facts.serial.clone().unwrap_or_else(|| "unknown".into()),
        });
    }

    let config = deserialize(raw.clone(), "merged config")?;
    config.validate()?;
    Ok(Resolved {
        config,
        selection,
        merged: raw,
    })
}

/// Validate the base config and every host variant. For `readymade-auto validate`.
pub fn validate_all(path: &Path) -> Result<Vec<VariantReport>, Error> {
    let raw = read_table(path)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let raw = with_secrets(raw, dir)?;

    // Check the whole file against the schema once, so typos inside [[host]] `match` get caught.
    deserialize(raw.clone(), &path.display().to_string())?;

    let mut out = Vec::new();
    let hosts = match raw.get("host") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };

    let mut base = raw;
    base.remove("host");
    let base_result = deserialize(base.clone(), "base config").and_then(|c| c.validate());
    out.push(("base".to_owned(), base_result));

    for (i, h) in hosts.iter().enumerate() {
        let label = format!("host #{}", i + 1);
        let result = (|| {
            let Value::Table(h) = h else {
                return Err(Error::Invalid(format!("{label} must be a table")));
            };
            let mut merged = base.clone();
            apply_host(&mut merged, h, i)?;
            deserialize(merged, &label)?.validate()
        })();
        out.push((label, result));
    }
    Ok(out)
}

fn read_table(path: &Path) -> Result<Table, Error> {
    let name = path.display().to_string();
    let s = std::fs::read_to_string(path).map_err(|e| Error::Read(name.clone(), e))?;
    s.parse::<Table>().map_err(|e| Error::Parse(name, e))
}

fn with_secrets(mut raw: Table, dir: &Path) -> Result<Table, Error> {
    let Some(Value::String(rel)) = raw.get("secrets").cloned() else {
        return Ok(raw);
    };
    let secrets = read_table(&dir.join(&rel))?;
    for k in TOP_LEVEL_ONLY {
        if secrets.contains_key(*k) {
            return Err(Error::Invalid(format!(
                "`{k}` can't be set in the secrets file"
            )));
        }
    }
    deep_merge(&mut raw, secrets);
    Ok(raw)
}

fn deserialize(table: Table, what: &str) -> Result<Config, Error> {
    Config::deserialize(table).map_err(|e| Error::Parse(what.to_owned(), e))
}

fn host_matches(host: &Table, facts: &MachineFacts, i: usize) -> Result<bool, Error> {
    let Some(Value::Table(rules)) = host.get("match") else {
        return Err(Error::Invalid(format!(
            "host #{} needs a `match` table",
            i + 1
        )));
    };
    let mac = rules.get("mac").and_then(Value::as_str);
    let serial = rules.get("serial").and_then(Value::as_str);
    if mac.is_none() && serial.is_none() {
        return Err(Error::Invalid(format!(
            "host #{} `match` needs `mac` or `serial`",
            i + 1
        )));
    }

    if let Some(glob) = mac {
        let glob = pattern(&glob.to_ascii_lowercase(), i)?;
        if !facts
            .macs
            .iter()
            .any(|seen| glob.matches(&seen.to_ascii_lowercase()))
        {
            return Ok(false);
        }
    }
    if let Some(glob) = serial {
        let glob = pattern(glob, i)?;
        if !facts.serial.as_deref().is_some_and(|s| glob.matches(s)) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn pattern(p: &str, i: usize) -> Result<Pattern, Error> {
    Pattern::new(p).map_err(|e| Error::Invalid(format!("host #{}: bad glob `{p}`: {e}", i + 1)))
}

fn apply_host(base: &mut Table, host: &Table, i: usize) -> Result<(), Error> {
    let mut overrides = host.clone();
    overrides.remove("match");
    for k in TOP_LEVEL_ONLY {
        if overrides.contains_key(*k) {
            return Err(Error::Invalid(format!(
                "host #{} can't override `{k}`",
                i + 1
            )));
        }
    }
    deep_merge(base, overrides);
    Ok(())
}

/// Tables merge recursively; everything else, arrays included, is replaced.
pub fn deep_merge(base: &mut Table, over: Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => deep_merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

impl Config {
    /// Whether the user at `index` is an admin, applying the first-user default.
    #[must_use]
    pub fn is_admin(&self, index: usize) -> bool {
        self.users
            .get(index)
            .is_some_and(|u| u.admin.unwrap_or(index == 0))
    }

    pub fn validate(&self) -> Result<(), Error> {
        let bad = |m: String| Err(Error::Invalid(m));

        if self.version != SCHEMA_VERSION {
            return bad(format!(
                "unsupported version {}, this installer supports {SCHEMA_VERSION}",
                self.version
            ));
        }

        if let Some(install) = &self.install {
            if install.image.is_some() && install.system_type != SystemType::Normal {
                return bad("`install.image` only works with `system-type = \"normal\"`".into());
            }
            let Some(disk) = &self.target_disk else {
                return bad("`[target-disk]` is required when `[install]` is set".into());
            };
            check_disk(
                "target-disk",
                disk.erase_existing_data,
                disk.path.is_some(),
                disk.matcher.as_ref(),
            )?;
        }

        match (self.storage.swap, &self.storage.swap_size) {
            (Swap::Partition, None) => {
                return bad("`swap = \"partition\"` needs `swap-size`".into());
            }
            (Swap::Partition, Some(s)) => {
                parse_size(s, "storage.swap-size")?;
            }
            (_, Some(_)) => return bad("`swap-size` only works with `swap = \"partition\"`".into()),
            _ => {}
        }

        for (i, d) in self.data_disks.iter().enumerate() {
            let label = format!("data-disks #{}", i + 1);
            check_disk(
                &label,
                d.erase_existing_data,
                d.path.is_some(),
                d.matcher.as_ref(),
            )?;
            if !d.mount.is_absolute() {
                return bad(format!("{label}: `mount` must be an absolute path"));
            }
        }

        if self.system.hostname.is_empty() || self.system.hostname.len() > 64 {
            return bad("`system.hostname` must be 1-64 characters".into());
        }

        if self.root.allow_login
            && self.root.password_hash.is_none()
            && self.root.ssh_keys.is_empty()
        {
            return bad("`root.allow-login` needs `password-hash` or `ssh-keys`".into());
        }
        if let Some(h) = &self.root.password_hash {
            check_hash(h, "root")?;
        }

        let mut seen = std::collections::HashSet::new();
        for u in &self.users {
            if !seen.insert(&u.name) {
                return bad(format!("user `{}` is listed twice", u.name));
            }
            if u.name == "root" {
                return bad("configure root with `[root]`, not `[[users]]`".into());
            }
            if u.password_hash.is_none() && u.ssh_keys.is_empty() {
                return bad(format!(
                    "user `{}` needs `password-hash` or `ssh-keys`",
                    u.name
                ));
            }
            if let Some(h) = &u.password_hash {
                check_hash(h, &u.name)?;
            }
        }

        validate_wifi(
            &self.network.wifi,
            self.network.wifi_country.as_deref(),
            self.network.wired_8021x.as_ref(),
            "network",
        )?;

        match (self.network.config, &self.network.static_) {
            (NetworkConfig::Static, None) => {
                return bad("`network.config = \"static\"` needs `[network.static]`".into());
            }
            (NetworkConfig::Dhcp, Some(_)) => {
                return bad("`[network.static]` is set but `network.config` is \"dhcp\"".into());
            }
            _ => {}
        }

        if let Some(s) = &self.first_boot_script
            && s.path.is_absolute()
        {
            return bad("`first-boot-script.path` is relative to the config partition".into());
        }

        Ok(())
    }
}

pub fn validate_wifi(
    networks: &[Wifi],
    country: Option<&str>,
    wired_8021x: Option<&Enterprise>,
    label: &str,
) -> Result<(), Error> {
    let bad = |m: String| Err(Error::Invalid(format!("{label}: {m}")));
    if let Some(country) = country
        && !(country.len() == 2 && country.bytes().all(|b| b.is_ascii_uppercase()))
    {
        return bad(format!(
            "`wifi-country = \"{country}\"` should be a two-letter uppercase code like \"US\""
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for wifi in networks {
        let ssid = &wifi.ssid;
        if ssid.is_empty() || ssid.len() > 32 {
            return bad(format!("wifi ssid `{ssid}` must be 1-32 bytes"));
        }
        if ssid.chars().any(char::is_control) {
            return bad(format!("wifi ssid {ssid:?} has control characters"));
        }
        if !seen.insert(ssid) {
            return bad(format!("wifi `{ssid}` is listed twice"));
        }
        let enterprise_security = matches!(
            wifi.security(),
            WifiSecurity::Wpa2Enterprise | WifiSecurity::Wpa3Enterprise192
        );
        match (&wifi.enterprise, enterprise_security) {
            (Some(enterprise), true) => {
                if wifi.password.is_some() {
                    return bad(format!(
                        "wifi `{ssid}`: put the password in [network.wifi.enterprise], not next to the ssid"
                    ));
                }
                if wifi.security() == WifiSecurity::Wpa3Enterprise192
                    && enterprise.method != EapMethod::Tls
                {
                    return bad(format!(
                        "wifi `{ssid}`: `wpa3-enterprise-192` only works with `method = \"tls\"`"
                    ));
                }
                validate_enterprise(enterprise, &format!("{label}: wifi `{ssid}`"))?;
                continue;
            }
            (None, true) => {
                return bad(format!(
                    "wifi `{ssid}` is an enterprise network and needs [network.wifi.enterprise]"
                ));
            }
            (Some(_), false) => {
                return bad(format!(
                    "wifi `{ssid}` has [network.wifi.enterprise] but `security` isn't an enterprise one"
                ));
            }
            (None, false) => {}
        }
        let raw_psk = wifi
            .password
            .as_deref()
            .is_some_and(|p| p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit()));
        match (wifi.security(), wifi.password.as_deref()) {
            (WifiSecurity::Open, Some(_)) => {
                return bad(format!("wifi `{ssid}` is `open` but has a password"));
            }
            (WifiSecurity::Wpa2 | WifiSecurity::Wpa3, None) => {
                return bad(format!("wifi `{ssid}` needs a `password`"));
            }
            (WifiSecurity::Wpa3, Some(_)) if raw_psk => {
                return bad(format!(
                    "wifi `{ssid}` is `wpa3`, which needs the passphrase, not a raw PSK"
                ));
            }
            (_, Some(password))
                if !raw_psk
                    && (!(8..=63).contains(&password.chars().count())
                        || password.chars().any(char::is_control)) =>
            {
                return bad(format!(
                    "wifi `{ssid}` password must be 8-63 printable characters or a 64-hex-digit PSK"
                ));
            }
            _ => {}
        }
    }
    if let Some(wired) = wired_8021x {
        validate_enterprise(wired, &format!("{label}: wired-8021x"))?;
    }
    Ok(())
}

fn validate_enterprise(login: &Enterprise, label: &str) -> Result<(), Error> {
    let bad = |m: &str| Err(Error::Invalid(format!("{label}: {m}")));
    if login.identity.trim().is_empty() {
        return bad("`identity` can't be empty");
    }
    match (login.method, login.password.is_some()) {
        (EapMethod::Tls, true) => {
            return bad("`tls` logs in with a client cert, use `private-key-password` for the key");
        }
        (EapMethod::Tls, false) | (_, true) => {}
        (_, false) => return bad("needs a `password`"),
    }
    if login.method == EapMethod::Tls {
        let Some(cert) = &login.client_cert else {
            return bad("`tls` needs `client-cert`");
        };
        let bundle = cert
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("p12") || e.eq_ignore_ascii_case("pfx"));
        if login.private_key.is_none() && !bundle {
            return bad("`tls` needs `private-key`, unless `client-cert` is a .p12/.pfx bundle");
        }
    } else if login.client_cert.is_some()
        || login.private_key.is_some()
        || login.private_key_password.is_some()
    {
        return bad("`client-cert`, `private-key` and `private-key-password` are only for `tls`");
    }
    match (login.method, login.inner) {
        (EapMethod::Ttls, None) => return bad("`ttls` needs `inner`"),
        (EapMethod::Tls | EapMethod::Pwd, Some(_)) => {
            return bad("`inner` is only for `peap` and `ttls`");
        }
        (
            EapMethod::Peap,
            Some(InnerAuth::Pap | InnerAuth::Chap | InnerAuth::Mschap | InnerAuth::EapMschapv2),
        ) => return bad("`peap` takes `inner` = \"mschapv2\", \"gtc\" or \"md5\""),
        _ => {}
    }
    match (login.method, login.peap_version) {
        (EapMethod::Peap, Some(0 | 1) | None) | (_, None) => {}
        (EapMethod::Peap, Some(_)) => return bad("`peap-version` is 0 or 1"),
        (_, Some(_)) => return bad("`peap-version` is only for `peap`"),
    }
    if login.anonymous_identity.is_some()
        && !matches!(login.method, EapMethod::Peap | EapMethod::Ttls)
    {
        return bad("`anonymous-identity` is only for `peap` and `ttls`");
    }
    let has_ca = login.ca_cert.is_some() || login.system_ca_certs;
    if login.domain.is_some() && !has_ca {
        return bad(
            "`domain` needs `ca-cert` or `system-ca-certs`, there's nothing to check it against otherwise",
        );
    }
    if login.method == EapMethod::Pwd && has_ca {
        return bad("`pwd` doesn't use certificates");
    }
    for path in [&login.ca_cert, &login.client_cert, &login.private_key]
        .into_iter()
        .flatten()
    {
        if path.is_absolute() {
            return bad(&format!(
                "`{}` is relative to the config directory, like `first-boot-script`",
                path.display()
            ));
        }
    }
    Ok(())
}

fn check_disk(
    label: &str,
    erase: bool,
    has_path: bool,
    m: Option<&DiskMatch>,
) -> Result<(), Error> {
    if !erase {
        return Err(Error::Invalid(format!(
            "{label}: `erase-existing-data` must be true"
        )));
    }
    match (has_path, m) {
        (true, None) => Ok(()),
        (false, Some(m)) => {
            let empty = m.model.is_none()
                && m.serial.is_none()
                && m.kind.is_none()
                && m.min_size.is_none()
                && m.max_size.is_none()
                && m.udev.is_empty();
            if empty {
                return Err(Error::Invalid(format!("{label}: `match` has no rules")));
            }
            let min = m
                .min_size
                .as_deref()
                .map(|s| parse_size(s, label))
                .transpose()?;
            let max = m
                .max_size
                .as_deref()
                .map(|s| parse_size(s, label))
                .transpose()?;
            if let (Some(a), Some(b)) = (min, max)
                && a > b
            {
                return Err(Error::Invalid(format!(
                    "{label}: `min-size` is bigger than `max-size`"
                )));
            }
            Ok(())
        }
        _ => Err(Error::Invalid(format!(
            "{label}: set exactly one of `path` or `match`"
        ))),
    }
}

fn check_hash(h: &str, who: &str) -> Result<(), Error> {
    // yescrypt ($y$), sha512 ($6$), sha256 ($5$)
    if h.starts_with("$y$") || h.starts_with("$6$") || h.starts_with("$5$") {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "`password-hash` for {who} doesn't look like a hash, make one with `mkpasswd -m yescrypt`"
        )))
    }
}

/// Parse sizes like `500G`, `4T`, `512M`. Powers of 1024.
pub fn parse_size(s: &str, label: &str) -> Result<u64, Error> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num
        .parse()
        .map_err(|_| Error::Invalid(format!("{label}: bad size `{s}`")))?;
    let mult: u64 = match unit
        .trim()
        .to_ascii_uppercase()
        .trim_end_matches("IB")
        .trim_end_matches('B')
    {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => {
            return Err(Error::Invalid(format!(
                "{label}: bad size unit in `{s}`, use K/M/G/T"
            )));
        }
    };
    n.checked_mul(mult)
        .ok_or_else(|| Error::Invalid(format!("{label}: size `{s}` is too big")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(mac: &str, serial: &str) -> MachineFacts {
        MachineFacts {
            macs: vec![mac.into()],
            serial: Some(serial.into()),
        }
    }

    fn example() -> Table {
        include_str!("../examples/readymade-auto.toml")
            .parse()
            .unwrap()
    }

    #[test]
    fn example_base_validates() {
        let out = validate_all(Path::new("examples/readymade-auto.toml")).unwrap();
        for (label, r) in out {
            assert!(r.is_ok(), "{label}: {r:?}");
        }
    }

    #[test]
    fn host_override_applies() {
        let (cfg, sel) = resolve(example(), &facts("00:11:22:33:44:55", "x")).unwrap();
        assert_eq!(sel, HostSelection::Host(0));
        assert_eq!(cfg.system.hostname, "edge-kitchen");
        assert_eq!(cfg.network.config, NetworkConfig::Static);
        // untouched keys come from base
        assert_eq!(cfg.system.timezone, "America/Denver");
    }

    #[test]
    fn arrays_replace() {
        let (cfg, _) = resolve(example(), &facts("aa:aa:aa:aa:aa:aa", "PF3ABCDE")).unwrap();
        let [disk] = cfg.data_disks.as_slice() else {
            panic!("expected one data disk, got {:?}", cfg.data_disks);
        };
        assert_eq!(disk.mount, Path::new("/var/srv/nas"));
    }

    #[test]
    fn require_host_match() {
        let err = resolve(example(), &facts("ff:ff:ff:ff:ff:ff", "nope")).unwrap_err();
        assert!(matches!(err, Error::NoHostMatch { .. }));
    }

    #[test]
    fn host_cant_override_version() {
        let mut table = example();
        let mut hosts: Table = "host = [{ match.mac = \"*\", version = 2 }]"
            .parse()
            .unwrap();
        table.insert("host".into(), hosts.remove("host").unwrap());
        resolve(table, &facts("00:00:00:00:00:00", "x")).unwrap_err();
    }

    #[test]
    fn defaults() {
        let t: Table = r#"
            version = 1
            install = {}
            target-disk = { erase-existing-data = true, path = "/dev/sda" }
            system.hostname = "x"
            users = [
              { name = "a", ssh-keys = ["k"] },
              { name = "b", ssh-keys = ["k"] },
              { name = "c", ssh-keys = ["k"], admin = true },
            ]
        "#
        .parse()
        .unwrap();
        let (cfg, _) = resolve(t, &MachineFacts::default()).unwrap();
        assert_eq!(
            cfg.install.as_ref().unwrap().system_type,
            SystemType::Normal
        );
        assert!(cfg.apps.install_dashboard);
        assert!(cfg.is_admin(0));
        assert!(!cfg.is_admin(1));
        assert!(cfg.is_admin(2));
    }

    fn with_network(network: &str) -> Result<Config, Error> {
        let table: Table = format!("version = 1\nsystem.hostname = \"x\"\n{network}")
            .parse()
            .unwrap();
        resolve(table, &MachineFacts::default()).map(|(c, _)| c)
    }

    #[test]
    fn wifi_validation() {
        with_network("[[network.wifi]]\nssid = \"a\"\npassword = \"hunter2hunter2\"").unwrap();
        with_network(&format!(
            "[[network.wifi]]\nssid = \"a\"\npassword = \"{}\"",
            "ab".repeat(32)
        ))
        .unwrap();
        with_network("[[network.wifi]]\nssid = \"a\"\npassword = \"short\"").unwrap_err();
        with_network("[[network.wifi]]\nssid = \"a\"\nsecurity = \"wpa2\"").unwrap_err();
        with_network(
            "[[network.wifi]]\nssid = \"a\"\nsecurity = \"open\"\npassword = \"hunter2hunter2\"",
        )
        .unwrap_err();
        with_network(&format!(
            "[[network.wifi]]\nssid = \"a\"\nsecurity = \"wpa3\"\npassword = \"{}\"",
            "ab".repeat(32)
        ))
        .unwrap_err();
        with_network("[network]\nwifi-country = \"us\"").unwrap_err();
        with_network("[[network.wifi]]\nssid = \"a\"\n[[network.wifi]]\nssid = \"a\"").unwrap_err();
    }

    #[test]
    fn enterprise_validation() {
        let peap = "[[network.wifi]]\nssid = \"corp\"\n[network.wifi.enterprise]\nmethod = \"peap\"\nidentity = \"alice\"\n";
        with_network(&format!("{peap}password = \"p\"")).unwrap();
        with_network(peap).unwrap_err();
        with_network(&format!(
            "{peap}password = \"p\"\ndomain = \"corp.example\""
        ))
        .unwrap_err();
        with_network(&format!("{peap}password = \"p\"\ninner = \"pap\"")).unwrap_err();
        with_network(&format!(
            "{peap}password = \"p\"\nca-cert = \"/etc/ca.pem\""
        ))
        .unwrap_err();

        let ttls =
            "[network.wired-8021x]\nmethod = \"ttls\"\nidentity = \"alice\"\npassword = \"p\"\n";
        with_network(ttls).unwrap_err();
        with_network(&format!("{ttls}inner = \"eap-mschapv2\"")).unwrap();

        let cert_login = "[network.wired-8021x]\nmethod = \"tls\"\nidentity = \"dev\"\n";
        with_network(&format!("{cert_login}client-cert = \"d.p12\"")).unwrap();
        with_network(&format!("{cert_login}client-cert = \"d.pem\"")).unwrap_err();
        with_network(&format!(
            "{cert_login}client-cert = \"d.pem\"\nprivate-key = \"k.pem\""
        ))
        .unwrap();
        with_network(&format!(
            "{cert_login}client-cert = \"d.p12\"\npassword = \"p\""
        ))
        .unwrap_err();

        let suite_b = "[[network.wifi]]\nssid = \"gov\"\nsecurity = \"wpa3-enterprise-192\"\n[network.wifi.enterprise]\nidentity = \"alice\"\npassword = \"p\"\nmethod = \"peap\"";
        with_network(suite_b).unwrap_err();
        with_network("[[network.wifi]]\nssid = \"corp\"\nsecurity = \"wpa2-enterprise\"")
            .unwrap_err();
    }

    #[test]
    fn fetched_wifi_is_inherited_only_when_missing() {
        let fallback = Network {
            wifi: vec![Wifi {
                ssid: "site".into(),
                password: Some("hunter2hunter2".into()),
                security: None,
                enterprise: None,
                hidden: false,
                priority: 0,
            }],
            wifi_country: Some("US".into()),
            ..Network::default()
        };
        let base: Table = "version = 1\nsystem.hostname = \"x\"".parse().unwrap();
        let mut resolved = resolve_table(base, &MachineFacts::default()).unwrap();
        resolved.inherit_network(&fallback).unwrap();
        assert_eq!(resolved.config.network.wifi.len(), 1);
        assert_eq!(resolved.config.network.wifi_country.as_deref(), Some("US"));

        let own: Table = "version = 1\nsystem.hostname = \"x\"\n[[network.wifi]]\nssid = \"mine\""
            .parse()
            .unwrap();
        let mut resolved = resolve_table(own, &MachineFacts::default()).unwrap();
        resolved.inherit_network(&fallback).unwrap();
        let ssids: Vec<_> = resolved
            .config
            .network
            .wifi
            .iter()
            .map(|w| &w.ssid)
            .collect();
        assert_eq!(ssids, ["mine"]);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("500G", "t").unwrap(), 500 << 30);
        assert_eq!(parse_size("4TiB", "t").unwrap(), 4 << 40);
        parse_size("4X", "t").unwrap_err();
    }
}
