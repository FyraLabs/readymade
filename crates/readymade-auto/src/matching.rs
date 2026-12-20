use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use glob::Pattern;

use crate::{Config, DiskMatch, DiskType, Error, IfSeveralMatch, NicMatch, Require, parse_size};

const LIVE_MEDIA_MOUNTS: &[&str] = &["/run/initramfs/live", "/run/rootfsbase"];
// /sysroot is the physical root on bootc
const BOOT_MEDIA_MOUNTS: &[&str] = &["/run/initramfs/live", "/run/rootfsbase", "/sysroot", "/"];
const PLACEHOLDER_SERIALS: &[&str] = &[
    "to be filled by o.e.m.",
    "default string",
    "system serial number",
    "not specified",
    "not applicable",
    "none",
    "n/a",
    "0",
    "0123456789",
    "123456789",
];
const SKIPPED_DISK_PREFIXES: &[&str] = &["loop", "zram", "ram", "sr", "fd", "dm-", "md", "nbd"];

#[derive(Debug, Clone, Default)]
pub struct MachineFacts {
    pub macs: Vec<String>,
    pub serial: Option<String>,
}

impl MachineFacts {
    #[must_use]
    pub fn from_system() -> Self {
        let macs = std::fs::read_dir("/sys/class/net")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name() != "lo")
            .filter_map(|entry| read_trimmed(&entry.path().join("address")))
            .filter(|mac| mac != "00:00:00:00:00:00")
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        // unreadable just means match.serial can't match, so it's not worth failing over
        let read_serial = |path: &str| std::fs::read(path).ok().and_then(|raw| usable_serial(&raw));
        let serial = read_serial("/sys/class/dmi/id/product_serial")
            .or_else(|| read_serial("/proc/device-tree/serial-number"));

