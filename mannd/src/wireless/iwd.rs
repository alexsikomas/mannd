// D-Bus API: https://git.kernel.org/pub/scm/network/wireless/iwd.git/tree/doc
use futures::StreamExt;
use std::{collections::HashMap, time::Duration};
use tokio::time::{Instant, timeout};
use tracing::{info, instrument};
use zbus::{
    Connection, ObjectPath, OwnedObjectPath, OwnedVariant, fdo::ObjectManagerProxy,
    proxy::SignalStream,
};

use crate::{
    error::ManndError,
    store::{NetworkId, NetworkProfile, NetworkSummary, SecurityKind, WifiCredentials},
    wireless::{
        WifiBackend,
        agent::{AgentPassword, PasswordGuard},
        common::{NetworkFlags, get_prop_from_proxy, merge_summary, proxy},
    },
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const IWD_SERVICE: &str = "net.connman.iwd";
const IWD_ROOT_PATH: &str = "/net/connman/iwd";
const IWD_AGENT_PATH: &str = "/org/mannd/IwdAgent";
const IWD_DEVICE_IFACE: &str = "net.connman.iwd.Device";
const IWD_STATION_IFACE: &str = "net.connman.iwd.Station";
const IWD_NETWORK_IFACE: &str = "net.connman.iwd.Network";
const IWD_KNOWN_IFACE: &str = "net.connman.iwd.KnownNetwork";
const IWD_AGENT_MGR_IFACE: &str = "net.connman.iwd.AgentManager";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

#[derive(Debug)]
pub struct Iwd {
    path: OwnedObjectPath,
    conn: Connection,
    password: AgentPassword,
}

impl WifiBackend for Iwd {
    #[instrument(err, skip(self))]
    async fn scan_networks(&self) -> Result<Option<SignalStream<'static>>, ManndError> {
        let props_proxy = proxy(&self.conn, IWD_SERVICE, self.path.as_ref(), PROPS_IFACE).await?;
        // Subscribe before triggering the scan so a fast completion signal isn't missed.
        let stream = props_proxy.receive_signal("PropertiesChanged").await?;

        let station = proxy(
            &self.conn,
            IWD_SERVICE,
            self.path.as_ref(),
            IWD_STATION_IFACE,
        )
        .await?;
        if get_prop_from_proxy::<bool>(&station, "Scanning").await? {
            return Ok(Some(stream));
        }

        match station.call::<_, _, ()>("Scan", &()).await {
            Ok(()) => Ok(Some(stream)),
            Err(zbus::Error::MethodError(name, _, _))
                if matches!(
                    name.as_str(),
                    "net.connman.iwd.InProgress" | "net.connman.iwd.Busy"
                ) =>
            {
                Ok(Some(stream))
            }
            Err(e) => Err(e.into()),
        }
    }

    #[instrument(err, skip(self, _saved, _show_hidden))]
    async fn get_networks(
        &self,
        _saved: &[NetworkProfile],
        _show_hidden: bool,
    ) -> Result<Vec<NetworkSummary>, ManndError> {
        let station = proxy(
            &self.conn,
            IWD_SERVICE,
            self.path.as_ref(),
            IWD_STATION_IFACE,
        )
        .await?;
        let nearby_raw: Vec<(OwnedObjectPath, i16)> =
            station.call("GetOrderedNetworks", &()).await?;

        let objects = ObjectManagerProxy::new(&self.conn, IWD_SERVICE, "/")
            .await?
            .get_managed_objects()
            .await?;

        let mut by_id: HashMap<NetworkId, NetworkSummary> = HashMap::default();
        for (path, signal_centi_dbm) in nearby_raw {
            let Some(props) = objects
                .get(&path)
                .and_then(|ifaces| ifaces.get(IWD_NETWORK_IFACE))
            else {
                continue;
            };
            let Some(ssid) = prop_str(props, "Name") else {
                continue;
            };
            let sec_str = prop_str(props, "Type").unwrap_or_default();

            let mut flags = NetworkFlags::NEARBY;
            if props.contains_key("KnownNetwork") {
                flags |= NetworkFlags::KNOWN;
            }
            if props
                .get("Connected")
                .and_then(|v| v.downcast_ref::<bool>().ok())
                .unwrap_or(false)
            {
                flags |= NetworkFlags::CONNECTED;
            }

            merge_summary(
                &mut by_id,
                NetworkSummary {
                    id: NetworkId::new(ssid, Self::iwd_type_to_security(sec_str)),
                    flags,
                    // iwd reports signal strength in centi-dBm (100 * dBm).
                    signal_dbm: Some(signal_centi_dbm / 100),
                    seen_bssid: None,
                    freq_mhz: None,
                },
            );
        }

        // Known networks stay listed even when out of range.
        for interfaces in objects.values() {
            let Some(props) = interfaces.get(IWD_KNOWN_IFACE) else {
                continue;
            };
            let Some(ssid) = prop_str(props, "Name").filter(|s| !s.is_empty()) else {
                continue;
            };
            let sec_str = prop_str(props, "Type").unwrap_or_default();

            merge_summary(
                &mut by_id,
                NetworkSummary {
                    id: NetworkId::new(ssid, Self::iwd_type_to_security(sec_str)),
                    flags: NetworkFlags::KNOWN,
                    signal_dbm: None,
                    seen_bssid: None,
                    freq_mhz: None,
                },
            );
        }

        Ok(by_id.into_values().collect())
    }

    #[instrument(err, skip_all)]
    async fn connect_network(&self, profile: &NetworkProfile) -> Result<(), ManndError> {
        let password = match &profile.credentials {
            WifiCredentials::Passphrase(secret) | WifiCredentials::PskHex(secret) => {
                Some(secret.expose())
            }
            WifiCredentials::None => None,
        };
        self.connect_by_id(&profile.id, password).await
    }

    #[instrument(err, skip_all)]
    async fn connect_known(
        &self,
        id: &NetworkId,
        _saved: Option<&NetworkProfile>,
    ) -> Result<(), ManndError> {
        self.connect_by_id(id, None).await
    }

    #[instrument(err, skip(self))]
    async fn disconnect(&self) -> Result<(), ManndError> {
        let station = proxy(
            &self.conn,
            IWD_SERVICE,
            self.path.as_ref(),
            IWD_STATION_IFACE,
        )
        .await?;
        station
            .call::<_, _, ()>("Disconnect", &())
            .await
            .map_err(|err| {
                tracing::error!("Could not disconnect: {err}");
                ManndError::OperationFailed("Disconnect".to_string())
            })
    }

    #[instrument(err, skip_all)]
    async fn forget_network(&self, id: &NetworkId) -> Result<(), ManndError> {
        let known_path = self.find_object_path(IWD_KNOWN_IFACE, id).await?;
        let known = proxy(&self.conn, IWD_SERVICE, known_path, IWD_KNOWN_IFACE).await?;
        known.call::<_, _, ()>("Forget", &()).await.map_err(|e| {
            tracing::error!("Error occurred while trying to forget network: {e}");
            ManndError::OperationFailed("Remove network".to_string())
        })?;
        info!("Successfully forgot: {}", id.ssid);
        Ok(())
    }
}

