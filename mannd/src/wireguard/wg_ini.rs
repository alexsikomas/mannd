//! `WireGuard` INI parser and profile listing.

use std::{
    ffi::OsStr,
    io::{self, Write},
    net::IpAddr,
    path::{Component, Path},
};

use crate::{error::ManndError, safe_fs::SafeDir, utils::str_to_ip, wireguard::WG_DIR};

#[derive(Default, PartialEq, Eq)]
pub struct WgInterface {
    pub private_key: Option<String>,
    pub listen_port: Option<String>,
    pub addresses: Vec<String>,
    pub mtu: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
pub struct WgPeer {
    pub public_key: Option<String>,
    pub preshared_key: Option<String>,
    pub endpoint: Option<String>,
    pub allowed_ips: Vec<String>,
    pub persistent_keepalive: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
pub struct WgConfig {
    pub interface: WgInterface,
    pub peers: Vec<WgPeer>,
}

pub fn list_wg_profiles(dir: &Path) -> Result<Vec<String>, ManndError> {
    let safe_dir = match SafeDir::open_system_dir(dir) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };

    Ok(list_conf_files(&safe_dir)?)
}

fn list_conf_files(safe_dir: &SafeDir) -> io::Result<Vec<String>> {
    let mut names: Vec<String> = safe_dir
        .list_regular_files()?
        .into_iter()
        .filter(|name| is_conf_filename(name))
        .collect();
    names.sort();
    Ok(names)
}

impl WgConfig {
    pub fn parse(path: &Path) -> Result<Self, ManndError> {
        const MAX_CONFIG_SIZE: usize = 1024 * 1024;
        let filename = profile_filename(path)?;
        let directory = SafeDir::open_system_dir(Path::new(WG_DIR))?;
        let contents = directory
            .read_root_file_to_string(filename, MAX_CONFIG_SIZE)
            .map_err(|e| ManndError::OperationFailed(format!("{}: {e}", path.display())))?;
        Ok(Self::parse_str(&contents))
    }

    pub fn parse_str(conf: &str) -> Self {
        enum Section {
            None,
            Interface,
            Peer,
            Other,
        }

        let mut config = Self::default();
        let mut section = Section::None;

        for line in conf.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = match name.trim() {
                    "Interface" => Section::Interface,
                    "Peer" => {
                        config.peers.push(WgPeer::default());
                        Section::Peer
                    }
                    _ => Section::Other,
                };
            } else if let Some((k, v)) = line.split_once('=') {
                let (k, v) = (k.trim(), v.trim());
                match section {
                    Section::Interface => match k {
                        "PrivateKey" => config.interface.private_key = Some(v.to_owned()),
                        "ListenPort" => config.interface.listen_port = Some(v.to_owned()),
                        "Address" => config.interface.addresses.push(v.to_owned()),
                        "MTU" => config.interface.mtu = Some(v.to_owned()),
                        _ => {}
                    },
                    Section::Peer => {
                        if let Some(peer) = config.peers.last_mut() {
                            match k {
                                "PublicKey" => peer.public_key = Some(v.to_owned()),
                                "PresharedKey" => peer.preshared_key = Some(v.to_owned()),
                                "Endpoint" => peer.endpoint = Some(v.to_owned()),
                                "AllowedIPs" => peer.allowed_ips.push(v.to_owned()),
                                "PersistentKeepalive" => {
                                    peer.persistent_keepalive = Some(v.to_owned());
                                }
                                _ => {}
                            }
                        }
                    }
                    Section::None | Section::Other => {}
                }
            }
        }