        Self { macs, serial }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BlockDevice {
    pub path: PathBuf,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub kind: Option<DiskType>,
    pub size: u64,
    pub properties: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct NetInterface {
    pub name: String,
    pub mac: Option<String>,
    pub has_link: bool,
    pub wireless: bool,
    pub properties: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ResolvedDisks {
    pub target: Option<PathBuf>,
    pub data: Vec<PathBuf>,
}

pub fn block_devices() -> Result<Vec<BlockDevice>, Error> {
    let media = disks_backing(LIVE_MEDIA_MOUNTS);
    let mut enumerator = udev::Enumerator::new().map_err(Error::Udev)?;
    enumerator.match_subsystem("block").map_err(Error::Udev)?;
    enumerator
        .match_property("DEVTYPE", "disk")
        .map_err(Error::Udev)?;

    let mut disks: Vec<_> = enumerator
        .scan_devices()
        .map_err(Error::Udev)?
        .filter(|dev| {
            let name = dev.sysname().to_string_lossy();
            !SKIPPED_DISK_PREFIXES.iter().any(|p| name.starts_with(p))
        })
        .filter(|dev| !media.contains(dev.syspath()))
        .filter_map(|dev| block_device(&dev))
        .filter(|disk| disk.size > 0)
        .collect();
    disks.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(disks)
}

fn block_device(dev: &udev::Device) -> Option<BlockDevice> {
    let path = dev.devnode()?.to_owned();
    let properties = properties(dev);
    let name = dev.sysname().to_string_lossy();
    let attr = |key: &str| {
        dev.attribute_value(key)
            .map(|v| v.to_string_lossy().trim().to_owned())
            .filter(|v| !v.is_empty())
    };

    let kind = if name.starts_with("nvme") {
        Some(DiskType::Nvme)
    } else if name.starts_with("mmcblk") {
        Some(DiskType::Mmc)
    } else {
        match attr("queue/rotational").as_deref() {
            Some("1") => Some(DiskType::Hdd),
            Some("0") => Some(DiskType::Ssd),
            _ => None,
        }
    };

    // ID_MODEL swaps spaces for underscores, so prefer sysfs, which keeps the real name
    let model = attr("device/model")
        .or_else(|| attr("device/name"))
        .or_else(|| properties.get("ID_MODEL").map(|m| m.replace('_', " ")));
    let serial = properties
        .get("ID_SERIAL_SHORT")
        .cloned()
        .or_else(|| attr("device/serial"));
    let size = attr("size")
        .and_then(|sectors| sectors.parse::<u64>().ok())
        .map_or(0, |sectors| sectors.saturating_mul(512));

    Some(BlockDevice {
        path,
        model,
        serial,
        kind,
        size,
        properties,
    })
}

pub fn net_interfaces() -> Result<Vec<NetInterface>, Error> {
    let mut enumerator = udev::Enumerator::new().map_err(Error::Udev)?;
    enumerator.match_subsystem("net").map_err(Error::Udev)?;
    let mut nics: Vec<_> = enumerator
        .scan_devices()
        .map_err(Error::Udev)?
        .filter(|dev| dev.parent().is_some())
        .map(|dev| {
            let attr = |key: &str| {
                dev.attribute_value(key)
                    .map(|v| v.to_string_lossy().trim().to_owned())
            };
            NetInterface {
                name: dev.sysname().to_string_lossy().into_owned(),
                mac: attr("address"),
                has_link: attr("carrier").as_deref() == Some("1"),
                wireless: dev.syspath().join("wireless").is_dir()
                    || dev.property_value("DEVTYPE").is_some_and(|t| t == "wlan"),
                properties: properties(&dev),
            }
        })
        .collect();
    nics.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(nics)
}

fn properties(dev: &udev::Device) -> BTreeMap<String, String> {
    dev.properties()
        .map(|p| {
            (
                p.name().to_string_lossy().into_owned(),
                p.value().to_string_lossy().into_owned(),
            )
        })
        .collect()
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read(path).ok().and_then(|raw| trimmed(&raw))
}

// device tree strings end in a NUL and sysfs ones in a newline
fn trimmed(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!text.is_empty()).then(|| text.to_owned())
}

#[must_use]
pub fn usable_serial(raw: &[u8]) -> Option<String> {
    trimmed(raw).filter(|serial| {
        let lower = serial.to_ascii_lowercase();
        !PLACEHOLDER_SERIALS.contains(&lower.as_str())
            && !serial
                .chars()
                .all(|c| c == '0' || c == 'x' || c == 'X' || c == 'F' || c == 'f')
    })
}

pub(crate) fn boot_media_disks() -> BTreeSet<PathBuf> {
    disks_backing(BOOT_MEDIA_MOUNTS)
}

fn disks_backing(mounts: &[&str]) -> BTreeSet<PathBuf> {
    let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return BTreeSet::new();
    };
    mountinfo
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let devnum = fields.nth(2)?;
            let mountpoint = fields.next()?;
            mounts.contains(&mountpoint).then(|| devnum.to_owned())
        })
        .filter_map(|devnum| std::fs::canonicalize(format!("/sys/dev/block/{devnum}")).ok())
        .map(|syspath| {
            // a partition's parent dir in sysfs is its disk
            if syspath.join("partition").exists() {
                syspath
                    .parent()
                    .map_or_else(|| syspath.clone(), Path::to_path_buf)
            } else {
                syspath
            }
        })
        .collect()
}

fn glob(pattern: &str, what: &str) -> Result<Pattern, Error> {
    Pattern::new(pattern).map_err(|e| Error::Invalid(format!("{what}: bad glob `{pattern}`: {e}")))
}

fn glob_matches(pattern: &str, value: Option<&str>, what: &str) -> Result<bool, Error> {
    let pattern = glob(pattern, what)?;
    Ok(value.is_some_and(|v| pattern.matches(v)))
}

pub fn disk_matches(rules: &DiskMatch, disk: &BlockDevice, what: &str) -> Result<bool, Error> {
    let mut results = Vec::new();
    if let Some(model) = &rules.model {
        results.push(glob_matches(model, disk.model.as_deref(), what)?);
    }
    if let Some(serial) = &rules.serial {
        results.push(glob_matches(serial, disk.serial.as_deref(), what)?);
    }
    if let Some(kind) = rules.kind {
        results.push(disk.kind == Some(kind));
    }
    if let Some(min) = &rules.min_size {
        results.push(disk.size >= parse_size(min, what)?);
    }
    if let Some(max) = &rules.max_size {
        results.push(disk.size <= parse_size(max, what)?);
    }
    for (key, pattern) in &rules.udev {
        let value = disk.properties.get(key).map(String::as_str);
        results.push(glob_matches(pattern, value, what)?);
    }
    Ok(match rules.require {
        Require::All => results.iter().all(|r| *r),
        Require::Any => results.iter().any(|r| *r),
    })
}

