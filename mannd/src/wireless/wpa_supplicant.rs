//! [Reference](https://w1.fi/wpa_supplicant/devel/dbus.html#dbus_network)
//!
//! The `WpaBss` struct has a lot of optional types mainly because it differs significantly to what's provided from a scan vs a connected network.
//!
//! When getting networks after a scan there can be duplicate SSIDs because `wpa_supplicant` shows the different possible freqs.

use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    sync::Arc,
    time::Duration,
};

use futures::StreamExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::time::timeout;
use tracing::instrument;
use zbus::{
    Connection, DynamicType, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, Type, Variant,
    names::MemberName, proxy::SignalStream,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

use crate::{
    error::ManndError,
    modify_state,
    store::{NetworkId, NetworkProfile, NetworkSummary, SecurityKind, WifiCredentials, WpaState},
    utils::{list_interfaces, validate_profile, wpa_bssid_to_string},
    wireless::{
        WifiBackend,
        common::{NetworkFlags, get_prop_from_proxy},
        wifi_config::WpaAutoscan,
    },
    with_state,
};

#[derive(Debug)]
pub struct WpaSupplicant {
    /// The currently active managed interface. `None` until one is created.
    active_interface: Option<ManagedInterface>,

    service: String,
    path: String,
    conn: Connection,
}

struct ConnectedNetwork {
    id: NetworkId,
    bssid: Option<String>,
}

impl WifiBackend for WpaSupplicant {
    async fn scan_networks(&self) -> Result<Option<SignalStream<'static>>, ManndError> {
        // Subscribe before triggering the scan so a fast ScanDone signal isn't missed.
        let stream = self.get_interface_signal("ScanDone").await?;

        if self.get_interface_prop::<bool>("Scanning").await? {
            return Ok(Some(stream));
        }

        let mut dict: HashMap<String, OwnedVariant> = HashMap::new();
        dict.insert("Type".to_string(), Variant::new("active").try_to_owned()?);
        let proxy = self.active_interface_proxy().await?;
        proxy.call::<_, _, ()>("Scan", &dict).await?;

        Ok(Some(stream))
    }

    #[instrument(err, skip(self))]
    async fn get_networks(&self) -> Result<Vec<NetworkSummary>, ManndError> {
        let saved_profiles =
            with_state(|state| state.app.saved_networks.clone()).unwrap_or_default();
        let known_ids = self.known_identities(&saved_profiles).await;
        let connected = self.connected_identity(&saved_profiles).await;
        let show_hidden =
            with_state(|state| state.wifi_config.ui.show_hidden_networks).unwrap_or(false);

        let mut by_id: HashMap<NetworkId, (NetworkSummary, u16)> = HashMap::default();
        for bss in self
            .get_interface_prop::<Vec<OwnedObjectPath>>("BSSs")
            .await?
        {
            let (mut info, freq) = self.get_bss_info(bss).await?;

            if !show_hidden
                && (info.id.ssid.is_empty() || info.id.ssid.as_bytes().iter().all(|&v| v == 0))
            {
                continue;
            }

            let is_connected = connected
                .as_ref()
                .is_some_and(|conn| conn.bssid.is_some() && conn.bssid == info.seen_bssid);
            if is_connected && let Some(conn) = &connected {
                info.id = conn.id.clone();
            }

            if known_ids.contains(&info.id) || is_connected {
                info.flags |= NetworkFlags::KNOWN;
            }
            if is_connected {
                info.flags |= NetworkFlags::CONNECTED;
            }

            Self::merge_summary(&mut by_id, info, freq);
        }

        // Known identities stay listed even when no matching BSS is nearby.
        for id in known_ids {
            by_id.entry(id.clone()).or_insert_with(|| {
                (
                    NetworkSummary {
                        id,
                        flags: NetworkFlags::KNOWN,
                        signal_dbm: None,
                        seen_bssid: None,
                        freq_mhz: None,
                    },
                    0,
                )
            });
        }

        if let Some(conn) = connected
            && let Some((summary, _)) = by_id.get_mut(&conn.id)
        {
            summary.flags |= NetworkFlags::KNOWN | NetworkFlags::CONNECTED;
        }

        let mut res: Vec<NetworkSummary> = by_id.into_values().map(|(n, _)| n).collect();
        with_state(|state| {
            state
                .wifi_config
                .ui
                .sort_networks_by
                .sort_networks(&mut res);
        });

        Ok(res)
    }

    #[instrument(err, skip_all)]
    async fn connect_network(&self, profile: &NetworkProfile) -> Result<(), ManndError> {
        let path = self.add_network(profile).await?;

        if let Err(err) = self.select_and_wait_connected(&path).await {
            let _ = self.remove_network_path(&path).await;
            return Err(err);
        }

        modify_state(|state| {
            if let Some(existing) = state
                .app
                .saved_networks
                .iter_mut()
                .find(|n| n.id == profile.id)
            {
                *existing = profile.clone();
            } else {
                state.app.saved_networks.push(profile.clone());
            }
            let _ = state.db.write_app_state(&state.app);
        });
        Ok(())
    }

    #[instrument(err, skip_all)]
    async fn connect_known(&self, id: &NetworkId) -> Result<(), ManndError> {
        if !id.security.is_supported() {
            return Err(ManndError::UnsupportedSecurity(id.security));
        }

        let saved = with_state(|state| {
            state
                .app
                .saved_networks
                .iter()
                .find(|p| p.id == *id)
                .cloned()
        })
        .flatten();

        let network_paths = self
            .get_interface_prop::<Vec<OwnedObjectPath>>("Networks")
            .await?;

        let mut net_path = None;
        for path in network_paths {
            if self.known_network_id(&path).await.as_ref() == Some(id) {
                net_path = Some(path);
                break;
            }
        }

        let path = match net_path {
            Some(path) => path,
            // The supplicant may have been restarted and lost the profile.
            None => match saved {
                Some(profile) => self.add_network(&profile).await?,
                None => return Err(ManndError::NetworkNotFound),
            },
        };

        self.select_and_wait_connected(&path).await
    }

    async fn disconnect(&self) -> Result<(), ManndError> {
        self.call_interface_method_noreply("Disconnect", &())
            .await?;
        Ok(())
    }

    #[instrument(err, skip_all)]
    async fn forget_network(&self, id: &NetworkId) -> Result<(), ManndError> {
        let known = self
            .get_interface_prop::<Vec<OwnedObjectPath>>("Networks")
            .await?;

        for net_path in known {
            let matches = self
                .known_network_id(&net_path)
                .await
                .is_some_and(|known_id| known_id == *id);
            if matches {
                self.call_interface_method_noreply("RemoveNetwork", net_path)
                    .await?;
            }
        }

        modify_state(|state| {
            state.app.saved_networks.retain(|n| n.id != *id);
            let _ = state.db.write_app_state(&state.app);
        });

        Ok(())
    }
}