        config
    }

    pub fn addresses(&self) -> Result<Vec<(IpAddr, u8)>, ManndError> {
        let mut out = Vec::new();
        for raw in &self.interface.addresses {
            out.extend(parse_prefixes(raw)?);
        }
        if out.is_empty() {
            return Err(ManndError::WgIps);
        }
        Ok(out)
    }

    pub fn allowed_ips(&self) -> Result<Vec<(IpAddr, u8)>, ManndError> {
        if self.peers.is_empty() {
            return Err(ManndError::SectionNotFound("Peer".into()));
        }
        let mut out = Vec::new();
        for peer in &self.peers {
            for raw in &peer.allowed_ips {
                out.extend(parse_prefixes(raw)?);
            }
        }
        if out.is_empty() {
            return Err(ManndError::PropertyNotFound("AllowedIPs".into()));
        }
        Ok(out)
    }

    pub fn mtu(&self) -> Result<Option<u32>, ManndError> {
        self.interface
            .mtu
            .as_deref()
            .map(|m| {
                m.parse()
                    .map_err(|_| ManndError::InvalidPropertyFormat(format!("invalid MTU: {m}")))
            })
            .transpose()
    }

    // `wg setconf` rejects wg-quick keys (Address, DNS, MTU) and requires FwMark
    // so encrypted packets bypass the tunnel routing rule.
    pub fn write_setconf<W: Write>(&self, writer: &mut W, fwmark: u8) -> Result<(), ManndError> {
        let private_key = self
            .interface
            .private_key
            .as_deref()
            .ok_or_else(|| ManndError::PropertyNotFound("PrivateKey".into()))?;
        if self.peers.is_empty() {
            return Err(ManndError::SectionNotFound("Peer".into()));
        }

        writeln!(writer, "[Interface]")?;
        writeln!(writer, "PrivateKey = {private_key}")?;
        if let Some(port) = &self.interface.listen_port {
            writeln!(writer, "ListenPort = {port}")?;
        }
        writeln!(writer, "FwMark = {fwmark}")?;
        writeln!(writer)?;

        for peer in &self.peers {
            writeln!(writer, "[Peer]")?;
            if let Some(key) = &peer.public_key {
                writeln!(writer, "PublicKey = {key}")?;
            }
            if let Some(psk) = &peer.preshared_key {
                writeln!(writer, "PresharedKey = {psk}")?;
            }
            if let Some(endpoint) = &peer.endpoint {
                writeln!(writer, "Endpoint = {endpoint}")?;
            }
            if !peer.allowed_ips.is_empty() {
                writeln!(writer, "AllowedIPs = {}", peer.allowed_ips.join(", "))?;
            }
            if let Some(keepalive) = &peer.persistent_keepalive {
                writeln!(writer, "PersistentKeepalive = {keepalive}")?;
            }
            writeln!(writer)?;
        }

        writer.flush()?;
        Ok(())
    }
}

fn is_conf_filename(name: &str) -> bool {
    name != ".conf" && Path::new(name).extension().is_some_and(|ext| ext == "conf")
}

fn parse_prefixes(list: &str) -> Result<Vec<(IpAddr, u8)>, ManndError> {
    list.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (addr, prefix) = entry.split_once('/').unwrap_or((entry, ""));
            let addr = str_to_ip(addr)?;
            let prefix = match prefix.is_empty() {
                true if addr.is_ipv4() => 32,
                true => 128,
                false => prefix.parse().map_err(|_| {
                    ManndError::InvalidPropertyFormat(format!("invalid prefix: {prefix}"))
                })?,
            };
            Ok((addr, prefix))
        })
        .collect()
}