pub fn select_disk<'a>(
    rules: &DiskMatch,
    disks: &'a [BlockDevice],
    taken: &[PathBuf],
    what: &str,
) -> Result<&'a BlockDevice, Error> {
    let mut matched = Vec::new();
    for disk in disks.iter().filter(|d| !taken.contains(&d.path)) {
        if disk_matches(rules, disk, what)? {
            matched.push(disk);
        }
    }
    match (matched.as_slice(), rules.if_several_match) {
        ([], _) => Err(Error::NoDeviceMatch {
            what: what.to_owned(),
            found: describe_disks(disks),
        }),
        ([only], _) | ([only, ..], IfSeveralMatch::UseFirst) => Ok(only),
        (several, IfSeveralMatch::Stop) => Err(Error::SeveralDevicesMatch {
            what: what.to_owned(),
            found: describe_disks(several.iter().copied()),
        }),
    }
}

pub fn select_nic<'a>(
    rules: Option<&NicMatch>,
    nics: &'a [NetInterface],
    wifi_configured: bool,
) -> Result<&'a NetInterface, Error> {
    // nics come sorted by name, so "first" stays the same across boots
    let what = "network interface";
    let mut found = None;
    if let Some(rules) = rules {
        for nic in nics {
            if nic_matches(rules, nic, what)? {
                found = Some(nic);
                break;
            }
        }
    } else {
        // wifi has no carrier until it joins a network, so it can't win on "has a link"
        found = nics
            .iter()
            .find(|nic| nic.has_link && !nic.wireless)
            .or_else(|| {
                wifi_configured
                    .then(|| nics.iter().find(|nic| nic.wireless))
                    .flatten()
            })
            .or_else(|| nics.iter().find(|nic| nic.has_link));
    }
    found.ok_or_else(|| Error::NoDeviceMatch {
        what: what.to_owned(),
        found: describe_nics(nics),
    })
}

pub fn nic_matches(rules: &NicMatch, nic: &NetInterface, what: &str) -> Result<bool, Error> {
    if let Some(mac) = &rules.mac {
        let mac = mac.to_ascii_lowercase();
        let seen = nic.mac.as_deref().map(str::to_ascii_lowercase);
        if !glob_matches(&mac, seen.as_deref(), what)? {
            return Ok(false);
        }
    }
    if let Some(name) = &rules.name
        && !glob_matches(name, Some(&nic.name), what)?
    {
        return Ok(false);
    }
    for (key, pattern) in &rules.udev {
        if !glob_matches(pattern, nic.properties.get(key).map(String::as_str), what)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn resolve_disks(config: &Config, disks: &[BlockDevice]) -> Result<ResolvedDisks, Error> {
    // a disk only gets picked once, so a loose data-disk rule can't land on the OS disk
    let mut taken = Vec::new();
    let mut pick = |path: Option<&Path>, rules: Option<&DiskMatch>, what: &str| {
        let picked = match (path, rules) {
            (Some(path), _) => std::fs::canonicalize(path)
                .map_err(|e| Error::Invalid(format!("{what}: `{}`: {e}", path.display())))?,
            (None, Some(rules)) => select_disk(rules, disks, &taken, what)?.path.clone(),
            (None, None) => {
                return Err(Error::Invalid(format!("{what}: needs `path` or `match`")));
            }
        };
        if taken.contains(&picked) {
            return Err(Error::Invalid(format!(
                "{what}: `{}` is already used by another entry",
                picked.display()
            )));
        }
        taken.push(picked.clone());
        Ok(picked)
    };

    let target = match (&config.install, &config.target_disk) {
        (Some(_), Some(disk)) => Some(pick(
            disk.path.as_deref(),
            disk.matcher.as_ref(),
            "target-disk",
        )?),
        _ => None,
    };
    let data = config
        .data_disks
        .iter()
        .enumerate()
        .map(|(i, disk)| {
            pick(
                disk.path.as_deref(),
                disk.matcher.as_ref(),
                &format!("data-disks #{}", i + 1),
            )
        })
        .collect::<Result<_, _>>()?;
    Ok(ResolvedDisks { target, data })
}

fn describe_disks<'a>(disks: impl IntoIterator<Item = &'a BlockDevice>) -> String {
    let mut out = String::new();
    for d in disks {
        _ = writeln!(
            out,
            "  {}  model={:?} serial={:?} type={} size={}",
            d.path.display(),
            d.model.as_deref().unwrap_or("?"),
            d.serial.as_deref().unwrap_or("?"),
            d.kind.map_or("?", disk_type_name),
            human_size(d.size),
        );
    }
    if out.is_empty() {
        out.push_str("  (no disks)\n");
    }
    out
}

fn describe_nics(nics: &[NetInterface]) -> String {
    let mut out = String::new();
    for n in nics {
        _ = writeln!(
            out,
            "  {}  mac={} link={}{}",
            n.name,
            n.mac.as_deref().unwrap_or("?"),
            if n.has_link { "up" } else { "down" },
            if n.wireless { " wifi" } else { "" },
        );
    }
    if out.is_empty() {
        out.push_str("  (no interfaces)\n");
    }
    out
}

#[must_use]
pub const fn disk_type_name(kind: DiskType) -> &'static str {
    match kind {
        DiskType::Nvme => "nvme",
        DiskType::Ssd => "ssd",
        DiskType::Hdd => "hdd",
        DiskType::Mmc => "mmc",
    }
}