// ── Public API ───────────────────────────────────────────────────────────────

impl WpaSupplicant {
    /// Construct a new `WpaSupplicant` backend.
    ///
    /// Looks up all currently managed interfaces from D-Bus and picks the
    /// active one according to this preference order:
    ///   1. `preferred_interface` from `wifi.conf`
    ///   2. The interface name persisted in `WpaState` (last session's choice)
    ///   3. The first managed interface found
    #[instrument(err, skip(conn))]
    pub async fn new(state: WpaState, conn: Connection) -> Result<Self, ManndError> {
        let service = String::from("fi.w1.wpa_supplicant1");
        let path = String::from("/fi/w1/wpa_supplicant1");

        let mut wpa = Self {
            active_interface: None,
            service,
            path,
            conn,
        };

        wpa.pick_active_interface(&state.active_interface_name)
            .await?;
        wpa.apply_global_policy().await?;

        Ok(wpa)
    }

    /// Returns every known interface (both managed by `wpa_supplicant` and
    /// unmanaged physical interfaces).  The result is used by the TUI to
    /// let the user add/remove interfaces
    #[instrument(err, skip(self))]
    pub async fn get_interfaces(&self) -> Result<Vec<WpaInterface>, ManndError> {
        let phys_interfaces = list_interfaces();
        let iface_paths = self.get_managed_interface_paths().await?;

        let mut managed_by_name: HashMap<String, ManagedInterface> = HashMap::new();
        for path in iface_paths {
            let iface_proxy = self.get_interface_proxy(path.clone()).await?;
            let ifname: String = get_prop_from_proxy(&iface_proxy, "Ifname").await?;
            managed_by_name.insert(ifname.clone(), ManagedInterface::new(ifname, path));
        }

        let mut result: Vec<WpaInterface> = Vec::new();

        for phy in &phys_interfaces {
            if let Some(managed) = managed_by_name.remove(phy) {
                result.push(WpaInterface::Managed(managed));
            } else {
                result.push(WpaInterface::Unmanaged(phy.clone()));
            }
        }

        // any managed interfaces not in the physical list still appear
        for (_name, managed) in managed_by_name {
            result.push(WpaInterface::Managed(managed));
        }

        Ok(result)
    }