impl Iwd {
    #[instrument(err, skip(conn, password))]
    pub async fn new(conn: Connection, password: AgentPassword) -> Result<Self, ManndError> {
        let path = Self::get_first_device(&conn).await?;
        Ok(Self {
            path,
            conn,
            password,
        })
    }

    #[instrument(err, skip(self))]
    pub async fn register_agent(&self) -> Result<(), ManndError> {
        self.set_agent_registration("RegisterAgent").await
    }

    #[instrument(err, skip(self))]
    pub async fn unregister_agent(&self) -> Result<(), ManndError> {
        self.set_agent_registration("UnregisterAgent").await
    }

    async fn set_agent_registration(&self, method: &str) -> Result<(), ManndError> {
        let mgr = proxy(&self.conn, IWD_SERVICE, IWD_ROOT_PATH, IWD_AGENT_MGR_IFACE).await?;
        let agent_path = ObjectPath::from_static_str(IWD_AGENT_PATH)?;
        mgr.call::<_, _, ()>(method, &(agent_path,))
            .await
            .map_err(|e| ManndError::OperationFailed(e.to_string()))
    }

    async fn connect_by_id(
        &self,
        id: &NetworkId,
        password: Option<&str>,
    ) -> Result<(), ManndError> {
        if !id.security.is_supported() {
            return Err(ManndError::UnsupportedSecurity(id.security));
        }
        let _guard = PasswordGuard::set(&self.password, password);
        self.connect_by_id_inner(id).await
    }

    async fn connect_by_id_inner(&self, id: &NetworkId) -> Result<(), ManndError> {
        let props_proxy = proxy(&self.conn, IWD_SERVICE, self.path.as_ref(), PROPS_IFACE).await?;
        // Subscribe before calling Connect so fast state changes aren't missed.
        let mut signal = props_proxy.receive_signal("PropertiesChanged").await?;

        let net_path = self.find_object_path(IWD_NETWORK_IFACE, id).await?;
        let net_proxy = proxy(&self.conn, IWD_SERVICE, net_path, IWD_NETWORK_IFACE).await?;

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        match timeout(CONNECT_TIMEOUT, net_proxy.call::<_, _, ()>("Connect", &())).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(Self::map_connect_error(err)),
            Err(_) => return Err(ManndError::Timeout),
        }

