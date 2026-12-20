use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::matching::{self, NetInterface};
use crate::{
    EapMethod, Enterprise, Error, InnerAuth, Network, NetworkConfig, StaticNetwork, Wifi,
    WifiSecurity, sys,
};

pub const RUNTIME_CONNECTIONS: &str = "/run/NetworkManager/system-connections";
pub const PERSISTENT_CONNECTIONS: &str = "etc/NetworkManager/system-connections";
pub const REGDOM_MODPROBE: &str = "etc/modprobe.d/readymade-auto-wifi.conf";
pub const CERT_DIR: &str = "/etc/pki/readymade-auto/8021x";
const FILE_PREFIX: &str = "readymade-auto-";
// above NetworkManager's auto-created "Wired connection 1", so the 802.1X one wins
const WIRED_8021X_PRIORITY: i32 = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub file_name: String,
    pub contents: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertCopy {
    pub from: PathBuf,
    pub to: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prepared {
    pub connections: Vec<Connection>,
    pub certs: Vec<CertCopy>,
}

#[must_use]
pub fn needs_connections(network: &Network) -> bool {
    !network.wifi.is_empty()
        || network.wired_8021x.is_some()
        || network.config == NetworkConfig::Static
}

// plain dhcp on ethernet is NetworkManager's default, so that case writes nothing
pub fn connections(network: &Network, nics: &[NetInterface]) -> Result<Prepared, Error> {
    let static_on = match (network.config, &network.static_) {
        (NetworkConfig::Static, Some(static_)) => {
            let nic =
                matching::select_nic(static_.matcher.as_ref(), nics, !network.wifi.is_empty())?;
            Some((static_, nic))
        }
        _ => None,
    };

    let mut out = Prepared::default();
    for (i, wifi) in network.wifi.iter().enumerate() {
        let stem = format!("{FILE_PREFIX}wifi-{}", i + 1);
        let static_wifi = static_on.filter(|(_, nic)| nic.wireless);
        let mut contents = wifi_keyfile(wifi, static_wifi);
        if let Some(login) = &wifi.enterprise {
            contents.push_str(&eap_section(login, &stem, &mut out.certs));
        }
        out.connections.push(Connection {
            file_name: format!("{stem}.nmconnection"),
            contents,
        });
    }
    let static_wired = static_on.filter(|(_, nic)| !nic.wireless);
    if static_wired.is_some() || network.wired_8021x.is_some() {
        let stem = format!("{FILE_PREFIX}wired");
        let mut contents = wired_keyfile(static_wired, network.wired_8021x.is_some());
        if let Some(login) = &network.wired_8021x {
            contents.push_str(&eap_section(login, &stem, &mut out.certs));
        }
        out.connections.push(Connection {
            file_name: format!("{stem}.nmconnection"),
            contents,
        });
    }
    Ok(out)
}

fn eap_section(login: &Enterprise, stem: &str, certs: &mut Vec<CertCopy>) -> String {
    let mut cert = |kind: &str, from: &Path| {
        let ext = from.extension().map_or_else(String::new, |e| {
            format!(".{}", e.to_string_lossy().to_ascii_lowercase())
        });
        let to = Path::new(CERT_DIR).join(stem).join(format!("{kind}{ext}"));
        certs.push(CertCopy {
            from: from.to_owned(),
            to: to.clone(),
        });
        to
    };

    let mut out = String::new();
    let method = match login.method {
        EapMethod::Peap => "peap",
        EapMethod::Ttls => "ttls",
        EapMethod::Tls => "tls",
        EapMethod::Pwd => "pwd",
    };
    _ = writeln!(out, "\n[802-1x]");
    _ = writeln!(out, "eap={method};");
    _ = writeln!(out, "identity={}", escape(&login.identity));
    if let Some(anonymous) = &login.anonymous_identity {
        _ = writeln!(out, "anonymous-identity={}", escape(anonymous));
    }
    if let Some(password) = &login.password {
        _ = writeln!(out, "password={}", escape(password));
    }
    let inner = match (login.method, login.inner) {
        (EapMethod::Peap, None) => Some(("phase2-auth", "mschapv2")),
        (EapMethod::Peap | EapMethod::Ttls, Some(inner)) => Some(phase2(login.method, inner)),
        _ => None,
    };
    if let Some((key, value)) = inner {
        _ = writeln!(out, "{key}={value}");
    }
    if let Some(version) = login.peap_version {
        _ = writeln!(out, "phase1-peapver={version}");
    }
    if let Some(ca) = &login.ca_cert {
        _ = writeln!(out, "ca-cert={}", cert("ca", ca).display());
    }
    if login.system_ca_certs {
        _ = writeln!(out, "system-ca-certs=true");
    }
    if let Some(domain) = &login.domain {
        _ = writeln!(out, "domain-suffix-match={}", escape(domain));
    }
    if let Some(client) = &login.client_cert {
        let client = cert("client", client);
        let key = login
            .private_key
            .as_deref()
            .map_or_else(|| client.clone(), |key| cert("key", key));
        _ = writeln!(out, "client-cert={}", client.display());
        _ = writeln!(out, "private-key={}", key.display());
        match &login.private_key_password {
            Some(password) => _ = writeln!(out, "private-key-password={}", escape(password)),
            // otherwise NetworkManager waits for an agent to ask for a password nobody will type
            None => _ = writeln!(out, "private-key-password-flags=4"),
        }
    }
    out
}

const fn phase2(method: EapMethod, inner: InnerAuth) -> (&'static str, &'static str) {
    match (method, inner) {
        (EapMethod::Ttls, InnerAuth::EapMschapv2) => ("phase2-autheap", "mschapv2"),
        (EapMethod::Ttls, InnerAuth::Gtc) => ("phase2-autheap", "gtc"),
        (EapMethod::Ttls, InnerAuth::Md5) => ("phase2-autheap", "md5"),
        (_, InnerAuth::Pap) => ("phase2-auth", "pap"),
        (_, InnerAuth::Chap) => ("phase2-auth", "chap"),
        (_, InnerAuth::Mschap) => ("phase2-auth", "mschap"),
        (_, InnerAuth::Mschapv2 | InnerAuth::EapMschapv2) => ("phase2-auth", "mschapv2"),
        (_, InnerAuth::Gtc) => ("phase2-auth", "gtc"),
        (_, InnerAuth::Md5) => ("phase2-auth", "md5"),
    }
}

fn wifi_keyfile(wifi: &Wifi, static_on: Option<(&StaticNetwork, &NetInterface)>) -> String {
    let mut out = String::new();
    _ = writeln!(out, "[connection]");
    _ = writeln!(
        out,
        "id={}",
        escape(&format!("readymade-auto {}", wifi.ssid))
    );
    _ = writeln!(out, "type=wifi");
    _ = writeln!(out, "autoconnect=true");
    _ = writeln!(out, "autoconnect-priority={}", wifi.priority);
    if let Some((_, nic)) = static_on {
        _ = writeln!(out, "interface-name={}", nic.name);
    }
    _ = writeln!(out, "\n[wifi]");
    _ = writeln!(out, "mode=infrastructure");
    _ = writeln!(out, "ssid={}", ssid_value(&wifi.ssid));
    if wifi.hidden {
        _ = writeln!(out, "hidden=true");
    }
    let key_mgmt = match wifi.security() {
        WifiSecurity::Open => None,
        WifiSecurity::Wpa2 => Some("wpa-psk"),
        WifiSecurity::Wpa3 => Some("sae"),
        WifiSecurity::Wpa2Enterprise => Some("wpa-eap"),
        // plain wpa-eap only tries Suite B when PMF is required, which this key-mgmt turns on
        WifiSecurity::Wpa3Enterprise192 => Some("wpa-eap-suite-b-192"),
    };
    if let Some(key_mgmt) = key_mgmt {
        _ = writeln!(out, "\n[wifi-security]");
        _ = writeln!(out, "key-mgmt={key_mgmt}");
        if let Some(password) = &wifi.password {
            _ = writeln!(out, "psk={}", escape(password));
        }
    }
    write_ip(&mut out, static_on.map(|(s, _)| s));
    out
}

fn wired_keyfile(static_on: Option<(&StaticNetwork, &NetInterface)>, uses_8021x: bool) -> String {
    let mut out = String::new();
    _ = writeln!(out, "[connection]");
    _ = writeln!(out, "id=readymade-auto wired");
    _ = writeln!(out, "type=ethernet");
    _ = writeln!(out, "autoconnect=true");
    if uses_8021x {
        _ = writeln!(out, "autoconnect-priority={WIRED_8021X_PRIORITY}");
    }
    if let Some((_, nic)) = static_on {
        _ = writeln!(out, "interface-name={}", nic.name);
    }
    _ = writeln!(out, "\n[ethernet]");
    write_ip(&mut out, static_on.map(|(s, _)| s));
    out
}

fn write_ip(out: &mut String, static_: Option<&StaticNetwork>) {
    let Some(static_) = static_ else {
        _ = write!(out, "\n[ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n");
        return;
    };
    let v6 = static_.address.contains(':');
    let dns = |want_v6: bool| {
        static_
            .dns
            .iter()
            .filter(|d| d.contains(':') == want_v6)
            .fold(String::new(), |mut s, d| {
                s.push_str(d);
                s.push(';');
                s
            })
    };
    for (section, is_v6) in [("ipv4", false), ("ipv6", true)] {
        _ = writeln!(out, "\n[{section}]");
        if is_v6 == v6 {
            _ = writeln!(out, "method=manual");
            match &static_.gateway {
                Some(gateway) => _ = writeln!(out, "address1={},{gateway}", static_.address),
                None => _ = writeln!(out, "address1={}", static_.address),
            }
        } else {
            _ = writeln!(out, "method=auto");
        }
        let servers = dns(is_v6);
        if !servers.is_empty() {
            _ = writeln!(out, "dns={servers}");
            // a static box shouldn't quietly pick up dns from a stray router advertisement
            _ = writeln!(out, "ignore-auto-dns=true");
        }
    }
}

// GLib keyfile strings need backslashes and a leading space escaped.
// control characters can't get this far, validation rejects them.
fn escape(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\");
    escaped
        .strip_prefix(' ')
        .map_or_else(|| escaped.clone(), |rest| format!("\\s{rest}"))
}

// NetworkManager reads an ssid with `;` in it as a list of byte values, so those get written
// in that form on purpose
fn ssid_value(ssid: &str) -> String {
    if ssid.contains(';') || ssid.contains('\\') || ssid.starts_with(' ') || ssid.ends_with(' ') {
        ssid.bytes().fold(String::new(), |mut s, b| {
            _ = write!(s, "{b};");
            s
        })
    } else {
        ssid.to_owned()
    }
}

// `root` is where /etc lives (`/` in the installer and at first boot), `base` is the config
// dir the cert paths are relative to
pub fn write_certs(root: &Path, base: &Path, certs: &[CertCopy]) -> Result<(), Error> {
    for cert in certs {
        let from = base.join(&cert.from);
        let contents =
            std::fs::read(&from).map_err(|e| Error::Read(from.display().to_string(), e))?;
        let to = root.join(cert.to.strip_prefix("/").unwrap_or(&cert.to));
        sys::write_private(&to, &contents)?;
    }
    if !certs.is_empty()
        && let Err(e) = sys::run(
            Command::new("restorecon")
                .arg("-R")
                .arg(root.join(CERT_DIR.trim_start_matches('/'))),
        )
    {
        // only matters with SELinux on, and wpa_supplicant's denial will say so loudly
        tracing::warn!("couldn't relabel 802.1X certs: {e}");
    }
    Ok(())
}

pub fn write_connections(dir: &Path, connections: &[Connection]) -> Result<(), Error> {
    sys::create_private_dir(dir)?;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(FILE_PREFIX) {
                std::fs::remove_file(entry.path()).map_err(|e| {
                    sys::io(format!("couldn't remove {}", entry.path().display()), e)
                })?;
            }
        }
    }
    for connection in connections {
        sys::write_private(
            &dir.join(&connection.file_name),
            connection.contents.as_bytes(),
        )?;
    }
    Ok(())
}

