// Dbus api: https://git.kernel.org/pub/scm/network/wireless/iwd.git/tree/doc
use futures::StreamExt;
use std::{collections::HashMap, fmt::Debug, sync::Arc, time::Duration};
use tokio::{sync::RwLock, time::timeout};

use tracing::{info, instrument};
use zbus::{
    Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, fdo::ObjectManagerProxy,
    proxy::SignalStream,
};

use crate::{
    error::ManndError,
    modify_state,
    store::{NetworkId, NetworkProfile, NetworkSummary, SecurityKind, WifiCredentials},
    utils::ssid_to_hex,
    wireless::{
        WifiBackend,
        agent::AgentState,
        common::{NetworkFlags, get_prop_from_proxy},
    },
    with_state,
};

#[derive(Debug)]
pub struct Iwd {
    /// device path
    path: OwnedObjectPath,
    service: String,
    /// System connection
    conn: Connection,
    agent_state: Arc<RwLock<AgentState>>,
}

impl WifiBackend for Iwd {
    #[instrument(err, skip(self))]
    async fn scan_networks(&self) -> Result<Option<SignalStream<'static>>, ManndError> {
        let proxy = self.get_interface_proxy("Station").await?;
        if get_prop_from_proxy::<bool>(&proxy, "Scanning").await? {
            return Ok(None);
        }

        proxy.call_noreply("Scan", &()).await?;
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            self.path.clone(),
            "org.freedesktop.DBus.Properties",
        )
        .await?;
        Ok(Some(proxy.receive_signal("PropertiesChanged").await?))
    }

    #[instrument(err, skip(self))]
    async fn get_networks(&self) -> Result<Vec<NetworkSummary>, ManndError> {
        let station = self.get_interface_proxy("Station").await?;
        let nearby_raw: Vec<(OwnedObjectPath, i16)> =
            station.call("GetOrderedNetworks", &()).await?;

        if nearby_raw.is_empty() {
            return Ok(vec![]);
        }

        let mut nearby_info: Vec<NetworkSummary> = vec![];
        for ap in nearby_raw {
            nearby_info.push(self.get_ap_info(ap.0, Some(ap.1)).await?);
        }

        let mut by_ssid: HashMap<String, NetworkSummary> = nearby_info
            .into_iter()
            .map(|n| (n.id.ssid.clone(), n))
            .collect();

        let obj_proxy = ObjectManagerProxy::new(&self.conn, self.service.clone(), "/").await?;
        for (_path, interfaces) in obj_proxy.get_managed_objects().await? {
            let Some(props) = interfaces.get("net.connman.iwd.KnownNetwork") else {
                continue;
            };

            let ssid = props
                .get("Name")
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .map(std::string::ToString::to_string)
                .unwrap_or_default();

            let sec_str = props
                .get("Type")
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .map(std::string::ToString::to_string)
                .unwrap_or_default();

            if !ssid.is_empty() {
                by_ssid
                    .entry(ssid.clone())
                    .and_modify(|n| n.flags.insert(NetworkFlags::KNOWN))
                    .or_insert_with(|| NetworkSummary {
                        id: NetworkId::new(ssid, Self::iwd_type_to_security(&sec_str)),
                        flags: NetworkFlags::KNOWN,
                        signal_dbm: None,
                        seen_bssid: None,
                        freq_mhz: None,
                    });
            }
        }

        let mut networks: Vec<NetworkSummary> = by_ssid.into_values().collect();
        with_state(|state| {
            state
                .wifi_config
                .ui
                .sort_networks_by
                .sort_networks(&mut networks);
        });
        Ok(networks)
    }

    #[instrument(err, skip_all)]
    async fn connect_network(&self, profile: &NetworkProfile) -> Result<(), ManndError> {
        let password = match &profile.credentials {
            WifiCredentials::Passphrase(secret) | WifiCredentials::PskHex(secret) => {
                Some(secret.expose().to_string())
            }
            WifiCredentials::None => None,
        };

        self.connect_by_id(&profile.id, password.as_deref()).await?;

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
        self.connect_by_id(id, None).await
    }

    #[instrument(err, skip(self))]
    async fn disconnect(&self) -> Result<(), ManndError> {
        let proxy = self.get_interface_proxy("Station").await?;
        let resp: Result<(), zbus::Error> = proxy.call("Disconnect", &()).await;
        info!("Calling the disconnect function");
        match resp {
            Ok(()) => {
                info!("Disconnected from network");
                Ok(())
            }
            Err(err) => {
                tracing::error!("Could not disconnect. {err}");
                Err(ManndError::OperationFailed("Disconnect".to_string()))
            }
        }
    }

    #[instrument(err, skip_all)]
    async fn forget_network(&self, id: &NetworkId) -> Result<(), ManndError> {
        let known_path = self.find_known_network_path(id).await?;
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            known_path,
            "net.connman.iwd.KnownNetwork",
        )
        .await?;

        let res: Result<(), zbus::Error> = proxy.call("Forget", &()).await;
        match res {
            Ok(()) => {
                info!("Successfully forgot: {}", id.ssid);
                modify_state(|state| {
                    state.app.saved_networks.retain(|n| n.id != *id);
                    let _ = state.db.write_app_state(&state.app);
                });
                Ok(())
            }
            Err(e) => {
                tracing::error!("Error occurred while trying to forget network: {e}");
                Err(ManndError::OperationFailed("Remove network".to_string()))
            }
        }
    }
}