        if get_prop_from_proxy::<bool>(&net_proxy, "Connected")
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ManndError::Timeout);
        }

        let wait_res = timeout(remaining, async {
            let mut saw_connecting = false;
            while let Some(next) = signal.next().await {
                let body = next.body();
                let Ok((iface, changed_properties, _)) =
                    body.deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                else {
                    continue;
                };
                if iface != IWD_STATION_IFACE {
                    continue;
                }
                if let Some(state) = prop_str(&changed_properties, "State") {
                    match state {
                        "connecting" | "roaming" => saw_connecting = true,
                        "connected" => {
                            if get_prop_from_proxy::<bool>(&net_proxy, "Connected")
                                .await
                                .unwrap_or(false)
                            {
                                return Ok(());
                            }
                        }
                        "disconnected" if saw_connecting => {
                            return Err(ManndError::ConnectionFailed(
                                "Disconnected before completing connection".to_string(),
                            ));
                        }
                        _ => {}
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

    fn map_connect_error(err: zbus::Error) -> ManndError {
        if let zbus::Error::MethodError(name, desc, _) = &err {
            return Self::map_iwd_error_name(name.as_str(), desc.as_deref());
        }
        ManndError::Zbus(err)
    }

    fn map_iwd_error_name(name: &str, desc: Option<&str>) -> ManndError {
        let reason = match name {
            "net.connman.iwd.Failed" => "Authentication or connection failed".to_string(),
            "net.connman.iwd.InvalidFormat" => "Invalid passphrase format".to_string(),
            "net.connman.iwd.Aborted" => "Connection aborted".to_string(),
            "net.connman.iwd.Busy" | "net.connman.iwd.InProgress" => {
                "Another connection attempt is already in progress".to_string()
            }
            "net.connman.iwd.NoAgent" => "Wi-Fi credential agent is not registered".to_string(),
            "net.connman.iwd.NotConfigured" => "Network is not configured".to_string(),
            other => match desc {
                Some(d) if !d.is_empty() => format!("{other}: {d}"),
                _ => other.to_string(),
            },
        };
        ManndError::ConnectionFailed(reason)
    }

    async fn get_first_device(conn: &Connection) -> Result<OwnedObjectPath, ManndError> {
        let obj_mgr = ObjectManagerProxy::new(conn, IWD_SERVICE, "/").await?;
        for (path, interfaces) in obj_mgr.get_managed_objects().await? {
            if interfaces.contains_key(IWD_DEVICE_IFACE) {
                return Ok(path);
            }
        }
        Err(ManndError::OperationFailed(
            "Could not find a device, is iwd installed?".to_string(),
        ))
    }

    async fn find_object_path(
        &self,
        iface: &str,
        id: &NetworkId,
    ) -> Result<OwnedObjectPath, ManndError> {
        let expected_type = Self::iwd_security_type(id.security)?;
        let objects = ObjectManagerProxy::new(&self.conn, IWD_SERVICE, "/")
            .await?
            .get_managed_objects()
            .await?;

        for (path, interfaces) in objects {
            let Some(props) = interfaces.get(iface) else {
                continue;
            };
            if iface == IWD_NETWORK_IFACE {
                let same_device = props
                    .get("Device")
                    .and_then(|v| v.downcast_ref::<ObjectPath<'_>>().ok())
                    .is_some_and(|dev| dev == self.path.as_ref());
                if !same_device {
                    continue;
                }
            }
            if prop_str(props, "Name") == Some(id.ssid.as_str())
                && prop_str(props, "Type") == Some(expected_type)
            {
                return Ok(path);
            }
        }
        Err(ManndError::NetworkNotFound)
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

fn prop_str<'a>(props: &'a HashMap<String, OwnedVariant>, key: &str) -> Option<&'a str> {
    props.get(key).and_then(|v| v.downcast_ref::<&str>().ok())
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
        assert_eq!(
            Iwd::iwd_type_to_security("unknown"),
            SecurityKind::Unsupported
        );

        assert_eq!(Iwd::iwd_security_type(SecurityKind::Open).unwrap(), "open");
        assert_eq!(Iwd::iwd_security_type(SecurityKind::Owe).unwrap(), "open");
        assert_eq!(Iwd::iwd_security_type(SecurityKind::Wpa2).unwrap(), "psk");
        assert_eq!(
            Iwd::iwd_security_type(SecurityKind::Wpa3Sae).unwrap(),
            "psk"
        );
        assert!(matches!(
            Iwd::iwd_security_type(SecurityKind::Enterprise),
            Err(ManndError::UnsupportedSecurity(SecurityKind::Enterprise))
        ));
        assert!(matches!(
            Iwd::iwd_security_type(SecurityKind::Unsupported),
            Err(ManndError::UnsupportedSecurity(SecurityKind::Unsupported))
        ));
    }

    #[test]
    fn maps_iwd_connect_errors_without_hardcoding_wrong_password() {
        let failed = Iwd::map_iwd_error_name("net.connman.iwd.Failed", None);
        assert!(matches!(failed, ManndError::ConnectionFailed(ref s) if s.contains("failed")));

        let busy = Iwd::map_iwd_error_name("net.connman.iwd.InProgress", None);
        assert!(matches!(busy, ManndError::ConnectionFailed(ref s) if s.contains("progress")));

        let other = Iwd::map_iwd_error_name("net.connman.iwd.NotConnected", Some("no link"));
        assert!(matches!(other, ManndError::ConnectionFailed(ref s) if s.contains("no link")));
    }
}