pub fn write_persistent(
    root: &Path,
    base: &Path,
    network: &Network,
    nics: &[NetInterface],
) -> Result<(), Error> {
    if needs_connections(network) {
        let prepared = connections(network, nics)?;
        write_certs(root, base, &prepared.certs)?;
        write_connections(&root.join(PERSISTENT_CONNECTIONS), &prepared.connections)?;
    }
    if let Some(country) = &network.wifi_country {
        sys::write_with_mode(
            &root.join(REGDOM_MODPROBE),
            format!("options cfg80211 ieee80211_regdom={country}\n").as_bytes(),
            0o644,
        )?;
    }
    Ok(())
}

// the installer only needs this for fetching over HTTP or pulling a remote image, so a
// connection that never comes up is just a warning here. whatever needed the network fails
// with a clearer error of its own.
pub fn bring_up_in_installer(network: &Network, base: &Path) -> Result<(), Error> {
    if !needs_connections(network) {
        return Ok(());
    }
    sys::run(Command::new("nmcli").arg("--version")).map_err(|_| {
        Error::Invalid(
            "[network] needs NetworkManager in the installer, but `nmcli` isn't there".to_owned(),
        )
    })?;
    if let Some(country) = &network.wifi_country
        && let Err(e) = sys::run(Command::new("iw").args(["reg", "set", country]))
    {
        tracing::warn!("couldn't set the wifi country to {country}: {e}");
    }

    let nics = matching::net_interfaces()?;
    let prepared = connections(network, &nics)?;
    write_certs(Path::new("/"), base, &prepared.certs)?;
    write_connections(Path::new(RUNTIME_CONNECTIONS), &prepared.connections)?;
    sys::run(Command::new("nmcli").args(["connection", "reload"]))?;

    let started = Instant::now();
    while started.elapsed() < CONNECT_TIMEOUT {
        let state = sys::run(Command::new("nmcli").args(["-t", "-g", "STATE", "general"]))
            .unwrap_or_default();
        if state.trim().starts_with("connected") {
            tracing::info!("network is up");
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    tracing::warn!("network didn't come up within {CONNECT_TIMEOUT:?}, carrying on");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn wifi(ssid: &str, password: Option<&str>) -> Wifi {
        Wifi {
            ssid: ssid.into(),
            password: password.map(Into::into),
            security: None,
            enterprise: None,
            hidden: false,
            priority: 0,
        }
    }

    fn login(method: EapMethod) -> Enterprise {
        Enterprise {
            method,
            identity: "alice@corp.example".into(),
            anonymous_identity: None,
            password: Some("s3cret".into()),
            inner: None,
            peap_version: None,
            ca_cert: None,
            system_ca_certs: false,
            domain: None,
            client_cert: None,
            private_key: None,
            private_key_password: None,
        }
    }

    fn wlan() -> NetInterface {
        NetInterface {
            name: "wlan0".into(),
            wireless: true,
            ..NetInterface::default()
        }
    }

    fn only(prepared: Prepared) -> Connection {
        let [conn] = <[Connection; 1]>::try_from(prepared.connections).unwrap();
        conn
    }

    #[test]
    fn dhcp_wifi_keyfile() {
        let network = Network {
            wifi: vec![wifi("fyra-edge", Some("hunter2hunter2"))],
            ..Network::default()
        };
        let conn = only(connections(&network, &[wlan()]).unwrap());
        assert_eq!(conn.file_name, "readymade-auto-wifi-1.nmconnection");
        let text = conn.contents;
        assert!(text.contains("ssid=fyra-edge\n"), "{text}");
        assert!(text.contains("key-mgmt=wpa-psk\n"), "{text}");
        assert!(text.contains("psk=hunter2hunter2\n"), "{text}");
        assert!(text.contains("[ipv4]\nmethod=auto"), "{text}");
        assert!(!text.contains("interface-name"), "{text}");
    }

    #[test]
    fn wpa3_open_and_hidden() {
        let mut sae = wifi("lab", Some("correct horse"));
        sae.security = Some(WifiSecurity::Wpa3);
        sae.hidden = true;
        let network = Network {
            wifi: vec![sae, wifi("cafe", None)],
            ..Network::default()
        };
        let conns = connections(&network, &[wlan()]).unwrap().connections;
        let [sae, open] = conns.as_slice() else {
            panic!("{conns:?}")
        };
        assert!(sae.contents.contains("key-mgmt=sae\n"));
        assert!(sae.contents.contains("hidden=true\n"));
        assert!(!open.contents.contains("[wifi-security]"));
    }

    #[test]
    fn static_on_wifi_only_box() {
        let network = Network {
            config: NetworkConfig::Static,
            static_: Some(StaticNetwork {
                address: "10.0.0.20/24".into(),
                gateway: Some("10.0.0.1".into()),
                dns: vec!["10.0.0.1".into(), "fd00::1".into()],
                matcher: None,
            }),
            wifi: vec![wifi("fyra-edge", Some("hunter2hunter2"))],
            ..Network::default()
        };
        let nics = [
            NetInterface {
                name: "end0".into(),
                ..NetInterface::default()
            },
            wlan(),
        ];
        let text = only(connections(&network, &nics).unwrap()).contents;
        assert!(text.contains("interface-name=wlan0\n"), "{text}");
        assert!(
            text.contains("[ipv4]\nmethod=manual\naddress1=10.0.0.20/24,10.0.0.1\ndns=10.0.0.1;\n"),
            "{text}"
        );
        assert!(
            text.contains("[ipv6]\nmethod=auto\ndns=fd00::1;\n"),
            "{text}"
        );
    }

    #[test]
    fn static_wired_gets_its_own_keyfile() {
        let network = Network {
            config: NetworkConfig::Static,
            static_: Some(StaticNetwork {
                address: "10.0.0.5/24".into(),
                gateway: None,
                dns: Vec::new(),
                matcher: None,
            }),
            ..Network::default()
        };
        let nics = [NetInterface {
            name: "enp1s0".into(),
            has_link: true,
            ..NetInterface::default()
        }];
        let conn = only(connections(&network, &nics).unwrap());
        assert_eq!(conn.file_name, "readymade-auto-wired.nmconnection");
        assert!(conn.contents.contains("interface-name=enp1s0\n"));
        assert!(conn.contents.contains("address1=10.0.0.5/24\n"));
        assert!(!conn.contents.contains("[802-1x]"));
    }

    #[test]
    fn peap_wifi_with_ca_from_the_partition() {
        let mut corp = wifi("corp", None);
        let mut peap = login(EapMethod::Peap);
        peap.anonymous_identity = Some("anonymous@corp.example".into());
        peap.ca_cert = Some("certs/corp-ca.PEM".into());
        peap.domain = Some("radius.corp.example".into());
        corp.enterprise = Some(peap);
        let network = Network {
            wifi: vec![corp],
            ..Network::default()
        };
        let prepared = connections(&network, &[wlan()]).unwrap();
        let text = &prepared.connections.first().unwrap().contents;
        assert!(text.contains("key-mgmt=wpa-eap\n"), "{text}");
        assert!(
            text.contains("\n[802-1x]\neap=peap;\nidentity=alice@corp.example\n"),
            "{text}"
        );
        assert!(
            text.contains("anonymous-identity=anonymous@corp.example\n"),
            "{text}"
        );
        assert!(text.contains("phase2-auth=mschapv2\n"), "{text}");
        assert!(
            text.contains("ca-cert=/etc/pki/readymade-auto/8021x/readymade-auto-wifi-1/ca.pem\n"),
            "{text}"
        );
        assert!(
            text.contains("domain-suffix-match=radius.corp.example\n"),
            "{text}"
        );
        assert!(!text.contains("psk="), "{text}");
        assert_eq!(
            prepared.certs,
            [CertCopy {
                from: "certs/corp-ca.PEM".into(),
                to: "/etc/pki/readymade-auto/8021x/readymade-auto-wifi-1/ca.pem".into(),
            }]
        );
    }

    #[test]
    fn ttls_inner_auth_mapping() {
        assert_eq!(
            phase2(EapMethod::Ttls, InnerAuth::Mschapv2),
            ("phase2-auth", "mschapv2")
        );
        assert_eq!(
            phase2(EapMethod::Ttls, InnerAuth::EapMschapv2),
            ("phase2-autheap", "mschapv2")
        );
        assert_eq!(
            phase2(EapMethod::Ttls, InnerAuth::Pap),
            ("phase2-auth", "pap")
        );
        assert_eq!(
            phase2(EapMethod::Peap, InnerAuth::Gtc),
            ("phase2-auth", "gtc")
        );
    }

    #[test]
    fn tls_bundle_and_wired_8021x() {
        let mut tls = login(EapMethod::Tls);
        tls.password = None;
        tls.client_cert = Some("certs/device.p12".into());
        tls.system_ca_certs = true;
        let network = Network {
            wired_8021x: Some(tls),
            ..Network::default()
        };
        let prepared = connections(&network, &[]).unwrap();
        let text = &prepared.connections.first().unwrap().contents;
        assert!(
            text.contains("type=ethernet\nautoconnect=true\nautoconnect-priority=10\n"),
            "{text}"
        );
        assert!(text.contains("eap=tls;\n"), "{text}");
        assert!(text.contains("system-ca-certs=true\n"), "{text}");
        let bundle = "/etc/pki/readymade-auto/8021x/readymade-auto-wired/client.p12";
        assert!(
            text.contains(&format!("client-cert={bundle}\nprivate-key={bundle}\n")),
            "{text}"
        );
        assert!(text.contains("private-key-password-flags=4\n"), "{text}");
        assert!(!text.contains("interface-name"), "{text}");
        assert_eq!(prepared.certs.len(), 1);
    }

    #[test]
    fn suite_b_key_mgmt() {
        let mut net = wifi("gov", None);
        net.security = Some(WifiSecurity::Wpa3Enterprise192);
        let mut tls = login(EapMethod::Tls);
        tls.password = None;
        tls.client_cert = Some("c.pem".into());
        tls.private_key = Some("k.pem".into());
        net.enterprise = Some(tls);
        let network = Network {
            wifi: vec![net],
            ..Network::default()
        };
        let text = only(connections(&network, &[wlan()]).unwrap()).contents;
        assert!(text.contains("key-mgmt=wpa-eap-suite-b-192\n"), "{text}");
        assert!(text.contains("/client.pem\nprivate-key=/etc/pki/readymade-auto/8021x/readymade-auto-wifi-1/key.pem\n"), "{text}");
    }

    #[test]
    fn certs_land_under_the_root_as_0600() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("certs")).unwrap();
        std::fs::write(base.path().join("certs/ca.pem"), "pem").unwrap();
        let root = tempfile::tempdir().unwrap();
        let cert = CertCopy {
            from: "certs/ca.pem".into(),
            to: "/etc/pki/readymade-auto/8021x/x/ca.pem".into(),
        };
        write_certs(root.path(), base.path(), &[cert]).unwrap();
        let landed = root.path().join("etc/pki/readymade-auto/8021x/x/ca.pem");
        assert_eq!(std::fs::read_to_string(&landed).unwrap(), "pem");
        assert_eq!(
            std::fs::metadata(&landed).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn awkward_ssids_and_passwords() {
        assert_eq!(ssid_value("a;b"), "97;59;98;");
        assert_eq!(ssid_value("plain name"), "plain name");
        assert_eq!(escape(r" back\slash"), r"\sback\\slash");
    }

    #[test]
    fn writing_replaces_old_files_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("readymade-auto-wifi-9.nmconnection"), "old").unwrap();
        std::fs::write(dir.path().join("mine.nmconnection"), "keep").unwrap();
        let conn = Connection {
            file_name: "readymade-auto-wifi-1.nmconnection".into(),
            contents: "new".into(),
        };
        write_connections(dir.path(), &[conn]).unwrap();
        assert!(
            !dir.path()
                .join("readymade-auto-wifi-9.nmconnection")
                .exists()
        );
        assert!(dir.path().join("mine.nmconnection").exists());
        let mode = std::fs::metadata(dir.path().join("readymade-auto-wifi-1.nmconnection"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