#[must_use]
pub fn human_size(bytes: u64) -> String {
    const UNITS: &[(&str, u64)] = &[
        ("T", 1 << 40),
        ("G", 1 << 30),
        ("M", 1 << 20),
        ("K", 1 << 10),
    ];
    UNITS.iter().find(|(_, size)| bytes >= *size).map_or_else(
        || format!("{bytes}B"),
        |(unit, size)| format!("{}{unit}", bytes / size),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;

    static DISKS: LazyLock<Vec<BlockDevice>> = LazyLock::new(disks);
    static NICS: LazyLock<Vec<NetInterface>> = LazyLock::new(nics);

    fn disk(path: &str, model: &str, kind: DiskType, size: &str) -> BlockDevice {
        BlockDevice {
            path: path.into(),
            model: Some(model.into()),
            serial: Some(format!("SN-{path}")),
            kind: Some(kind),
            size: parse_size(size, "test").unwrap(),
            properties: BTreeMap::from([("ID_BUS".to_owned(), "ata".to_owned())]),
        }
    }

    fn disks() -> Vec<BlockDevice> {
        vec![
            disk(
                "/dev/nvme0n1",
                "Samsung SSD 990 PRO 1TB",
                DiskType::Nvme,
                "931G",
            ),
            disk("/dev/sda", "ST8000VN004", DiskType::Hdd, "7452G"),
            disk("/dev/sdb", "ST8000VN004", DiskType::Hdd, "7452G"),
        ]
    }

    #[test]
    fn model_glob() {
        let rules = DiskMatch {
            model: Some("Samsung SSD 990*".into()),
            ..DiskMatch::default()
        };
        let picked = select_disk(&rules, &DISKS, &[], "t").unwrap();
        assert_eq!(picked.path, Path::new("/dev/nvme0n1"));
    }

    #[test]
    fn several_stop_and_use_first() {
        let mut rules = DiskMatch {
            kind: Some(DiskType::Hdd),
            ..DiskMatch::default()
        };
        let err = select_disk(&rules, &DISKS, &[], "t").unwrap_err();
        assert!(matches!(err, Error::SeveralDevicesMatch { .. }));

        rules.if_several_match = IfSeveralMatch::UseFirst;
        let picked = select_disk(&rules, &DISKS, &[], "t").unwrap();
        assert_eq!(picked.path, Path::new("/dev/sda"));
    }

    #[test]
    fn taken_disks_are_skipped() {
        let rules = DiskMatch {
            kind: Some(DiskType::Hdd),
            ..DiskMatch::default()
        };
        let picked = select_disk(&rules, &DISKS, &["/dev/sda".into()], "t").unwrap();
        assert_eq!(picked.path, Path::new("/dev/sdb"));
    }

    #[test]
    fn require_any_vs_all() {
        let mut rules = DiskMatch {
            kind: Some(DiskType::Nvme),
            min_size: Some("4T".into()),
            ..DiskMatch::default()
        };
        select_disk(&rules, &DISKS, &[], "t").unwrap_err();
        rules.require = Require::Any;
        rules.if_several_match = IfSeveralMatch::UseFirst;
        let picked = select_disk(&rules, &DISKS, &[], "t").unwrap();
        assert_eq!(picked.path, Path::new("/dev/nvme0n1"));
    }

    #[test]
    fn size_bounds_and_udev() {
        let rules = DiskMatch {
            max_size: Some("1T".into()),
            udev: BTreeMap::from([("ID_BUS".to_owned(), "a*".to_owned())]),
            ..DiskMatch::default()
        };
        let picked = select_disk(&rules, &DISKS, &[], "t").unwrap();
        assert_eq!(picked.path, Path::new("/dev/nvme0n1"));
    }

    #[test]
    fn no_match_lists_disks() {
        let rules = DiskMatch {
            kind: Some(DiskType::Mmc),
            ..DiskMatch::default()
        };
        let err = select_disk(&rules, &DISKS, &[], "target-disk").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/dev/sdb"), "{msg}");
        assert!(msg.contains("ST8000VN004"), "{msg}");
    }

    fn nics() -> Vec<NetInterface> {
        vec![
            NetInterface {
                name: "enp1s0".into(),
                mac: Some("00:11:22:33:44:55".into()),
                has_link: false,
                wireless: false,
                properties: BTreeMap::new(),
            },
            NetInterface {
                name: "enp2s0".into(),
                mac: Some("AA:BB:CC:DD:EE:FF".into()),
                has_link: true,
                wireless: false,
                properties: BTreeMap::new(),
            },
        ]
    }

    #[test]
    fn nic_defaults_to_first_with_link() {
        assert_eq!(select_nic(None, &NICS, false).unwrap().name, "enp2s0");
    }

    #[test]
    fn wifi_only_box_picks_the_wifi_nic() {
        let nics = vec![
            NetInterface {
                name: "end0".into(),
                ..NetInterface::default()
            },
            NetInterface {
                name: "wlan0".into(),
                wireless: true,
                ..NetInterface::default()
            },
        ];
        assert_eq!(select_nic(None, &nics, true).unwrap().name, "wlan0");
        select_nic(None, &nics, false).unwrap_err();
    }

    #[test]
    fn nic_mac_is_case_insensitive() {
        let rules = NicMatch {
            mac: Some("aa:bb:*".into()),
            ..NicMatch::default()
        };
        assert_eq!(
            select_nic(Some(&rules), &NICS, false).unwrap().name,
            "enp2s0"
        );
    }

    #[test]
    fn nic_rules_all_have_to_match() {
        let rules = NicMatch {
            mac: Some("00:11:*".into()),
            name: Some("enp2*".into()),
            ..NicMatch::default()
        };
        select_nic(Some(&rules), &NICS, false).unwrap_err();
    }

    #[test]
    fn device_tree_serial_drops_nul() {
        assert_eq!(
            usable_serial(b"10000000abcdef\0").as_deref(),
            Some("10000000abcdef")
        );
        let serial = usable_serial(b"1000abcd\0").unwrap();
        assert!(Pattern::new("1000*").unwrap().matches(&serial));
    }

    #[test]
    fn placeholder_serials_are_missing() {
        for junk in [
            &b"To Be Filled By O.E.M.\n"[..],
            b"Default string\n",
            b"System Serial Number\n",
            b"0\n",
            b"   \n",
            b"",
            b"00000000\n",
            b"FFFFFFFF\n",
        ] {
            assert_eq!(
                usable_serial(junk),
                None,
                "{:?}",
                String::from_utf8_lossy(junk)
            );
        }
        assert_eq!(usable_serial(b"PF3ABCDE\n").as_deref(), Some("PF3ABCDE"));
    }

    #[test]
    fn sizes_round_trip() {
        assert_eq!(human_size(parse_size("931G", "t").unwrap()), "931G");
        assert_eq!(human_size(512), "512B");
    }
}
