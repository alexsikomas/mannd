//! Wireguard INI parser
//!
//! Custom INI parser as we only need a minimal amount of features.

use std::{
    collections::HashMap,
    ffi::OsStr,
    io::{self, Write},
    net::IpAddr,
    path::{Component, Path},
};

use crate::{error::ManndError, safe_fs::SafeDir, store::WG_DIR, utils::str_to_ip};

pub struct WgConfig {
    pub sections: HashMap<String, HashMap<String, String>>,
}

impl WgConfig {
    pub fn parse(path: &Path) -> Result<Self, ManndError> {
        const MAX_CONFIG_SIZE: usize = 1024 * 1024;
        let filename = profile_filename(path)?;
        let directory = SafeDir::open_system_dir(Path::new(WG_DIR))?;
        let contents = directory
            .read_root_file_to_string(filename, MAX_CONFIG_SIZE)
            .map_err(|_| ManndError::FileNotFound(path.display().to_string()))?;
        Ok(Self::parse_str(&contents))
    }

    #[must_use]
    pub fn parse_str(conf: &str) -> Self {
        let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut current = String::new();

        for line in conf.lines() {
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if line.starts_with('[') && line.ends_with(']') {
                current = line[1..line.len() - 1].to_string();
                sections.entry(current.clone()).or_default();
            } else if let Some((k, v)) = line.split_once('=') {
                sections
                    .entry(current.clone())
                    .or_default()
                    .insert(k.trim().to_string(), v.trim().to_string());
            }
        }

        Self { sections }
    }

    pub fn get(&self, section: &str, field: &str) -> Result<&str, ManndError> {
        self.sections
            .get(section)
            .ok_or_else(|| ManndError::SectionNotFound(section.into()))?
            .get(field)
            .map(String::as_str)
            .ok_or_else(|| ManndError::PropertyNotFound(field.into()))
    }

    pub fn addresses(&self) -> Result<Vec<(IpAddr, u8)>, ManndError> {
        self.get("Interface", "Address")
            .map_err(|_| ManndError::WgIps)
            .and_then(parse_prefixes)
    }

    pub fn allowed_ips(&self) -> Result<Vec<(IpAddr, u8)>, ManndError> {
        parse_prefixes(self.get("Peer", "AllowedIPs")?)
    }

    pub fn mtu(&self) -> Result<Option<u32>, ManndError> {
        match self.get("Interface", "MTU") {
            Ok(mtu) => Ok(Some(mtu.parse()?)),
            Err(_) => Ok(None),
        }
    }

    pub fn get_partial(&self, filter: &HashMap<String, Vec<String>>) -> Result<Self, ManndError> {
        let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
        for (section, fields) in filter {
            let src_section = self
                .sections
                .get(section)
                .ok_or_else(|| ManndError::SectionNotFound(section.clone()))?;
            let mut kept: HashMap<String, String> = HashMap::new();
            for field in fields {
                // most fields are optional, e.g. ListenPort or ListenPort-less peers
                if let Some(val) = src_section.get(field) {
                    kept.insert(field.clone(), val.clone());
                }
            }
            sections.insert(section.clone(), kept);
        }
        Ok(Self { sections })
    }

    pub fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        for (section, fields) in &self.sections {
            writeln!(writer, "[{section}]")?;
            for (key, value) in fields {
                writeln!(writer, "{key} = {value}")?;
            }
            writeln!(writer)?;
        }
        writer.flush()
    }
}

/// Comma or whitespace separated `address/prefix` lists, as used by `Address`
/// and `AllowedIPs`. Without a prefix the address is a single host.
fn parse_prefixes(list: &str) -> Result<Vec<(IpAddr, u8)>, ManndError> {
    list.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (addr, prefix) = entry.split_once('/').unwrap_or((entry, ""));
            let addr = str_to_ip(addr)?;
            let prefix = match prefix.is_empty() {
                true if addr.is_ipv4() => 32,
                true => 128,
                false => prefix.parse()?,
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
    if !filename.ends_with(".conf") || filename == ".conf" {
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
            "  # comment\n\n [Interface] \n # ignored assignment = value\n PrivateKey = key==value \n ListenPort=51820\n\n[Peer]\n PublicKey = peer-key\n",
        );

        assert_eq!(config.get("Interface", "PrivateKey").unwrap(), "key==value");
        assert_eq!(config.get("Interface", "ListenPort").unwrap(), "51820");
        assert_eq!(config.get("Peer", "PublicKey").unwrap(), "peer-key");
        assert!(matches!(
            config.get("Interface", "Address"),
            Err(ManndError::PropertyNotFound(field)) if field == "Address"
        ));
    }

    #[test]
    fn reports_missing_sections_and_properties() {
        let config = WgConfig::parse_str("[Interface]\nPrivateKey = key\n");

        assert!(matches!(
            config.get("Peer", "PublicKey"),
            Err(ManndError::SectionNotFound(section)) if section == "Peer"
        ));
        assert!(matches!(
            config.get("Interface", "ListenPort"),
            Err(ManndError::PropertyNotFound(property)) if property == "ListenPort"
        ));
    }

    #[test]
    fn parses_addresses_and_allowed_ips() {
        let config = WgConfig::parse_str(
            "[Interface]\nAddress = 10.2.0.5/32, 10.3.0.0/24\n\
             [Peer]\nAllowedIPs = 0.0.0.0/0,::/0 10.9.9.9\n",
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
    fn reports_a_config_without_an_address() {
        let config = WgConfig::parse_str("[Interface]\nPrivateKey = key\n");
        assert!(matches!(config.addresses(), Err(ManndError::WgIps)));

        let config = WgConfig::parse_str("[Interface]\nAddress = 10.0.0.1/32\n");
        assert!(matches!(
            config.allowed_ips(),
            Err(ManndError::SectionNotFound(_))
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
    fn selects_fields_and_writes_a_parseable_partial_config() {
        let config = WgConfig::parse_str(
            "[Interface]\nPrivateKey = private\nListenPort = 51820\nAddress = 10.0.0.1/32\n[Peer]\nPublicKey = public\nEndpoint = example.org:1234\nAllowedIPs = 0.0.0.0/0\n",
        );
        let filter = HashMap::from([
            (
                "Interface".to_string(),
                vec!["PrivateKey".to_string(), "ListenPort".to_string()],
            ),
            (
                "Peer".to_string(),
                vec!["PublicKey".to_string(), "AllowedIPs".to_string()],
            ),
        ]);
        let partial = config.get_partial(&filter).unwrap();

        assert_eq!(partial.sections["Interface"].len(), 2);
        assert!(!partial.sections["Interface"].contains_key("Address"));
        assert_eq!(partial.sections["Peer"].len(), 2);
        assert!(!partial.sections["Peer"].contains_key("Endpoint"));

        // absent fields are optional and are left out instead of failing
        let portless = WgConfig::parse_str("[Interface]\nPrivateKey = private\n");
        let filter = HashMap::from([(
            "Interface".to_string(),
            vec!["PrivateKey".to_string(), "ListenPort".to_string()],
        )]);
        let portless = portless.get_partial(&filter).unwrap();
        assert_eq!(portless.sections["Interface"].len(), 1);

        let mut output = Vec::new();
        partial.write_to(&mut output).unwrap();
        let reparsed = WgConfig::parse_str(std::str::from_utf8(&output).unwrap());
        for (section, fields) in partial.sections {
            assert_eq!(reparsed.sections[&section], fields);
        }
    }
}
