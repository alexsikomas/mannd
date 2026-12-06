//! [Reference](https://w1.fi/wpa_supplicant/devel/dbus.html#dbus_network)

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use tracing::instrument;
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Variant, proxy::SignalStream};

use crate::{
    error::ManndError,
    store::{NetworkId, NetworkProfile, NetworkSummary, SecurityKind, WifiCredentials},
    utils::{list_interfaces, validate_profile, wpa_bssid_to_string},
    wireless::{
        WifiBackend,
        common::{NetworkFlags, get_all_props, get_prop_from_proxy, merge_summary, proxy},
        wifi_config::{WifiConfig, WpaAutoscan},
    },
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const WPA_SERVICE: &str = "fi.w1.wpa_supplicant1";
const WPA_ROOT_PATH: &str = "/fi/w1/wpa_supplicant1";
const WPA_IFACE: &str = "fi.w1.wpa_supplicant1.Interface";
const WPA_BSS_IFACE: &str = "fi.w1.wpa_supplicant1.BSS";
const WPA_NET_IFACE: &str = "fi.w1.wpa_supplicant1.Network";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

#[derive(Debug)]
pub struct WpaSupplicant {
    active_interface: Option<ManagedInterface>,
    conn: Connection,
}

impl WifiBackend for WpaSupplicant {
    async fn scan_networks(&self) -> Result<Option<SignalStream<'static>>, ManndError> {
        let iface_proxy = proxy(
            &self.conn,
            WPA_SERVICE,
            self.active_path()?.as_ref(),
            WPA_IFACE,
        )
        .await?;
        // Subscribe before triggering the scan so a fast ScanDone signal isn't missed.
        let stream = iface_proxy.receive_signal("ScanDone").await?;

        if get_prop_from_proxy::<bool>(&iface_proxy, "Scanning").await? {
            return Ok(Some(stream));
        }

        let mut dict: HashMap<&str, OwnedVariant> = HashMap::new();
        dict.insert("Type", Variant::new("active").try_to_owned()?);
        iface_proxy.call::<_, _, ()>("Scan", &dict).await?;

        Ok(Some(stream))
    }

    #[instrument(err, skip(self, saved))]
    async fn get_networks(
        &self,
        saved: &[NetworkProfile],
        show_hidden: bool,
    ) -> Result<Vec<NetworkSummary>, ManndError> {
        let mut iface_props =
            get_all_props(&self.conn, WPA_SERVICE, self.active_path()?, WPA_IFACE).await?;

        let bss_paths =
            take_prop::<Vec<OwnedObjectPath>>(&mut iface_props, "BSSs").unwrap_or_default();
        let net_paths =
            take_prop::<Vec<OwnedObjectPath>>(&mut iface_props, "Networks").unwrap_or_default();
        let current_net = take_prop::<OwnedObjectPath>(&mut iface_props, "CurrentNetwork")
            .filter(|p| p.as_str() != "/");
        let current_bss = take_prop::<OwnedObjectPath>(&mut iface_props, "CurrentBSS")
            .filter(|p| p.as_str() != "/");

        let registered = self.registered_networks(&net_paths).await;
        let mut known_ids: HashSet<NetworkId> = saved.iter().map(|p| p.id.clone()).collect();
        for (_, id) in &registered {
            known_ids.insert(id.clone());
        }

        let connected_id = current_net.and_then(|net_path| {
            let id = registered
                .iter()
                .find(|(p, _)| *p == net_path)
                .map(|(_, id)| id.clone())?;
            Some(
                saved
                    .iter()
                    .find(|p| p.id.ssid == id.ssid && p.id.security == id.security)
                    .map_or(id, |p| p.id.clone()),
            )
        });

        let mut by_id: HashMap<NetworkId, NetworkSummary> = HashMap::default();
        for bss_path in bss_paths {
            let mut props =
                match get_all_props(&self.conn, WPA_SERVICE, &bss_path, WPA_BSS_IFACE).await {
                    Ok(props) => props,
                    // A BSS can disappear between reading BSSs and querying its properties.
                    Err(ManndError::Zbus(zbus::Error::MethodError(name, _, _)))
                        if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject" =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                };

            let Some(mut info) = Self::bss_summary_from_props(&mut props) else {
                continue;
            };
            if !show_hidden
                && (info.id.ssid.is_empty() || info.id.ssid.as_bytes().iter().all(|&v| v == 0))
            {
                continue;
            }

            let is_connected = current_bss.as_ref() == Some(&bss_path);
            if is_connected && let Some(conn_id) = &connected_id {
                info.id = conn_id.clone();
            }

            if known_ids.contains(&info.id) || is_connected {
                info.flags |= NetworkFlags::KNOWN;
            }
            if is_connected {
                info.flags |= NetworkFlags::CONNECTED;
            }

            merge_summary(&mut by_id, info);
        }

        // Known identities stay listed even when no matching BSS is nearby.
        for id in known_ids {
            by_id.entry(id.clone()).or_insert_with(|| NetworkSummary {
                id,
                flags: NetworkFlags::KNOWN,
                signal_dbm: None,
                seen_bssid: None,
                freq_mhz: None,
            });
        }

        if let Some(conn_id) = connected_id
            && let Some(summary) = by_id.get_mut(&conn_id)
        {
            summary.flags |= NetworkFlags::KNOWN | NetworkFlags::CONNECTED;
        }

        Ok(by_id.into_values().collect())
    }

    #[instrument(err, skip_all)]
    async fn connect_network(&self, profile: &NetworkProfile) -> Result<(), ManndError> {
        let path = self.add_network(profile).await?;
        if let Err(err) = self.select_and_wait_connected(&path).await {
            if let Ok(iface) = proxy(
                &self.conn,
                WPA_SERVICE,
                self.active_path()?.as_ref(),
                WPA_IFACE,
            )
            .await
            {
                let _ = iface.call::<_, _, ()>("RemoveNetwork", &path).await;
            }
            return Err(err);
        }
        Ok(())
    }

    #[instrument(err, skip_all)]
    async fn connect_known(
        &self,
        id: &NetworkId,
        saved: Option<&NetworkProfile>,
    ) -> Result<(), ManndError> {
        if !id.security.is_supported() {
            return Err(ManndError::UnsupportedSecurity(id.security));
        }

        let iface = proxy(
            &self.conn,
            WPA_SERVICE,
            self.active_path()?.as_ref(),
            WPA_IFACE,
        )
        .await?;
        let net_paths: Vec<OwnedObjectPath> = get_prop_from_proxy(&iface, "Networks").await?;
        let net_path = self
            .registered_networks(&net_paths)
            .await
            .into_iter()
            .find_map(|(path, net_id)| (net_id == *id).then_some(path));

        let path = match net_path {
            Some(path) => path,
            // The supplicant may have restarted and lost its in-memory network block.
            None => match saved {
                Some(profile) => self.add_network(profile).await?,
                None => return Err(ManndError::NetworkNotFound),
            },
        };

        self.select_and_wait_connected(&path).await
    }

    async fn disconnect(&self) -> Result<(), ManndError> {
        let iface = proxy(
            &self.conn,
            WPA_SERVICE,
            self.active_path()?.as_ref(),
            WPA_IFACE,
        )
        .await?;
        iface.call_noreply("Disconnect", &()).await?;
        Ok(())
    }

    #[instrument(err, skip_all)]
    async fn forget_network(&self, id: &NetworkId) -> Result<(), ManndError> {
        let iface = proxy(
            &self.conn,
            WPA_SERVICE,
            self.active_path()?.as_ref(),
            WPA_IFACE,
        )
        .await?;
        let net_paths: Vec<OwnedObjectPath> = get_prop_from_proxy(&iface, "Networks").await?;
        for (net_path, net_id) in self.registered_networks(&net_paths).await {
            if net_id == *id {
                iface.call_noreply("RemoveNetwork", &net_path).await?;
            }
        }
        Ok(())
    }
}

impl WpaSupplicant {
    #[instrument(err, skip(conn, config))]
    pub async fn new(
        preferred_iface: Option<&str>,
        config: &WifiConfig,
        conn: Connection,
    ) -> Result<Self, ManndError> {
        let mut wpa = Self {
            active_interface: None,
            conn,
        };
        let managed = wpa.managed_interfaces().await?;
        for iface in &managed {
            wpa.apply_global_policy_on(&iface.path, config).await?;
        }
        wpa.active_interface = pick_interface(
            managed,
            config.general.preferred_interface.as_deref(),
            preferred_iface,
        );
        Ok(wpa)
    }

    pub fn active_interface_name(&self) -> Option<&str> {
        self.active_interface.as_ref().map(|m| m.name.as_str())
    }

    #[instrument(err, skip(self))]
    pub async fn get_interfaces(&self) -> Result<Vec<WpaInterface>, ManndError> {
        let phys_interfaces = list_interfaces();
        let mut managed_by_name: HashMap<String, ManagedInterface> = self
            .managed_interfaces()
            .await?
            .into_iter()
            .map(|m| (m.name.clone(), m))
            .collect();

        let mut result = Vec::new();
        for phy in phys_interfaces {
            if let Some(managed) = managed_by_name.remove(&phy) {
                result.push(WpaInterface::Managed(managed));
            } else {
                result.push(WpaInterface::Unmanaged(phy));
            }
        }
        for managed in managed_by_name.into_values() {
            result.push(WpaInterface::Managed(managed));
        }
        Ok(result)
    }

    #[instrument(err, skip(self, config))]
    pub async fn create_interface(
        &mut self,
        ifname: &str,
        config: &WifiConfig,
    ) -> Result<(), ManndError> {
        let mut body: HashMap<&str, Variant<'_>> = HashMap::new();
        body.insert("Ifname", Variant::from(ifname));

        let root = proxy(&self.conn, WPA_SERVICE, WPA_ROOT_PATH, WPA_SERVICE).await?;
        let path: OwnedObjectPath = root.call("CreateInterface", &body).await?;
        self.apply_global_policy_on(&path, config).await?;
        self.active_interface = Some(ManagedInterface::new(ifname.to_owned(), path));
        Ok(())
    }

    #[instrument(err, skip(self, config))]
    pub async fn remove_interface(
        &mut self,
        ifname: &str,
        config: &WifiConfig,
    ) -> Result<(), ManndError> {
        let managed = self.managed_interfaces().await?;
        let Some(target) = managed.iter().find(|m| m.name == ifname) else {
            return Err(ManndError::OperationFailed(format!(
                "WPA interface '{ifname}' could not be found"
            )));
        };

        let root = proxy(&self.conn, WPA_SERVICE, WPA_ROOT_PATH, WPA_SERVICE).await?;
        root.call_noreply("RemoveInterface", &target.path).await?;

        if self
            .active_interface
            .as_ref()
            .is_some_and(|a| a.name == ifname)
        {
            let remaining = managed.into_iter().filter(|m| m.name != ifname).collect();
            self.active_interface = pick_interface(
                remaining,
                config.general.preferred_interface.as_deref(),
                None,
            );
        }
        Ok(())
    }

    fn active_path(&self) -> Result<&OwnedObjectPath, ManndError> {
        self.active_interface
            .as_ref()
            .map(|m| &m.path)
            .ok_or_else(|| ManndError::OperationFailed("wpa_supplicant has no interfaces".into()))
    }

    async fn managed_interfaces(&self) -> Result<Vec<ManagedInterface>, ManndError> {
        let root = proxy(&self.conn, WPA_SERVICE, WPA_ROOT_PATH, WPA_SERVICE).await?;
        let paths: Vec<OwnedObjectPath> = get_prop_from_proxy(&root, "Interfaces").await?;
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let iface = proxy(&self.conn, WPA_SERVICE, path.as_ref(), WPA_IFACE).await?;
            let name: String = get_prop_from_proxy(&iface, "Ifname").await?;
            out.push(ManagedInterface::new(name, path));
        }
        Ok(out)
    }

    async fn registered_networks(
        &self,
        paths: &[OwnedObjectPath],
    ) -> Vec<(OwnedObjectPath, NetworkId)> {
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            match self.network_properties(path).await {
                Ok(props) => {
                    if let Some(id) = Self::identity_from_properties(&props) {
                        out.push((path.clone(), id));
                    }
                }
                Err(e) => tracing::warn!("Could not read network properties: {e}"),
            }
        }
        out
    }

    async fn network_properties(
        &self,
        path: &OwnedObjectPath,
    ) -> Result<HashMap<String, OwnedVariant>, ManndError> {
        let net = proxy(&self.conn, WPA_SERVICE, path.as_ref(), WPA_NET_IFACE).await?;
        get_prop_from_proxy::<HashMap<String, OwnedVariant>>(&net, "Properties").await
    }

    async fn apply_global_policy_on(
        &self,
        path: &OwnedObjectPath,
        config: &WifiConfig,
    ) -> Result<(), ManndError> {
        let iface = proxy(&self.conn, WPA_SERVICE, path.as_ref(), WPA_IFACE).await?;
        if let Some(country) = &config.general.country {
            iface.set_property("Country", country.clone()).await?;
        }
        iface
            .set_property("FastReauth", config.wpa.fast_reauth)
            .await?;
        if let Some(scan_interval) = config.wpa.scan_interval_sec {
            let interval_i32 = i32::try_from(scan_interval).map_err(|_| {
                ManndError::InvalidPropertyFormat(format!(
                    "scan_interval_sec out of range: {scan_interval}"
                ))
            })?;
            iface.set_property("ScanInterval", interval_i32).await?;
        }
        let autoscan = match &config.wpa.autoscan {
            WpaAutoscan::Disabled => String::new(),
            WpaAutoscan::Exponential { base, limit } => format!("exponential:{base}:{limit}"),
            WpaAutoscan::Periodic { interval } => format!("periodic:{interval}"),
        };
        iface.call_noreply("AutoScan", &autoscan).await?;
        Ok(())
    }

    async fn select_and_wait_connected(&self, path: &OwnedObjectPath) -> Result<(), ManndError> {
        let active_path = self.active_path()?;
        let iface_proxy = proxy(&self.conn, WPA_SERVICE, active_path.as_ref(), WPA_IFACE).await?;
        let props_proxy = proxy(&self.conn, WPA_SERVICE, active_path.as_ref(), PROPS_IFACE).await?;

        // Subscribe before SelectNetwork so fast transitions aren't missed.
        let mut signal = props_proxy.receive_signal("PropertiesChanged").await?;
        let initial_network =
            get_prop_from_proxy::<OwnedObjectPath>(&iface_proxy, "CurrentNetwork")
                .await
                .unwrap_or_else(|_| OwnedObjectPath::from(ObjectPath::from_str_unchecked("/")));

        iface_proxy.call::<_, _, ()>("SelectNetwork", path).await?;

        let cur_state = get_prop_from_proxy::<String>(&iface_proxy, "State")
            .await
            .unwrap_or_default();
        let cur_network = get_prop_from_proxy::<OwnedObjectPath>(&iface_proxy, "CurrentNetwork")
            .await
            .unwrap_or(initial_network);
        if cur_state == "completed" && cur_network == *path {
            return Ok(());
        }

        let mut tracker = WpaConnectTracker::new(path.clone(), cur_network);
        let wait_res = timeout(CONNECT_TIMEOUT, async {
            while let Some(next) = signal.next().await {
                let body = next.body();
                let Ok((iface, changed, _)) =
                    body.deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                else {
                    continue;
                };
                if iface != WPA_IFACE {
                    continue;
                }

                let state = changed
                    .get("State")
                    .and_then(|v| v.downcast_ref::<&str>().ok());
                let mut current_net = changed
                    .get("CurrentNetwork")
                    .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok());
                let mut disconnect_reason = changed
                    .get("DisconnectReason")
                    .and_then(|v| v.downcast_ref::<i32>().ok());

                if matches!(state, Some("completed")) && current_net.is_none() {
                    current_net =
                        get_prop_from_proxy::<OwnedObjectPath>(&iface_proxy, "CurrentNetwork")
                            .await
                            .ok();
                }
                if matches!(state, Some("disconnected")) && disconnect_reason.is_none() {
                    disconnect_reason =
                        get_prop_from_proxy::<i32>(&iface_proxy, "DisconnectReason")
                            .await
                            .ok();
                }

                match tracker.on_update(state, current_net, disconnect_reason) {
                    ConnectOutcome::Pending => {}
                    ConnectOutcome::Connected => return Ok(()),
                    ConnectOutcome::Failed(reason) => {
                        return Err(ManndError::ConnectionFailed(reason));
                    }
                }
            }
            Err(ManndError::ConnectionFailed(
                "Signal stream ended unexpectedly".to_string(),
            ))
        })
        .await;

        match wait_res {
            Ok(res) => res,
            Err(_) => Err(ManndError::Timeout),
        }
    }

    fn bss_summary_from_props(props: &mut HashMap<String, OwnedVariant>) -> Option<NetworkSummary> {
        let bssid_bytes = take_prop::<Vec<u8>>(props, "BSSID")?;
        let ssid_bytes = take_prop::<Vec<u8>>(props, "SSID")?;
        let freq = take_prop::<u16>(props, "Frequency")?;
        let privacy = take_prop::<bool>(props, "Privacy")?;
        let signal_dbm = take_prop::<i16>(props, "Signal");
        let wpa = take_prop::<HashMap<String, OwnedVariant>>(props, "WPA").unwrap_or_default();
        let rsn = take_prop::<HashMap<String, OwnedVariant>>(props, "RSN").unwrap_or_default();

        let ssid = String::from_utf8_lossy(&ssid_bytes).into_owned();
        let security = Self::classify_bss_security(privacy, &wpa, &rsn);
        Some(NetworkSummary {
            id: NetworkId::new(ssid, security),
            flags: NetworkFlags::NEARBY,
            signal_dbm,
            seen_bssid: Some(wpa_bssid_to_string(&bssid_bytes)),
            freq_mhz: Some(freq),
        })
    }

    fn identity_from_properties(properties: &HashMap<String, OwnedVariant>) -> Option<NetworkId> {
        let ssid = properties
            .get("ssid")
            .and_then(|v| <&str>::try_from(v).ok())
            .map(|s| s.trim_matches('"').to_string())?;
        if ssid.is_empty() {
            return None;
        }

        let security = properties
            .get("key_mgmt")
            .and_then(|v| <&str>::try_from(v).ok())
            .map_or(SecurityKind::Open, Self::classify_key_mgmt_string);
        let pinned_bssid = properties
            .get("bssid")
            .and_then(|v| <&str>::try_from(v).ok())
            .map(|s| s.trim_matches('"').to_ascii_lowercase());

        Some(NetworkId::new(ssid, security).with_pinned_bssid(pinned_bssid))
    }

    fn classify_key_mgmt_string(key_mgmt: &str) -> SecurityKind {
        let tokens: Vec<String> = key_mgmt
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        if tokens.is_empty() || tokens.iter().any(|t| t.eq_ignore_ascii_case("NONE")) {
            return SecurityKind::Open;
        }
        Self::classify_key_mgmt_tokens(&tokens)
    }

    fn extract_key_mgmt(ie: &HashMap<String, OwnedVariant>) -> Option<Vec<String>> {
        if ie.is_empty() {
            return Some(Vec::new());
        }
        let values = ie
            .get("KeyMgmt")
            .and_then(|v| Vec::<String>::try_from(v.clone()).ok())?;
        (!values.is_empty()).then_some(values)
    }

    fn classify_key_mgmt_tokens(tokens: &[String]) -> SecurityKind {
        if tokens.is_empty() {
            return SecurityKind::Unsupported;
        }

        let has = |needle: &str| {
            tokens
                .iter()
                .any(|k| k.to_ascii_lowercase().contains(needle))
        };

        let sae = has("sae");
        let psk = has("psk");
        let owe = has("owe");
        let eap = has("eap") || has("8021x");

        if sae && psk {
            SecurityKind::Wpa3Transition
        } else if sae {
            SecurityKind::Wpa3Sae
        } else if psk {
            SecurityKind::Wpa2
        } else if owe {
            SecurityKind::Owe
        } else if eap {
            SecurityKind::Enterprise
        } else {
            SecurityKind::Unsupported
        }
    }

    fn classify_bss_security(
        privacy: bool,
        wpa: &HashMap<String, OwnedVariant>,
        rsn: &HashMap<String, OwnedVariant>,
    ) -> SecurityKind {
        if rsn.is_empty() && wpa.is_empty() {
            // Privacy bit set with no WPA/RSN IE means legacy encryption (e.g. WEP).
            return if privacy {
                SecurityKind::Unsupported
            } else {
                SecurityKind::Open
            };
        }

        let (Some(mut tokens), Some(wpa_tokens)) =
            (Self::extract_key_mgmt(rsn), Self::extract_key_mgmt(wpa))
        else {
            return SecurityKind::Unsupported;
        };
        tokens.extend(wpa_tokens);
        Self::classify_key_mgmt_tokens(&tokens)
    }

    fn build_add_network_body(
        profile: &NetworkProfile,
    ) -> Result<HashMap<String, OwnedVariant>, ManndError> {
        let mut body = HashMap::new();
        body.insert(
            "ssid".into(),
            Variant::new(profile.id.ssid.as_str()).try_to_owned()?,
        );

        if let Some(bssid) = &profile.id.pinned_bssid {
            body.insert("bssid".into(), Variant::new(bssid.as_str()).try_to_owned()?);
        }
        if profile.options.hidden {
            body.insert("scan_ssid".into(), Variant::new(1_i32).try_to_owned()?);
        }

        match (profile.id.security, &profile.credentials) {
            (SecurityKind::Open, _) => {
                body.insert("key_mgmt".into(), Variant::new("NONE").try_to_owned()?);
            }
            (SecurityKind::Owe, _) => {
                body.insert("key_mgmt".into(), Variant::new("OWE").try_to_owned()?);
            }
            (
                SecurityKind::Wpa2,
                WifiCredentials::Passphrase(secret) | WifiCredentials::PskHex(secret),
            ) => {
                body.insert("key_mgmt".into(), Variant::new("WPA-PSK").try_to_owned()?);
                body.insert("psk".into(), Variant::new(secret.expose()).try_to_owned()?);
            }
            (SecurityKind::Wpa3Sae, WifiCredentials::Passphrase(password)) => {
                body.insert("key_mgmt".into(), Variant::new("SAE").try_to_owned()?);
                body.insert(
                    "sae_password".into(),
                    Variant::new(password.expose()).try_to_owned()?,
                );
            }
            (SecurityKind::Wpa3Transition, WifiCredentials::Passphrase(password)) => {
                body.insert(
                    "key_mgmt".into(),
                    Variant::new("WPA-PSK SAE").try_to_owned()?,
                );
                body.insert(
                    "psk".into(),
                    Variant::new(password.expose()).try_to_owned()?,
                );
            }
            (security, _) if !security.is_supported() => {
                return Err(ManndError::UnsupportedSecurity(security));
            }
            _ => {
                return Err(ManndError::InvalidPropertyFormat(
                    "Credentials do not match security type".into(),
                ));
            }
        }

        if let Some(freq) = &profile.options.pref_ghz {
            let freqs: &'static str = freq.clone().into();
            body.insert("freq_list".into(), Variant::new(freqs).try_to_owned()?);
        }

        Ok(body)
    }

    #[instrument(err, skip_all)]
    async fn add_network(&self, profile: &NetworkProfile) -> Result<OwnedObjectPath, ManndError> {
        validate_profile(profile)?;
        let active_path = self.active_path()?;
        let body = Self::build_add_network_body(profile)?;
        let iface = proxy(&self.conn, WPA_SERVICE, active_path.as_ref(), WPA_IFACE).await?;
        Ok(iface.call("AddNetwork", &body).await?)
    }
}