fn profile_filename(path: &Path) -> Result<&str, ManndError> {
    let components: Vec<_> = path.components().collect();
    let filename = match components.as_slice() {
        [Component::Normal(filename)] => filename,
        [
            Component::RootDir,
            Component::Normal(etc),
            Component::Normal(wireguard),
            Component::Normal(filename),
        ] if etc == &OsStr::new("etc") && wireguard == &OsStr::new("wireguard") => filename,
        _ => {
            return Err(ManndError::OperationFailed(
                "WireGuard profile must be a filename under /etc/wireguard".into(),
            ));
        }
    };

    let filename = filename.to_str().ok_or_else(|| {
        ManndError::OperationFailed("WireGuard profile name is not valid UTF-8".into())
    })?;
    if !is_conf_filename(filename) {
        return Err(ManndError::OperationFailed(
            "WireGuard profile must have a .conf extension".into(),
        ));
    }
    Ok(filename)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_paths_only_select_wireguard_filenames() {
        assert_eq!(
            profile_filename(Path::new("/etc/wireguard/home.conf")).unwrap(),
            "home.conf"
        );
        assert_eq!(
            profile_filename(Path::new("home.conf")).unwrap(),
            "home.conf"
        );

        for path in [
            "/etc/shadow",
            "../../etc/wireguard/home.conf",
            "/etc/wireguard/../../etc/shadow.conf",
            "/etc/wireguard/nested/home.conf",
            "/etc/wireguard/home.txt",
        ] {
            assert!(profile_filename(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn parses_sections_comments_whitespace_and_values_with_equals() {
        let config = WgConfig::parse_str(
            "  # comment\n\n [Interface] \n # ignored assignment = value\n PrivateKey = key==value \n ListenPort=51820\n\n[Peer]\n PublicKey = peer-key\n PresharedKey = psk==1\n PersistentKeepalive = 25\n",
        );

        assert_eq!(config.interface.private_key.as_deref(), Some("key==value"));
        assert_eq!(config.interface.listen_port.as_deref(), Some("51820"));
        assert_eq!(config.interface.addresses, Vec::<String>::new());
        assert_eq!(config.peers.len(), 1);
        assert_eq!(config.peers[0].public_key.as_deref(), Some("peer-key"));
        assert_eq!(config.peers[0].preshared_key.as_deref(), Some("psk==1"));
        assert_eq!(config.peers[0].persistent_keepalive.as_deref(), Some("25"));
    }

    #[test]
    fn parses_addresses_and_allowed_ips_across_multiple_peers() {
        let config = WgConfig::parse_str(
            "[Interface]\nAddress = 10.2.0.5/32, 10.3.0.0/24\n\
             [Peer]\nAllowedIPs = 0.0.0.0/0,::/0\n\
             [Peer]\nAllowedIPs = 10.9.9.9\n",
        );

        assert_eq!(
            config.addresses().unwrap(),
            vec![
                ("10.2.0.5".parse::<IpAddr>().unwrap(), 32),
                ("10.3.0.0".parse::<IpAddr>().unwrap(), 24),
            ]
        );
        assert_eq!(
            config.allowed_ips().unwrap(),
            vec![
                ("0.0.0.0".parse::<IpAddr>().unwrap(), 0),
                ("::".parse::<IpAddr>().unwrap(), 0),
                ("10.9.9.9".parse::<IpAddr>().unwrap(), 32),
            ]
        );

        let v6 = WgConfig::parse_str("[Interface]\nAddress = fd00::2\n[Peer]\nAllowedIPs = ::/0\n");
        assert_eq!(
            v6.addresses().unwrap(),
            vec![("fd00::2".parse::<IpAddr>().unwrap(), 128)]
        );
    }

    #[test]
    fn reports_missing_address_or_peers() {
        let config = WgConfig::parse_str("[Interface]\nPrivateKey = key\n");
        assert!(matches!(config.addresses(), Err(ManndError::WgIps)));

        let config = WgConfig::parse_str("[Interface]\nAddress = 10.0.0.1/32\n");
        assert!(matches!(
            config.allowed_ips(),
            Err(ManndError::SectionNotFound(section)) if section == "Peer"
        ));

        let no_allowed =
            WgConfig::parse_str("[Interface]\nPrivateKey = k\n[Peer]\nPublicKey = p\n");
        assert!(matches!(
            no_allowed.allowed_ips(),
            Err(ManndError::PropertyNotFound(prop)) if prop == "AllowedIPs"
        ));
    }

    #[test]
    fn reads_an_optional_mtu() {
        assert_eq!(WgConfig::parse_str("[Interface]\n").mtu().unwrap(), None);
        assert_eq!(
            WgConfig::parse_str("[Interface]\nMTU = 1380\n")
                .mtu()
                .unwrap(),
            Some(1380)
        );
        assert!(
            WgConfig::parse_str("[Interface]\nMTU = big\n")
                .mtu()
                .is_err()
        );
    }

    #[test]
    fn write_setconf_preserves_multiple_peers_and_filters_wg_quick_fields() {
        let config = WgConfig::parse_str(
            "[Interface]\nPrivateKey = private\nListenPort = 51820\nAddress = 10.0.0.1/32\nDNS = 1.1.1.1\n\
             [Peer]\nPublicKey = pub1\nPresharedKey = psk1\nEndpoint = a.example:51820\nAllowedIPs = 10.0.0.0/24\nPersistentKeepalive = 25\n\
             [Peer]\nPublicKey = pub2\nAllowedIPs = 0.0.0.0/0\n",
        );

        let mut output = Vec::new();
        config.write_setconf(&mut output, 200).unwrap();
        let text = std::str::from_utf8(&output).unwrap();

        assert_eq!(
            text,
            "[Interface]\n\
             PrivateKey = private\n\
             ListenPort = 51820\n\
             FwMark = 200\n\
             \n\
             [Peer]\n\
             PublicKey = pub1\n\
             PresharedKey = psk1\n\
             Endpoint = a.example:51820\n\
             AllowedIPs = 10.0.0.0/24\n\
             PersistentKeepalive = 25\n\
             \n\
             [Peer]\n\
             PublicKey = pub2\n\
             AllowedIPs = 0.0.0.0/0\n\
             \n"
        );

        let missing_key = WgConfig::parse_str("[Interface]\n[Peer]\nPublicKey = pub1\n");
        let mut buf = Vec::new();
        assert!(matches!(
            missing_key.write_setconf(&mut buf, 200),
            Err(ManndError::PropertyNotFound(prop)) if prop == "PrivateKey"
        ));
    }

    #[test]
    fn lists_only_regular_conf_files_sorted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("z.conf"), "").unwrap();
        std::fs::write(dir.path().join("a.conf"), "").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "").unwrap();
        std::fs::write(dir.path().join(".conf"), "").unwrap();
        std::fs::create_dir(dir.path().join("sub.conf")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("a.conf"), dir.path().join("link.conf"))
            .unwrap();

        let uid = unsafe { libc::geteuid() };
        let safe_dir = SafeDir::open_home(dir.path(), uid).unwrap();
        assert_eq!(list_conf_files(&safe_dir).unwrap(), ["a.conf", "z.conf"]);
    }
}