    /// Register a new interface with `wpa_supplicant` and make it the active one.
    #[instrument(err, skip(self))]
    pub async fn create_interface(&mut self, ifname: &str) -> Result<(), ManndError> {
        let managed = self.create_interface_on_dbus(ifname).await?;
        self.active_interface = Some(managed);
        self.write_state()?;
        Ok(())
    }

    /// Deregister an interface from `wpa_supplicant`.  If it was the active
    /// interface the backend will attempt to fall back to another managed one.
    #[instrument(err, skip(self))]
    pub async fn remove_interface(&mut self, ifname: &str) -> Result<(), ManndError> {
        let ifaces = self.get_interfaces().await?;

        let Some(target) = ifaces.iter().find_map(|i| match i {
            WpaInterface::Managed(m) if m.name == ifname => Some(m.clone()),
            _ => None,
        }) else {
            return Err(ManndError::OperationFailed(format!(
                "WPA interface '{ifname}' could not be found"
            )));
        };

        let root_proxy = self.root_proxy().await?;
        root_proxy
            .call_noreply("RemoveInterface", &(target.path.clone()))
            .await?;

        let was_active = self
            .active_interface
            .as_ref()
            .is_some_and(|a| a.name == ifname);

        if was_active {
            // Try to pick a replacement from what remains on D-Bus
            self.pick_active_interface(&None).await?;
        }

        self.write_state()?;
        Ok(())
    }
}

// helpers
impl WpaSupplicant {
    /// Queries D-Bus for the list of managed interface object paths.
    async fn get_managed_interface_paths(&self) -> Result<Vec<OwnedObjectPath>, ManndError> {
        let proxy = self.root_proxy().await?;
        get_prop_from_proxy::<Vec<OwnedObjectPath>>(&proxy, "Interfaces").await
    }