impl Iwd {
    #[instrument(err, skip(conn, agent_state))]
    pub async fn new(
        conn: Connection,
        agent_state: Arc<RwLock<AgentState>>,
    ) -> Result<Self, ManndError> {
        let service = "net.connman.iwd".to_string();

        match Self::get_first_device(&conn, &service).await {
            Ok(path) => Ok(Self {
                path,
                service,
                conn,
                agent_state,
            }),
            Err(e) => Err(e),
        }
    }

    #[instrument(err, skip(self))]
    pub async fn unregister_agent(&self) -> Result<(), ManndError> {
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            "/net/connman/iwd",
            "net.connman.iwd.AgentManager",
        )
        .await?;

        let agent_path = "/org/mannd/IwdAgent";
        let agent_objpath = OwnedObjectPath::try_from(agent_path)?;

        let resp: Result<(), zbus::Error> = proxy.call("UnregisterAgent", &(agent_objpath)).await;
        match resp {
            Ok(()) => {
                info!("Sucessfully unregisted agent");
                Ok(())
            }
            Err(e) => {
                tracing::error!("Error unregistering agent: {e}");
                Err(ManndError::OperationFailed(e.to_string()))
            }
        }
    }
}

// Helper methods
impl Iwd {
    async fn connect_by_id(
        &self,
        id: &NetworkId,
        password: Option<&str>,
    ) -> Result<(), ManndError> {
        if !id.security.is_supported() {
            return Err(ManndError::UnsupportedSecurity(id.security));
        }

        if let Some(pass) = password
            && let Ok(mut writer) = self.agent_state.try_write()
        {
            writer.password = Some(pass.to_string());
        }

        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            self.network_path(id)?,
            "net.connman.iwd.Network",
        )
        .await?;
        proxy.call_noreply("Connect", &()).await?;

        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            self.path.clone(),
            "org.freedesktop.DBus.Properties",
        )
        .await?;

        let mut signal = proxy.receive_signal("PropertiesChanged").await?;
        let timeout_s = Duration::from_secs(10);

        let conn_res = timeout(timeout_s, async {
            while let Some(next) = signal.next().await {
                let body = next.body();
                let (_, changed_properties, _): (String, HashMap<String, OwnedVariant>, Vec<String>) =
                    body.deserialize()?;
                if let Some(val) = changed_properties.get("State") {
                    let state = val.downcast_ref::<String>()?;
                    if state == "disconnected" {
                        return Err(ManndError::ConnectionFailed("Wrong password".to_string()));
                    } else if state == "connected" {
                        return Ok(());
                    }
                }
            }
            Err(ManndError::ConnectionFailed(
                "Signal stream ended unexpectedly".to_string(),
            ))
        })
        .await;

        match conn_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ManndError::ConnectionFailed("Wrong password".to_string())),
        }
    }

    #[instrument(err, skip(self))]
    async fn get_ap_info(
        &self,
        path: OwnedObjectPath,
        signal_dbm: Option<i16>,
    ) -> Result<NetworkSummary, ManndError> {
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            path,
            "net.connman.iwd.Network",
        )
        .await?;

        let ssid = get_prop_from_proxy::<String>(&proxy, "Name").await?;
        let sec_str = get_prop_from_proxy::<String>(&proxy, "Type").await?;
        let mut flags = NetworkFlags::NEARBY;
        if get_prop_from_proxy::<OwnedObjectPath>(&proxy, "KnownNetwork")
            .await
            .is_ok()
        {
            flags |= NetworkFlags::KNOWN;
        }
        if get_prop_from_proxy::<bool>(&proxy, "Connected")
            .await
            .unwrap_or(false)
        {
            flags |= NetworkFlags::CONNECTED;
        }

        Ok(NetworkSummary {
            id: NetworkId::new(ssid, Self::iwd_type_to_security(&sec_str)),
            flags,
            signal_dbm,
            seen_bssid: None,
            freq_mhz: None,
        })
    }

    /// Returns the first iwd Device object path found, or an error if none exists.
    async fn get_first_device(
        conn: &Connection,
        service: &str,
    ) -> Result<OwnedObjectPath, ManndError> {
        let proxy = ObjectManagerProxy::new(conn, service, "/").await?;
        for (path, interface) in proxy.get_managed_objects().await? {
            if interface.contains_key("net.connman.iwd.Device") {
                return Ok(path);
            }
        }
        Err(ManndError::DeviceNotFound(
            "Could not find a device, is iwd installed?".to_string(),
        ))
    }

    #[instrument(err, skip(self))]
    pub async fn register_agent(&self) -> Result<(), ManndError> {
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            "/net/connman/iwd",
            "net.connman.iwd.AgentManager",
        )
        .await?;

        let agent_path = ObjectPath::from_static_str("/org/mannd/IwdAgent")?;
        let resp: Result<(), zbus::Error> = proxy.call("RegisterAgent", &(agent_path)).await;
        match resp {
            Ok(()) => {
                info!("Agent registration call successful.");
                Ok(())
            }
            Err(e) => {
                tracing::error!("Error registering agent: {e}");
                Err(ManndError::OperationFailed(e.to_string()))
            }
        }
    }

    #[instrument(err, skip(self))]
    pub async fn get_modes(&self) -> Result<Vec<String>, ManndError> {
        let proxy = Proxy::new(
            &self.conn,
            self.service.clone(),
            self.path.clone(),
            "net.connman.iwd.Adapter",
        )
        .await?;

        let modes = get_prop_from_proxy::<Vec<String>>(&proxy, "SupportedModes").await?;
        Ok(modes)
    }

    #[instrument(err, skip(self))]
    async fn get_interface_proxy(&self, interface: &'static str) -> Result<Proxy<'_>, ManndError> {
        Ok(Proxy::new(
            &self.conn,
            self.service.clone(),
            self.path.clone(),
            format!("net.connman.iwd.{interface}"),
        )
        .await?)
    }

    async fn find_known_network_path(&self, id: &NetworkId) -> Result<OwnedObjectPath, ManndError> {
        let obj_proxy = ObjectManagerProxy::new(&self.conn, self.service.clone(), "/").await?;
        for (path, interfaces) in obj_proxy.get_managed_objects().await? {
            let Some(props) = interfaces.get("net.connman.iwd.KnownNetwork") else {
                continue;
            };
            let ssid = props
                .get("Name")
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .unwrap_or_default();
            let sec_str = props
                .get("Type")
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .unwrap_or_default();
            if ssid == id.ssid && Self::iwd_type_to_security(sec_str) == id.security {
                return Ok(path);
            }
        }
        Err(ManndError::NetworkNotFound)
    }

    fn network_path(&self, id: &NetworkId) -> Result<String, ManndError> {
        Ok(format!(
            "{}/{}_{}",
            self.path,
            ssid_to_hex(&id.ssid),
            Self::iwd_security_type(id.security)?
        ))
    }

    const fn iwd_security_type(security: SecurityKind) -> Result<&'static str, ManndError> {
        match security {
            SecurityKind::Open | SecurityKind::Owe => Ok("open"),
            SecurityKind::Wpa2 | SecurityKind::Wpa3Sae | SecurityKind::Wpa3Transition => Ok("psk"),
            SecurityKind::Enterprise | SecurityKind::Unsupported => {
                Err(ManndError::UnsupportedSecurity(security))
            }
        }
    }

    fn iwd_type_to_security(type_str: &str) -> SecurityKind {
        match type_str {
            "open" => SecurityKind::Open,
            "psk" => SecurityKind::Wpa2,
            "8021x" => SecurityKind::Enterprise,
            _ => SecurityKind::Unsupported,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_iwd_security_types_fail_closed() {
        assert_eq!(Iwd::iwd_type_to_security("open"), SecurityKind::Open);
        assert_eq!(Iwd::iwd_type_to_security("psk"), SecurityKind::Wpa2);
        assert_eq!(Iwd::iwd_type_to_security("8021x"), SecurityKind::Enterprise);
        assert_eq!(Iwd::iwd_type_to_security("wep"), SecurityKind::Unsupported);
        assert_eq!(Iwd::iwd_type_to_security(""), SecurityKind::Unsupported);
        assert_eq!(Iwd::iwd_type_to_security("unknown"), SecurityKind::Unsupported);

        assert_eq!(Iwd::iwd_security_type(SecurityKind::Open).unwrap(), "open");
        assert_eq!(Iwd::iwd_security_type(SecurityKind::Wpa2).unwrap(), "psk");
        assert!(matches!(
            Iwd::iwd_security_type(SecurityKind::Enterprise),
            Err(ManndError::UnsupportedSecurity(SecurityKind::Enterprise))
        ));
        assert!(matches!(
            Iwd::iwd_security_type(SecurityKind::Unsupported),
            Err(ManndError::UnsupportedSecurity(SecurityKind::Unsupported))
        ));
    }
}
