//! # Controller
//!
//! Synchronises the various networking backends.
//!
//! ## Backends
//! - General Wi-Fi
//!     - [iwd](crate::wireless::iwd)
//!     - [`wpa_supplicant`](crate::wireless::wpa_supplicant)
//! - Other
//!     - [`WireGuard`](crate::wireguard)

use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc};
use tokio::sync::RwLock;
use tracing::{info, instrument};
use zbus::{Connection, proxy::SignalStream};

use crate::{
    error::ManndError,
    store::{
        ApplicationState, LoadedStore, ManndStore, NetworkId, NetworkProfile, NetworkSummary,
        WpaState,
    },
    systemd::systemctl::is_service_active,
    utils::validate_profile,
    wireguard::network::Wireguard,
    wireless::{
        WifiBackend,
        agent::{AgentState, IwdAgent},
        iwd::Iwd,
        wifi_config::WifiConfig,
        wpa_supplicant::{WpaInterface, WpaSupplicant},
    },
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum WifiDaemonType {
    Iwd,
    Wpa,
}

#[derive(Debug)]
pub enum WirelessAdapter {
    Iwd(Iwd),
    Wpa(WpaSupplicant),
}

#[derive(Debug)]
pub struct Controller {
    wifi: Option<WirelessAdapter>,
    wg: Option<Wireguard>,
    connection: Connection,
    store: ManndStore,
    app_state: ApplicationState,
    wpa_state: WpaState,
    wifi_config: WifiConfig,
}

macro_rules! dispatch_wifi {
    ($wifi:expr, |$backend:ident| $body:expr) => {
        match $wifi {
            Some(WirelessAdapter::Iwd($backend)) => $body,
            Some(WirelessAdapter::Wpa($backend)) => $body,
            None => Err(ManndError::NoWifiDaemon),
        }
    };
}

impl Controller {
    #[instrument(err, skip(loaded, wifi_config))]
    pub async fn new(loaded: LoadedStore, wifi_config: WifiConfig) -> Result<Self, ManndError> {
        let connection = Connection::system().await?;
        Ok(Self {
            wifi: None,
            wg: None,
            connection,
            store: loaded.store,
            app_state: loaded.app,
            wpa_state: loaded.wpa,
            wifi_config,
        })
    }

    pub async fn connect_wifi_adapter(&mut self) {
        if is_service_active(&self.connection, "iwd")
            .await
            .is_some_and(|v| v)
        {
            match self.connect_iwd().await {
                Ok(()) => info!("Wi-Fi Daemon Connected: iwd"),
                Err(e) => tracing::error!("Failed to init iwd: {e}"),
            }
            return;
        }

        if is_service_active(&self.connection, "wpa_supplicant")
            .await
            .is_some_and(|v| v)
        {
            match self.connect_wpa().await {
                Ok(()) => info!("Wi-Fi Daemon Connected: wpa_supplicant"),
                Err(e) => tracing::error!("Failed to init wpa_supplicant: {e}"),
            }
            return;
        }

        tracing::warn!("Could not connect to any Wi-Fi daemon.");
    }

    #[instrument(err, skip(self))]
    async fn connect_iwd(&mut self) -> Result<(), ManndError> {
        let agent_state = Arc::new(RwLock::new(AgentState::default()));
        let conn = zbus::connection::Builder::system()
            .serve_at("/org/mannd/IwdAgent", IwdAgent::new(Arc::clone(&agent_state)))
            .build()
            .await?;

        let iwd = Iwd::new(conn.clone(), agent_state).await?;
        self.connection = conn;
        iwd.register_agent().await?;
        self.wifi = Some(WirelessAdapter::Iwd(iwd));
        Ok(())
    }

    #[instrument(err, skip(self))]
    async fn connect_wpa(&mut self) -> Result<(), ManndError> {
        let wpa = WpaSupplicant::new(
            self.wpa_state.active_interface_name.as_deref(),
            &self.wifi_config,
            self.connection.clone(),
        )
        .await?;
        self.wpa_state.active_interface_name = wpa.active_interface_name().map(str::to_owned);
        self.persist_wpa_state()?;
        self.wifi = Some(WirelessAdapter::Wpa(wpa));
        Ok(())
    }

    #[instrument(err, skip(self))]
    pub async fn connect_wireguard_conf(&mut self, file: &Path) -> Result<(), ManndError> {
        let wg = match &mut self.wg {
            Some(wg) => wg,
            None => self.wg.insert(Wireguard::new().await?),
        };
        wg.connect_conf(file).await
    }

    #[instrument(err, skip(self))]
    pub async fn disconnect_wireguard(&mut self) -> Result<(), ManndError> {
        match &mut self.wg {
            Some(wg) if wg.is_active() => wg.disconnect().await,
            _ => Ok(()),
        }
    }

    pub async fn networkd_status(&self) -> bool {
        is_service_active(&self.connection, "systemd-networkd")
            .await
            .unwrap_or(false)
    }

    #[instrument(err, skip_all)]
    pub async fn scan(&self) -> Result<Option<SignalStream<'static>>, ManndError> {
        dispatch_wifi!(&self.wifi, |b| b.scan_networks().await)
    }

    #[instrument(err, skip_all)]
    pub async fn connect_network(&mut self, profile: &NetworkProfile) -> Result<(), ManndError> {
        validate_profile(profile)?;
        dispatch_wifi!(&self.wifi, |b| b.connect_network(profile).await)?;

        // iwd persists profiles under /var/lib/iwd; only wpa_supplicant relies on mannd's store.
        if matches!(self.wifi, Some(WirelessAdapter::Wpa(_))) {
            if let Some(existing) = self
                .app_state
                .saved_networks
                .iter_mut()
                .find(|n| n.id == profile.id)
            {
                *existing = profile.clone();
            } else {
                self.app_state.saved_networks.push(profile.clone());
            }
            if let Err(e) = self.store.write_app_state(&self.app_state) {
                tracing::warn!("Failed to persist saved Wi-Fi profile: {e}");
            }
        }
        Ok(())
    }

    #[instrument(err, skip_all)]
    pub async fn connect_known(&self, id: &NetworkId) -> Result<(), ManndError> {
        if !id.security.is_supported() {
            return Err(ManndError::UnsupportedSecurity(id.security));
        }
        let saved = self.app_state.saved_networks.iter().find(|p| p.id == *id);
        dispatch_wifi!(&self.wifi, |b| b.connect_known(id, saved).await)
    }

    #[instrument(err, skip(self))]
    pub async fn disconnect_network(&self) -> Result<(), ManndError> {
        dispatch_wifi!(&self.wifi, |b| b.disconnect().await)
    }

    #[instrument(err, skip_all)]
    pub async fn remove_network(&mut self, id: &NetworkId) -> Result<(), ManndError> {
        dispatch_wifi!(&self.wifi, |b| b.forget_network(id).await)?;
        if matches!(self.wifi, Some(WirelessAdapter::Wpa(_))) {
            self.app_state.saved_networks.retain(|n| n.id != *id);
            if let Err(e) = self.store.write_app_state(&self.app_state) {
                tracing::warn!("Failed to persist forgotten Wi-Fi profile: {e}");
            }
        }
        Ok(())
    }

    #[instrument(err, skip(self))]
    pub async fn get_networks(&self) -> Result<Vec<NetworkSummary>, ManndError> {
        let mut networks = dispatch_wifi!(&self.wifi, |b| {
            b.get_networks(
                &self.app_state.saved_networks,
                self.wifi_config.ui.show_hidden_networks,
            )
            .await
        })?;
        self.wifi_config
            .ui
            .sort_networks_by
            .sort_networks(&mut networks);
        Ok(networks)
    }

    pub const fn get_wifi_daemon_type(&self) -> Option<WifiDaemonType> {
        match self.wifi {
            Some(WirelessAdapter::Iwd(_)) => Some(WifiDaemonType::Iwd),
            Some(WirelessAdapter::Wpa(_)) => Some(WifiDaemonType::Wpa),
            None => None,
        }
    }

    pub fn is_wireguard_connected(&self) -> bool {
        self.wg.as_ref().is_some_and(Wireguard::is_active)
    }

    #[instrument(err, skip(self))]
    pub async fn wpa_interfaces(&self) -> Result<Vec<WpaInterface>, ManndError> {
        self.wpa_ref()?.get_interfaces().await
    }

    #[instrument(err, skip(self))]
    pub async fn wpa_create_interface(&mut self, ifname: &str) -> Result<(), ManndError> {
        let config = &self.wifi_config;
        let wpa = match &mut self.wifi {
            Some(WirelessAdapter::Wpa(wpa)) => wpa,
            Some(WirelessAdapter::Iwd(_)) => {
                return Err(ManndError::OperationFailed(
                    "WPA interface actions require wpa_supplicant".into(),
                ));
            }
            None => return Err(ManndError::NoWifiDaemon),
        };
        wpa.create_interface(ifname, config).await?;
        self.wpa_state.active_interface_name = wpa.active_interface_name().map(str::to_owned);
        self.persist_wpa_state()
    }

    #[instrument(err, skip(self))]
    pub async fn wpa_remove_interface(&mut self, ifname: &str) -> Result<(), ManndError> {
        let config = &self.wifi_config;
        let wpa = match &mut self.wifi {
            Some(WirelessAdapter::Wpa(wpa)) => wpa,
            Some(WirelessAdapter::Iwd(_)) => {
                return Err(ManndError::OperationFailed(
                    "WPA interface actions require wpa_supplicant".into(),
                ));
            }
            None => return Err(ManndError::NoWifiDaemon),
        };
        wpa.remove_interface(ifname, config).await?;
        self.wpa_state.active_interface_name = wpa.active_interface_name().map(str::to_owned);
        self.persist_wpa_state()
    }

    pub async fn exit(&mut self) {
        if let Some(WirelessAdapter::Iwd(iwd)) = &self.wifi
            && let Err(e) = iwd.unregister_agent().await
        {
            tracing::warn!("Failed to unregister iwd agent on exit: {e}");
        }
        if let Err(e) = self.store.write_app_state(&self.app_state) {
            tracing::warn!("Failed to save app state on exit: {e}");
        }
    }

    fn wpa_ref(&self) -> Result<&WpaSupplicant, ManndError> {
        match &self.wifi {
            Some(WirelessAdapter::Wpa(wpa)) => Ok(wpa),
            Some(WirelessAdapter::Iwd(_)) => Err(ManndError::OperationFailed(
                "WPA interface actions require wpa_supplicant".into(),
            )),
            None => Err(ManndError::NoWifiDaemon),
        }
    }

    fn persist_wpa_state(&self) -> Result<(), ManndError> {
        self.store.write_wpa_state(&self.wpa_state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_new_controller() -> Result<(), ManndError> {
        let file = tempfile::NamedTempFile::new()?;
        let db = redb::Database::create(file.path())?;
        let loaded = LoadedStore {
            store: ManndStore::init_from_db(db),
            app: ApplicationState::default(),
            wpa: WpaState::default(),
        };
        let _controller = Controller::new(loaded, WifiConfig::default()).await?;
        Ok(())
    }
}