    /// Builds a proxy for the `wpa_supplicant` root service object.
    async fn root_proxy(&self) -> Result<Proxy<'_>, ManndError> {
        Ok(Proxy::new(
            &self.conn,
            self.service.clone(),
            self.path.clone(),
            self.service.clone(),
        )
        .await?)
    }

    async fn active_interface_proxy(&self) -> Result<Proxy<'_>, ManndError> {
        let Some(interface) = &self.active_interface else {
            return Err(ManndError::OperationFailed(
                "wpa_supplicant has no interfaces".into(),
            ));
        };

        Ok(Proxy::new(
            &self.conn,
            self.service.clone(),
            interface.path.clone(),
            "fi.w1.wpa_supplicant1.Interface",
        )
        .await?)
    }

    async fn active_interface_props_proxy(&self) -> Result<Proxy<'_>, ManndError> {
        let Some(interface) = &self.active_interface else {
            return Err(ManndError::OperationFailed(
                "wpa_supplicant has no interfaces".into(),
            ));
        };

        Ok(Proxy::new(
            &self.conn,
            self.service.clone(),
            interface.path.clone(),
            "org.freedesktop.DBus.Properties",
        )
        .await?)
    }

    async fn remove_network_path(&self, path: &OwnedObjectPath) -> Result<(), ManndError> {
        let proxy = self.active_interface_proxy().await?;
        proxy.call::<_, _, ()>("RemoveNetwork", path).await?;
        Ok(())
    }

    async fn select_and_wait_connected(&self, path: &OwnedObjectPath) -> Result<(), ManndError> {
        let iface_proxy = self.active_interface_proxy().await?;
        let props_proxy = self.active_interface_props_proxy().await?;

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
                if iface != "fi.w1.wpa_supplicant1.Interface" {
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

    async fn is_connected(&self) -> Result<(bool, OwnedObjectPath), ManndError> {
        let cur_network = self
            .get_interface_prop::<OwnedObjectPath>("CurrentNetwork")
            .await?;

        let is_conn = cur_network.ne(&OwnedObjectPath::from(ObjectPath::from_str_unchecked("/")));
        Ok((is_conn, cur_network))
    }

    async fn network_properties(
        &self,
        path: &OwnedObjectPath,
    ) -> Result<HashMap<String, OwnedVariant>, ManndError> {
        let proxy = self.get_network_proxy(path.clone()).await?;
        get_prop_from_proxy::<HashMap<String, OwnedVariant>>(&proxy, "Properties").await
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

    /// Identities saved by the app plus profiles already registered in the supplicant.
    async fn known_identities(&self, saved: &[NetworkProfile]) -> HashSet<NetworkId> {
        let mut ids: HashSet<NetworkId> = saved.iter().map(|p| p.id.clone()).collect();

        let paths = match self
            .get_interface_prop::<Vec<OwnedObjectPath>>("Networks")
            .await
        {
            Ok(paths) => paths,
            Err(e) => {
                tracing::warn!("Could not read supplicant networks: {e}");
                return ids;
            }
        };

        for path in paths {
            match self.network_properties(&path).await {
                Ok(props) => {
                    if let Some(id) = Self::identity_from_properties(&props) {
                        ids.insert(id);
                    }
                }
                Err(e) => tracing::warn!("Could not read network properties: {e}"),
            }
        }
        ids
    }

    /// Identity of the completed connection together with the BSSID in use, if known.
    async fn connected_identity(&self, saved: &[NetworkProfile]) -> Option<ConnectedNetwork> {
        let (is_conn, path) = match self.is_connected().await {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!("Could not determine the current network: {e}");
                return None;
            }
        };
        if !is_conn {
            return None;
        }

        let properties = self.network_properties(&path).await.ok()?;
        let id = Self::identity_from_properties(&properties)?;
        let id = saved
            .iter()
            .find(|p| p.id.ssid == id.ssid && p.id.security == id.security)
            .map_or(id, |p| p.id.clone());

        let bssid = match self
            .get_interface_prop::<OwnedObjectPath>("CurrentBSS")
            .await
        {
            Ok(bss_path)
                if bss_path != OwnedObjectPath::from(ObjectPath::from_str_unchecked("/")) =>
            {
                let proxy = Proxy::new(
                    &self.conn,
                    self.service.clone(),
                    bss_path,
                    "fi.w1.wpa_supplicant1.BSS",
                )
                .await
                .ok()?;
                get_prop_from_proxy::<Vec<u8>>(&proxy, "BSSID")
                    .await
                    .ok()
                    .map(wpa_bssid_to_string)
                    .map(|bssid| bssid.to_ascii_lowercase())
            }
            _ => None,
        };

        Some(ConnectedNetwork { id, bssid })
    }

    /// Merges a BSS into `by_id`, keeping the connected entry or the strongest signal.
    fn merge_summary(
        by_id: &mut HashMap<NetworkId, (NetworkSummary, u16)>,
        info: NetworkSummary,
        freq: u16,
    ) {
        match by_id.entry(info.id.clone()) {
            std::collections::hash_map::Entry::Occupied(mut occupied) => {
                let (current, current_freq) = occupied.get_mut();
                let connected = info.flags.contains(NetworkFlags::CONNECTED);
                if connected
                    || (!current.flags.contains(NetworkFlags::CONNECTED) && freq > *current_freq)
                {
                    let flags = current.flags | info.flags;
                    *current = NetworkSummary { flags, ..info };
                    *current_freq = freq;
                } else {
                    current.flags |= info.flags;
                }
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert((info, freq));
            }
        }
    }

    async fn known_network_id(&self, path: &OwnedObjectPath) -> Option<NetworkId> {
        self.network_properties(path)
            .await
            .ok()
            .and_then(|props| Self::identity_from_properties(&props))
    }

    /// Select the active interface according to:
    ///   1. `preferred_interface` from config
    ///   2. `preferred_name` argument (last session's persisted name)
    ///   3. First available managed interface
    async fn pick_active_interface(
        &mut self,
        preferred_name: &Option<String>,
    ) -> Result<(), ManndError> {
        let iface_paths = self.get_managed_interface_paths().await?;

        // Build a (name, path) map for the currently managed interfaces
        let mut by_name: HashMap<String, ManagedInterface> = HashMap::new();
        for path in iface_paths {
            let proxy = self.get_interface_proxy(path.clone()).await?;
            let ifname: String = get_prop_from_proxy(&proxy, "Ifname").await?;
            by_name.insert(ifname.clone(), ManagedInterface::new(ifname, path));
        }

        let config_pref: Option<String> =
            with_state(|state| state.wifi_config.general.preferred_interface.clone()).flatten();

        self.active_interface = [config_pref.as_deref(), preferred_name.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|name| by_name.remove(name))
            .or_else(|| by_name.into_values().next());

        self.write_state()?;
        Ok(())
    }

    #[instrument(err, skip(self))]
    async fn apply_global_policy(&self) -> Result<(), ManndError> {
        let iface_paths = self.get_managed_interface_paths().await?;
        for path in iface_paths {
            let proxy = self.get_interface_proxy(path).await?;
            self.apply_global_policy_on_proxy(&proxy).await?;
        }
        Ok(())
    }

    async fn apply_global_policy_on_proxy(&self, proxy: &Proxy<'_>) -> Result<(), ManndError> {
        let Some(config) = with_state(|state| Arc::clone(&state.wifi_config)) else {
            return Ok(());
        };

        if let Some(country) = &config.general.country {
            proxy.set_property("Country", country.clone()).await?;
        }

        proxy
            .set_property("FastReauth", config.wpa.fast_reauth)
            .await?;

        if let Some(scan_interval) = config.wpa.scan_interval_sec {
            let interval_i32 = i32::try_from(scan_interval).map_err(|_| {
                ManndError::InvalidPropertyFormat(format!(
                    "scan_interval_sec out of range: {scan_interval}"
                ))
            })?;
            proxy.set_property("ScanInterval", interval_i32).await?;
        }

        let autoscan_type = match &config.wpa.autoscan {
            WpaAutoscan::Disabled => String::new(),
            WpaAutoscan::Exponential { base, limit } => format!("exponential:{base}:{limit}"),
            WpaAutoscan::Periodic { interval } => format!("periodic:{interval}"),
        };
        proxy.call_noreply("AutoScan", &autoscan_type).await?;

        Ok(())
    }

    #[instrument(err, skip(self))]
    async fn call_interface_method_noreply<T>(
        &self,
        method_name: &'static str,
        body: T,
    ) -> Result<(), ManndError>
    where
        T: serde::ser::Serialize + DynamicType + Debug + Send + Sync,
    {
        let proxy = self.active_interface_proxy().await?;
        proxy.call_noreply(method_name, &body).await?;
        Ok(())
    }

    fn write_state(&self) -> Result<(), ManndError> {
        let wpa_state = WpaState {
            active_interface_name: self.active_interface.as_ref().map(|m| m.name.clone()),
        };
        with_state(|state| state.db.write_wpa_state(&wpa_state)).transpose()?;
        Ok(())
    }

    async fn create_interface_on_dbus(&self, ifname: &str) -> Result<ManagedInterface, ManndError> {
        let mut body: HashMap<String, Variant> = HashMap::new();
        body.insert("Ifname".into(), Variant::from(ifname));

        let proxy = self.root_proxy().await?;
        let interface_path: OwnedObjectPath = proxy.call("CreateInterface", &body).await?;
        Ok(ManagedInterface::new(ifname.into(), interface_path))
    }

    /// Used for nearby networks that may not have been connected to yet
    #[instrument(err, skip(self))]
    async fn get_bss_info(
        &self,
        bss_path: OwnedObjectPath,
    ) -> Result<(NetworkSummary, u16), ManndError> {
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            bss_path,
            "fi.w1.wpa_supplicant1.BSS",
        )
        .await?;

        let bssid = get_prop_from_proxy::<Vec<u8>>(&proxy, "BSSID").await?;
        let bssid = wpa_bssid_to_string(bssid);
        let ssid_vec = get_prop_from_proxy::<Vec<u8>>(&proxy, "SSID").await?;
        let ssid = String::from_utf8_lossy(&ssid_vec).to_string();

        let signal_dbm = get_prop_from_proxy::<i16>(&proxy, "Signal").await.ok();
        let freq = get_prop_from_proxy::<u16>(&proxy, "Frequency").await?;

        let privacy = get_prop_from_proxy::<bool>(&proxy, "Privacy").await?;
        let wpa = get_prop_from_proxy::<HashMap<String, OwnedVariant>>(&proxy, "WPA")
            .await
            .unwrap_or_default();
        let rsn = get_prop_from_proxy::<HashMap<String, OwnedVariant>>(&proxy, "RSN").await?;
        let security = Self::classify_bss_security(privacy, &wpa, &rsn);

        let info = NetworkSummary {
            id: NetworkId::new(ssid, security),
            flags: NetworkFlags::NEARBY,
            signal_dbm,
            seen_bssid: Some(bssid),
            freq_mhz: Some(freq),
        };

        Ok((info, freq))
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
}

// Proxy & property utilities

impl WpaSupplicant {
    #[instrument(err)]
    async fn get_interface_prop<T>(&self, prop: &'static str) -> Result<T, ManndError>
    where
        T: DeserializeOwned + Type,
    {
        let proxy = self.active_interface_proxy().await?;
        get_prop_from_proxy::<T>(&proxy, prop).await
    }

    #[instrument(err, skip(self))]
    async fn get_interface_signal<'a, M>(
        &self,
        signal_name: M,
    ) -> Result<SignalStream<'a>, ManndError>
    where
        M: TryInto<MemberName<'a>> + Debug,
        M::Error: Into<zbus::Error>,
    {
        let proxy = self.active_interface_proxy().await?;
        let stream = proxy.receive_signal(signal_name).await?;
        Ok(stream)
    }

    async fn get_interface_proxy(
        &self,
        iface_path: OwnedObjectPath,
    ) -> Result<Proxy<'_>, ManndError> {
        Ok(Proxy::new(
            &self.conn,
            self.service.clone(),
            iface_path,
            "fi.w1.wpa_supplicant1.Interface",
        )
        .await?)
    }

    async fn get_network_proxy(&self, net_path: OwnedObjectPath) -> Result<Proxy<'_>, ManndError> {
        Ok(Proxy::new(
            &self.conn,
            self.service.clone(),
            net_path,
            "fi.w1.wpa_supplicant1.Network",
        )
        .await?)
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
            (SecurityKind::Wpa2, WifiCredentials::Passphrase(passphrase)) => {
                body.insert("key_mgmt".into(), Variant::new("WPA-PSK").try_to_owned()?);
                body.insert(
                    "psk".into(),
                    Variant::new(passphrase.expose()).try_to_owned()?,
                );
            }
            (SecurityKind::Wpa2, WifiCredentials::PskHex(psk_hex)) => {
                body.insert("key_mgmt".into(), Variant::new("WPA-PSK").try_to_owned()?);
                body.insert("psk".into(), Variant::new(psk_hex.expose()).try_to_owned()?);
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

        if self.active_interface.is_none() {
            return Err(ManndError::OperationFailed(
                "wpa_supplicant has no interfaces".into(),
            ));
        }

        let body = Self::build_add_network_body(profile)?;

        let proxy = self.active_interface_proxy().await?;
        let network_path: OwnedObjectPath = proxy.call("AddNetwork", &body).await?;

        Ok(network_path)
    }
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

// public types (used by TUI / messages)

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
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Managed(interface) => &interface.name,
            Self::Unmanaged(name) => name,
        }
    }

    #[must_use]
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