fn take_prop<T: TryFrom<OwnedVariant>>(
    props: &mut HashMap<String, OwnedVariant>,
    key: &str,
) -> Option<T> {
    props.remove(key).and_then(|v| T::try_from(v).ok())
}

fn pick_interface(
    managed: Vec<ManagedInterface>,
    config_pref: Option<&str>,
    saved_pref: Option<&str>,
) -> Option<ManagedInterface> {
    let mut by_name: HashMap<String, ManagedInterface> =
        managed.into_iter().map(|m| (m.name.clone(), m)).collect();
    [config_pref, saved_pref]
        .into_iter()
        .flatten()
        .find_map(|name| by_name.remove(name))
        .or_else(|| by_name.into_values().next())
}

#[derive(Debug, PartialEq, Eq)]
enum ConnectOutcome {
    Pending,
    Connected,
    Failed(String),
}

struct WpaConnectTracker {
    target: OwnedObjectPath,
    current_network: OwnedObjectPath,
    attempted_target: bool,
    last_phase: Option<String>,
}

impl WpaConnectTracker {
    const fn new(target: OwnedObjectPath, current_network: OwnedObjectPath) -> Self {
        Self {
            target,
            current_network,
            attempted_target: false,
            last_phase: None,
        }
    }

    fn on_update(
        &mut self,
        state: Option<&str>,
        current_network: Option<OwnedObjectPath>,
        disconnect_reason: Option<i32>,
    ) -> ConnectOutcome {
        if let Some(net) = current_network {
            self.current_network = net;
        }

        let Some(state) = state else {
            return ConnectOutcome::Pending;
        };

        match state {
            "completed" if self.current_network == self.target => ConnectOutcome::Connected,
            "authenticating" | "associating" | "associated" | "4way_handshake"
            | "group_handshake"
                if self.current_network == self.target =>
            {
                self.attempted_target = true;
                self.last_phase = Some(state.to_string());
                ConnectOutcome::Pending
            }
            "disconnected" if self.attempted_target => {
                let base = match self.last_phase.as_deref() {
                    Some("4way_handshake" | "group_handshake") => {
                        "Authentication failed (check password)".to_string()
                    }
                    Some(phase) => format!("Connection failed during {phase}"),
                    None => "Disconnected before completing connection".to_string(),
                };
                let reason = match disconnect_reason {
                    Some(code) if code != 0 => format!("{base} (reason {code})"),
                    _ => base,
                };
                ConnectOutcome::Failed(reason)
            }
            "inactive" if self.attempted_target => {
                ConnectOutcome::Failed("Connection failed (network became inactive)".to_string())
            }
            "interface_disabled" => {
                ConnectOutcome::Failed("Wireless interface is disabled".to_string())
            }
            _ => ConnectOutcome::Pending,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ManagedInterface {
    pub name: String,
    pub path: OwnedObjectPath,
}

impl ManagedInterface {
    const fn new(name: String, path: OwnedObjectPath) -> Self {
        Self { name, path }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum WpaInterface {
    Managed(ManagedInterface),
    Unmanaged(String),
}

impl WpaInterface {
    pub fn name(&self) -> &str {
        match self {
            Self::Managed(interface) => &interface.name,
            Self::Unmanaged(name) => name,
        }
    }

    pub const fn is_managed(&self) -> bool {
        matches!(self, Self::Managed(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Ghz, NetworkOptions, Secret};

    fn key_mgmt(values: &[&str]) -> HashMap<String, OwnedVariant> {
        HashMap::from([(
            "KeyMgmt".to_string(),
            Variant::new(
                values
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect::<Vec<_>>(),
            )
            .try_to_owned()
            .unwrap(),
        )])
    }

    fn profile(ssid: &str, security: SecurityKind, credentials: WifiCredentials) -> NetworkProfile {
        NetworkProfile::new(
            NetworkId::new(ssid, security),
            credentials,
            NetworkOptions::default(),
        )
    }

    fn string_property<'a>(properties: &'a HashMap<String, OwnedVariant>, name: &str) -> &'a str {
        properties[name].downcast_ref::<&str>().unwrap()
    }

    #[test]
    fn maps_wpa_key_management_to_security_types() {
        let empty = HashMap::new();
        assert_eq!(
            WpaSupplicant::classify_bss_security(false, &empty, &empty),
            SecurityKind::Open
        );
        assert_eq!(
            WpaSupplicant::classify_bss_security(true, &empty, &empty),
            SecurityKind::Unsupported
        );
        assert_eq!(
            WpaSupplicant::classify_bss_security(true, &key_mgmt(&["wpa-psk"]), &empty),
            SecurityKind::Wpa2
        );

        let cases = [
            (vec!["WPA2-PSK"], SecurityKind::Wpa2),
            (vec!["SAE"], SecurityKind::Wpa3Sae),
            (vec!["WPA-PSK", "SAE"], SecurityKind::Wpa3Transition),
            (vec!["OWE"], SecurityKind::Owe),
            (vec!["SAE", "PSK", "OWE"], SecurityKind::Wpa3Transition),
            (vec!["WPA-EAP"], SecurityKind::Enterprise),
            (vec!["WPA-EAP-SHA256"], SecurityKind::Enterprise),
            (vec!["IEEE8021X"], SecurityKind::Enterprise),
            (vec!["UNKNOWN-AKM"], SecurityKind::Unsupported),
            (vec![], SecurityKind::Unsupported),
        ];

        for (key_mgmt_values, expected) in cases {
            assert_eq!(
                WpaSupplicant::classify_bss_security(true, &empty, &key_mgmt(&key_mgmt_values)),
                expected,
                "key management: {key_mgmt_values:?}"
            );
        }

        let malformed = HashMap::from([(
            "KeyMgmt".to_string(),
            Variant::new(42_i32).try_to_owned().unwrap(),
        )]);
        assert_eq!(
            WpaSupplicant::classify_bss_security(true, &empty, &malformed),
            SecurityKind::Unsupported
        );

        let missing_key_mgmt = HashMap::from([(
            "Group".to_string(),
            Variant::new("ccmp").try_to_owned().unwrap(),
        )]);
        assert_eq!(
            WpaSupplicant::classify_bss_security(true, &empty, &missing_key_mgmt),
            SecurityKind::Unsupported
        );
    }

    #[test]
    fn rejects_unsupported_security_in_add_network_body() {
        for security in [SecurityKind::Enterprise, SecurityKind::Unsupported] {
            let err = WpaSupplicant::build_add_network_body(&profile(
                "corp",
                security,
                WifiCredentials::None,
            ))
            .unwrap_err();
            assert!(matches!(err, ManndError::UnsupportedSecurity(s) if s == security));
        }
    }

    #[test]
    fn builds_wpa_network_properties_for_security_and_options() {
        let open = WpaSupplicant::build_add_network_body(&profile(
            "open-net",
            SecurityKind::Open,
            WifiCredentials::None,
        ))
        .unwrap();
        assert_eq!(string_property(&open, "ssid"), "open-net");
        assert_eq!(string_property(&open, "key_mgmt"), "NONE");
        assert!(!open.contains_key("psk"));

        let mut hidden = profile("hidden-net", SecurityKind::Open, WifiCredentials::None);
        hidden.options.hidden = true;
        hidden.options.pref_ghz = Some(Ghz::Five);
        let hidden = WpaSupplicant::build_add_network_body(&hidden).unwrap();
        assert_eq!(hidden["scan_ssid"].downcast_ref::<i32>().unwrap(), 1);
        assert_eq!(
            string_property(&hidden, "freq_list"),
            "5180 5200 5220 5240 5260 5280 5300 5320 5500 5520 5540 5560 5580 5600 5620 5640 5660 5680 5700 5720 5745 5765 5785 5805 5825"
        );

        let wpa2 = WpaSupplicant::build_add_network_body(&profile(
            "wpa2-net",
            SecurityKind::Wpa2,
            WifiCredentials::Passphrase(Secret::new("passphrase")),
        ))
        .unwrap();
        assert_eq!(string_property(&wpa2, "key_mgmt"), "WPA-PSK");
        assert_eq!(string_property(&wpa2, "psk"), "passphrase");

        let wpa2_hex = WpaSupplicant::build_add_network_body(&profile(
            "wpa2-hex",
            SecurityKind::Wpa2,
            WifiCredentials::PskHex(Secret::new("a".repeat(64))),
        ))
        .unwrap();
        assert_eq!(string_property(&wpa2_hex, "key_mgmt"), "WPA-PSK");
        assert_eq!(string_property(&wpa2_hex, "psk"), "a".repeat(64));

        let wpa3 = WpaSupplicant::build_add_network_body(&profile(
            "wpa3-net",
            SecurityKind::Wpa3Sae,
            WifiCredentials::Passphrase(Secret::new("sae-password")),
        ))
        .unwrap();
        assert_eq!(string_property(&wpa3, "key_mgmt"), "SAE");
        assert_eq!(string_property(&wpa3, "sae_password"), "sae-password");

        let transition = WpaSupplicant::build_add_network_body(&profile(
            "transition-net",
            SecurityKind::Wpa3Transition,
            WifiCredentials::Passphrase(Secret::new("transition-password")),
        ))
        .unwrap();
        assert_eq!(string_property(&transition, "key_mgmt"), "WPA-PSK SAE");
        assert_eq!(string_property(&transition, "psk"), "transition-password");

        let owe = WpaSupplicant::build_add_network_body(&profile(
            "owe-net",
            SecurityKind::Owe,
            WifiCredentials::None,
        ))
        .unwrap();
        assert_eq!(string_property(&owe, "key_mgmt"), "OWE");
    }

    #[test]
    fn reads_identity_from_supplicant_network_properties() {
        let props = HashMap::from([
            (
                "ssid".to_string(),
                Variant::new("\"corp-roam\"").try_to_owned().unwrap(),
            ),
            (
                "key_mgmt".to_string(),
                Variant::new("WPA-EAP").try_to_owned().unwrap(),
            ),
        ]);
        assert_eq!(
            WpaSupplicant::identity_from_properties(&props),
            Some(NetworkId::new("corp-roam", SecurityKind::Enterprise))
        );

        let pinned = HashMap::from([
            (
                "ssid".to_string(),
                Variant::new("\"home\"").try_to_owned().unwrap(),
            ),
            (
                "key_mgmt".to_string(),
                Variant::new("WPA-PSK").try_to_owned().unwrap(),
            ),
            (
                "bssid".to_string(),
                Variant::new("00:11:22:33:44:AA").try_to_owned().unwrap(),
            ),
        ]);
        assert_eq!(
            WpaSupplicant::identity_from_properties(&pinned),
            Some(
                NetworkId::new("home", SecurityKind::Wpa2)
                    .with_pinned_bssid(Some("00:11:22:33:44:aa".to_string()))
            )
        );

        assert!(WpaSupplicant::identity_from_properties(&HashMap::new()).is_none());
    }

    #[test]
    fn classifies_supplicant_key_mgmt_strings() {
        assert_eq!(
            WpaSupplicant::classify_key_mgmt_string("NONE"),
            SecurityKind::Open
        );
        assert_eq!(
            WpaSupplicant::classify_key_mgmt_string(""),
            SecurityKind::Open
        );
        assert_eq!(
            WpaSupplicant::classify_key_mgmt_string("WPA-PSK SAE"),
            SecurityKind::Wpa3Transition
        );
        assert_eq!(
            WpaSupplicant::classify_key_mgmt_string("WPA-EAP"),
            SecurityKind::Enterprise
        );
        assert_eq!(
            WpaSupplicant::classify_key_mgmt_string("WEP"),
            SecurityKind::Unsupported
        );
    }

    #[test]
    fn wpa_connect_tracker_handles_switchover_and_failures() {
        let old =
            OwnedObjectPath::try_from("/fi/w1/wpa_supplicant1/Interfaces/0/Networks/0").unwrap();
        let target =
            OwnedObjectPath::try_from("/fi/w1/wpa_supplicant1/Interfaces/0/Networks/1").unwrap();
        let root = OwnedObjectPath::try_from("/").unwrap();

        // Disconnecting from the previous network before attempting target is not a failure.
        let mut tracker = WpaConnectTracker::new(target.clone(), old.clone());
        assert_eq!(
            tracker.on_update(Some("disconnected"), Some(root.clone()), Some(3)),
            ConnectOutcome::Pending
        );
        assert_eq!(
            tracker.on_update(Some("completed"), Some(old.clone()), None),
            ConnectOutcome::Pending
        );
        assert_eq!(
            tracker.on_update(Some("authenticating"), Some(target.clone()), None),
            ConnectOutcome::Pending
        );
        assert_eq!(
            tracker.on_update(Some("4way_handshake"), None, None),
            ConnectOutcome::Pending
        );
        assert_eq!(
            tracker.on_update(Some("completed"), None, None),
            ConnectOutcome::Connected
        );

        // Failing during 4-way handshake reports an authentication failure.
        let mut failing = WpaConnectTracker::new(target.clone(), root.clone());
        assert_eq!(
            failing.on_update(Some("4way_handshake"), Some(target), None),
            ConnectOutcome::Pending
        );
        assert_eq!(
            failing.on_update(Some("disconnected"), Some(root), Some(15)),
            ConnectOutcome::Failed(
                "Authentication failed (check password) (reason 15)".to_string()
            )
        );
    }
}
