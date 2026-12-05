//! Wireguard INI parser
//!
//! Custom INI parser as we only need a minimal amount of features.

use std::{
    collections::HashMap,
    fs::read_to_string,
    io::{self, Write},
    path::Path,
};

use crate::error::ManndError;

pub struct WgConfig {
    pub sections: HashMap<String, HashMap<String, String>>,
}

impl WgConfig {
    pub fn parse(path: &Path) -> Result<Self, ManndError> {
        let ini_str = read_to_string(path)
            .map_err(|_| ManndError::FileNotFound(path.display().to_string()))?;
        Ok(Self::parse_str(&ini_str))
    }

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

    pub fn get_partial(&self, filter: &HashMap<String, Vec<String>>) -> Result<Self, ManndError> {
        let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
        for (section, fields) in filter {
            let src_section = self
                .sections
                .get(section)
                .ok_or_else(|| ManndError::SectionNotFound(section.clone()))?;
            let mut kept: HashMap<String, String> = HashMap::new();
            for field in fields {
                let val = src_section
                    .get(field)
                    .ok_or_else(|| ManndError::PropertyNotFound(field.clone()))?;
                kept.insert(field.clone(), val.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_comments_whitespace_and_values_with_equals() {
        let config = WgConfig::parse_str(
            "  # comment\n\n [Interface] \n # ignored assignment = value\n PrivateKey = key==value \n ListenPort=51820\n\n[Peer]\n PublicKey = peer-key\n",
        );

        assert_eq!(config.get("Interface", "PrivateKey").unwrap(), "key==value");
        assert_eq!(config.get("Interface", "ListenPort").unwrap(), "51820");
        assert_eq!(
            config.get("Peer", "PublicKey").unwrap(),
            "peer-key"
        );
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

        let mut output = Vec::new();
        partial.write_to(&mut output).unwrap();
        let reparsed = WgConfig::parse_str(std::str::from_utf8(&output).unwrap());
        for (section, fields) in partial.sections {
            assert_eq!(reparsed.sections[&section], fields);
        }
    }
}
