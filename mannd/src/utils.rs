//! # Utilities
//!
//! Various utilities that are used by many different parts of the program.
//!
//! Can be used by the frontend aswell.

use std::{
    ffi::CStr,
    fmt::Write,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Component, PathBuf},
    str::FromStr,
};

use neli::{
    consts::{
        nl::{NlTypeWrapper, NlmF},
        rtnl::{Ifla, Rtm},
    },
    nl::{NlPayload, NlmsghdrBuilder},
    rtnl::{Ifinfomsg, IfinfomsgBuilder, RtattrBuilder},
    socket::asynchronous::NlSocketHandle,
    types::RtBuffer,
    utils::Groups,
};
use tracing::{Level, instrument};
use tracing_error::ErrorLayer;
use tracing_subscriber::{FmtSubscriber, layer::SubscriberExt};

use crate::{
    context,
    error::ManndError,
    safe_fs::SafeDir,
    store::{NetworkProfile, SecurityKind, WifiCredentials},
};

const SYS_NET_PATH: &str = "/sys/class/net";
const SYS_VIRT_PATH: &str = "/sys/devices/virtual";

/// Opens a log file beneath the configured storage directory.
pub fn setup_logging(path: PathBuf, max_log_level: Level, uid: u32) -> Result<(), ManndError> {
    let ctx = context();
    let storage = SafeDir::open_storage(&ctx.home, &ctx.storage, uid)?;
    let relative = path
        .strip_prefix(&ctx.storage)
        .map_err(|_| ManndError::OperationFailed("Log path must be within storage".to_string()))?;
    let parts: Vec<_> = relative.components().collect();
    let Some(Component::Normal(name)) = parts.last() else {
        return Err(ManndError::OperationFailed("Invalid log path".to_string()));
    };
    let name = name
        .to_str()
        .ok_or_else(|| ManndError::OperationFailed("Log path is not valid UTF-8".to_string()))?;
    let mut parent = storage;
    for component in &parts[..parts.len() - 1] {
        let Component::Normal(name) = component else {
            return Err(ManndError::OperationFailed("Invalid log path".to_string()));
        };
        let name = name.to_str().ok_or_else(|| {
            ManndError::OperationFailed("Log path is not valid UTF-8".to_string())
        })?;
        parent = parent.ensure_user_subdir(name, uid)?;
    }
    let log_file = parent.open_log_file(name, uid)?;

    let subscriber = FmtSubscriber::builder()
        .compact()
        .with_file(true)
        .with_writer(log_file)
        .with_max_level(max_log_level)
        .with_ansi(false)
        .with_line_number(true)
        .finish();

    let subscriber = subscriber.with(ErrorLayer::default());

    match tracing::subscriber::set_global_default(subscriber) {
        Err(e) => {
            tracing::error!(
                "{e}\nCould not set the default subscriber! Continuing without logging."
            );
            Err(ManndError::OperationFailed(e.to_string()))
        }
        _ => Ok(()),
    }
}

#[must_use]
pub fn ssid_to_hex(ssid: &str) -> String {
    let bytes = ssid.as_bytes();
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

#[instrument(err)]
pub async fn get_name(index: u32) -> Result<String, ManndError> {
    let socket =
        NlSocketHandle::connect(neli::consts::socket::NlFamily::Route, None, Groups::empty())?;
    let ifinfomsg = IfinfomsgBuilder::default()
        .ifi_index(index.cast_signed())
        .ifi_family(neli::consts::rtnl::RtAddrFamily::Unspecified)
        .build()?;

    let nlmsg = NlmsghdrBuilder::default()
        .nl_type(Rtm::Getlink)
        .nl_flags(NlmF::REQUEST)
        .nl_payload(NlPayload::Payload(ifinfomsg))
        .build()?;

    socket.send(&nlmsg).await?;

    let messages = socket.recv_all::<NlTypeWrapper, Ifinfomsg>().await?;
    for msg in messages.0 {
        if let Some(payload) = msg.get_payload()
            && let Some(name) = payload
                .rtattrs()
                .get_attr_handle()
                .get_attribute(Ifla::Ifname)
            && let Ok(mut name) = String::from_utf8((*name.rta_payload().as_ref()).to_vec())
        {
            // remove the \0 char
            name.remove(name.len() - 1);
            return Ok(name);
        }
    }

    Ok(String::new())
}

#[instrument(err)]
pub async fn get_index(interface: &'static str) -> Result<u32, ManndError> {
    let socket =
        NlSocketHandle::connect(neli::consts::socket::NlFamily::Route, None, Groups::empty())?;

    let mut index: u32 = 0;
    let mut buf = RtBuffer::new();
    buf.push(
        RtattrBuilder::default()
            .rta_type(Ifla::Ifname)
            .rta_payload(interface)
            .build()?,
    );
    let ifinfomsg = IfinfomsgBuilder::default()
        .ifi_family(neli::consts::rtnl::RtAddrFamily::Unspecified)
        .rtattrs(buf)
        .build()?;

    let nlmsg = NlmsghdrBuilder::default()
        .nl_type(Rtm::Getlink)
        .nl_flags(NlmF::REQUEST | NlmF::DUMP)
        .nl_payload(NlPayload::Payload(ifinfomsg))
        .build()?;

    socket.send(&nlmsg).await?;

    while let Ok(messages) = socket.recv::<NlTypeWrapper, Ifinfomsg>().await {
        for msg in messages.0 {
            if let Some(payload) = msg?.get_payload() {
                let cur_index = payload.ifi_index();
                if let Some(name) = payload
                    .rtattrs()
                    .get_attr_handle()
                    .get_attribute(Ifla::Ifname)
                {
                    let bytes = name.rta_payload().as_ref();

                    match CStr::from_bytes_until_nul(bytes) {
                        Ok(v) => {
                            if v.to_string_lossy().into_owned() == interface {
                                index = (*cur_index).cast_unsigned();
                                return Ok(index);
                            }
                        }
                        Err(e) => {
                            tracing::error!("Could not convert into Cstr. {e}");
                        }
                    }
                }
            }
        }
    }

    if index == 0 {
        return Err(ManndError::OperationFailed(
            "Cannot find wg-mannd index!".to_string(),
        ));
    }
    Ok(index)
}

#[must_use]
pub fn list_interfaces() -> Vec<String> {
    let mut res: Vec<String> = vec![];
    let virt_path = PathBuf::from(SYS_VIRT_PATH);
    let virt_path_comp: Vec<_> = virt_path.components().collect();

    if let Ok(dir) = fs::read_dir(SYS_NET_PATH) {
        for entry in dir {
            if entry.is_err() {
                continue;
            }
            let entry = entry.unwrap();

            // check if device is virtual
            if let Ok(real_path) = entry.path().canonicalize() {
                let path_comp: Vec<_> = real_path.components().collect();
                if !path_comp
                    .as_slice()
                    .windows(virt_path_comp.len())
                    .any(|w| w == virt_path_comp.as_slice())
                {
                    res.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    res
}

#[instrument(err)]
pub fn str_to_ip(inp: &str) -> Result<IpAddr, ManndError> {
    if inp.contains('.') {
        Ipv4Addr::from_str(inp).map_or_else(|_| Err(ManndError::StrToIp), |ip| Ok(IpAddr::V4(ip)))
    } else if inp.contains(':') {
        Ipv6Addr::from_str(inp).map_or_else(|_| Err(ManndError::StrToIp), |ip| Ok(IpAddr::V6(ip)))
    } else {
        Err(ManndError::StrToIp)
    }
}

#[must_use]
pub fn format_mac_address(mac: &[u8]) -> String {
    if mac.is_empty() {
        return "N/A".to_string();
    }
    mac.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<String>>()
        .join(":")
}

pub fn validate_profile(profile: &NetworkProfile) -> Result<(), ManndError> {
    if profile.id.ssid.trim().is_empty() {
        return Err(ManndError::InvalidPropertyFormat(
            "SSID cannot be empty".to_string(),
        ));
    }

    if let Some(bssid) = &profile.id.pinned_bssid {
        validate_mac_addr(bssid, "bssid")?;
    }

    for entry in &profile.options.bssid_blacklist {
        validate_mac_addr(entry, "bssid_blacklist")?;
    }

    validate_credentials(profile.id.security, &profile.credentials)
}

pub fn validate_credentials(
    security: SecurityKind,
    credentials: &WifiCredentials,
) -> Result<(), ManndError> {
    match (security, credentials) {
        (SecurityKind::Enterprise | SecurityKind::Unsupported, _) => {
            Err(ManndError::UnsupportedSecurity(security))
        }
        (SecurityKind::Open | SecurityKind::Owe, WifiCredentials::None) => Ok(()),
        (SecurityKind::Open | SecurityKind::Owe, _) => Err(ManndError::InvalidPropertyFormat(
            "Open/OWE networks do not take credentials".to_string(),
        )),
        (SecurityKind::Wpa2, WifiCredentials::Passphrase(passphrase)) => {
            let pass = passphrase.expose();
            let len = pass.len();
            if !(8..=63).contains(&len) {
                return Err(ManndError::PasswordLength);
            }
            if !pass.is_ascii() {
                return Err(ManndError::InvalidPropertyFormat(
                    "WPA2 passphrase must be ASCII (8-63 chars)".to_string(),
                ));
            }
            Ok(())
        }
        (SecurityKind::Wpa2, WifiCredentials::PskHex(psk_hex)) => {
            let hex = psk_hex.expose();
            let ok = hex.len() == 64 && hex.as_bytes().iter().all(u8::is_ascii_hexdigit);
            if !ok {
                return Err(ManndError::InvalidPropertyFormat(
                    "WPA2 hex PSK must be exactly 64 hex characters".to_string(),
                ));
            }
            Ok(())
        }
        (SecurityKind::Wpa3Sae, WifiCredentials::Passphrase(password)) => {
            if password.is_empty() {
                return Err(ManndError::InvalidPropertyFormat(
                    "WPA3 SAE password cannot be empty".to_string(),
                ));
            }
            Ok(())
        }
        (SecurityKind::Wpa3Transition, WifiCredentials::Passphrase(password)) => {
            let pass = password.expose();
            let len = pass.len();
            if !(8..=63).contains(&len) {
                return Err(ManndError::PasswordLength);
            }
            if !pass.is_ascii() {
                return Err(ManndError::InvalidPropertyFormat(
                    "WPA3 transition password must be ASCII (8-63 chars)".to_string(),
                ));
            }
            Ok(())
        }
        (_, WifiCredentials::None) => Err(ManndError::InvalidPropertyFormat(
            "Password is required for this security type".to_string(),
        )),
        (_, WifiCredentials::PskHex(_)) => Err(ManndError::InvalidPropertyFormat(
            "Hex PSK is only valid for WPA2 networks".to_string(),
        )),
    }
}

pub fn validate_mac_addr(value: &str, field: &str) -> Result<(), ManndError> {
    let parts: Vec<&str> = value.split(':').collect();
    let ok = parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.as_bytes().iter().all(u8::is_ascii_hexdigit));
    if ok {
        Ok(())
    } else {
        Err(ManndError::InvalidPropertyFormat(format!(
            "{field} must be MAC format XX:XX:XX:XX:XX:XX"
        )))
    }
}

#[must_use]
pub fn wpa_bssid_to_string(bssid: Vec<u8>) -> String {
    let mut s = String::with_capacity(17); // 12 hex + 5 colons
    for (i, &byte) in bssid.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        write!(&mut s, "{byte:02x}").unwrap();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NetworkId, NetworkOptions, Secret};

    fn profile(ssid: &str, security: SecurityKind, credentials: WifiCredentials) -> NetworkProfile {
        NetworkProfile::new(
            NetworkId::new(ssid, security),
            credentials,
            NetworkOptions::default(),
        )
    }

    #[test]
    fn validates_wpa2_and_transition_password_boundaries() {
        for (security, pass) in [
            (SecurityKind::Wpa2, "a".repeat(8)),
            (SecurityKind::Wpa2, "a".repeat(63)),
            (SecurityKind::Wpa3Transition, "a".repeat(8)),
            (SecurityKind::Wpa3Transition, "a".repeat(63)),
        ] {
            let creds = WifiCredentials::Passphrase(Secret::new(pass));
            assert!(
                validate_credentials(security, &creds).is_ok(),
                "{security:?}"
            );
        }

        for (security, pass) in [
            (SecurityKind::Wpa2, "a".repeat(7)),
            (SecurityKind::Wpa2, "a".repeat(64)),
            (SecurityKind::Wpa3Transition, "a".repeat(7)),
            (SecurityKind::Wpa3Transition, "a".repeat(64)),
        ] {
            let creds = WifiCredentials::Passphrase(Secret::new(pass));
            assert!(matches!(
                validate_credentials(security, &creds),
                Err(ManndError::PasswordLength)
            ));
        }
    }

    #[test]
    fn rejects_non_ascii_wpa2_and_transition_passwords() {
        for security in [SecurityKind::Wpa2, SecurityKind::Wpa3Transition] {
            let creds = WifiCredentials::Passphrase(Secret::new("pässword"));
            assert!(matches!(
                validate_credentials(security, &creds),
                Err(ManndError::InvalidPropertyFormat(_))
            ));
        }
    }

    #[test]
    fn validates_hex_psks_and_security_types() {
        assert!(
            validate_credentials(
                SecurityKind::Wpa2,
                &WifiCredentials::PskHex(Secret::new("aB12".repeat(16)))
            )
            .is_ok()
        );
        assert!(validate_credentials(SecurityKind::Open, &WifiCredentials::None).is_ok());
        assert!(validate_credentials(SecurityKind::Owe, &WifiCredentials::None).is_ok());
        assert!(
            validate_credentials(
                SecurityKind::Wpa3Sae,
                &WifiCredentials::Passphrase(Secret::new("passphrase"))
            )
            .is_ok()
        );
        assert!(matches!(
            validate_credentials(
                SecurityKind::Wpa3Sae,
                &WifiCredentials::Passphrase(Secret::new(""))
            ),
            Err(ManndError::InvalidPropertyFormat(_))
        ));

        for psk_hex in ["a".repeat(63), "g".repeat(64)] {
            assert!(matches!(
                validate_credentials(
                    SecurityKind::Wpa2,
                    &WifiCredentials::PskHex(Secret::new(psk_hex))
                ),
                Err(ManndError::InvalidPropertyFormat(_))
            ));
        }

        for unsupported in [SecurityKind::Enterprise, SecurityKind::Unsupported] {
            assert!(matches!(
                validate_credentials(unsupported, &WifiCredentials::None),
                Err(ManndError::UnsupportedSecurity(_))
            ));
        }
    }

    #[test]
    fn validates_network_bssid_and_blacklist_entries() {
        let mut valid = profile("home", SecurityKind::Open, WifiCredentials::None);
        valid.id = valid
            .id
            .with_pinned_bssid(Some("00:11:22:33:44:55".to_string()));
        valid.options.bssid_blacklist = vec!["AA:BB:CC:DD:EE:FF".to_string()];
        assert!(validate_profile(&valid).is_ok());

        let mut invalid_bssid = profile("home", SecurityKind::Open, WifiCredentials::None);
        invalid_bssid.id = invalid_bssid
            .id
            .with_pinned_bssid(Some("not-a-mac".to_string()));
        assert!(matches!(
            validate_profile(&invalid_bssid),
            Err(ManndError::InvalidPropertyFormat(_))
        ));

        let mut invalid_blacklist = profile("home", SecurityKind::Open, WifiCredentials::None);
        invalid_blacklist.options.bssid_blacklist = vec!["also-not-a-mac".to_string()];
        assert!(matches!(
            validate_profile(&invalid_blacklist),
            Err(ManndError::InvalidPropertyFormat(_))
        ));
    }

    #[test]
    fn validates_ssids_and_mac_addresses() {
        assert!(
            validate_profile(&profile("home", SecurityKind::Open, WifiCredentials::None)).is_ok()
        );
        assert!(matches!(
            validate_profile(&profile("  \t", SecurityKind::Open, WifiCredentials::None)),
            Err(ManndError::InvalidPropertyFormat(_))
        ));

        for mac in ["00:11:22:33:44:aa", "AA:BB:CC:DD:EE:FF"] {
            assert!(validate_mac_addr(mac, "bssid").is_ok());
        }
        for mac in ["00:11:22:33:44", "00:11:22:33:44:gg", "0011:22:33:44:55"] {
            assert!(matches!(
                validate_mac_addr(mac, "bssid"),
                Err(ManndError::InvalidPropertyFormat(_))
            ));
        }
    }
}
