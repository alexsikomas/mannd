use zbus::proxy::SignalStream;

use crate::{
    error::ManndError,
    store::{NetworkId, NetworkProfile, NetworkSummary},
};

pub mod agent;
pub mod common;
pub mod iwd;
pub mod wifi_config;
pub mod wpa_supplicant;

#[allow(async_fn_in_trait)]
pub trait WifiBackend {
    async fn scan_networks(&self) -> Result<Option<SignalStream<'static>>, ManndError>;
    async fn get_networks(
        &self,
        saved: &[NetworkProfile],
        show_hidden: bool,
    ) -> Result<Vec<NetworkSummary>, ManndError>;
    async fn connect_network(&self, profile: &NetworkProfile) -> Result<(), ManndError>;
    async fn connect_known(
        &self,
        id: &NetworkId,
        saved: Option<&NetworkProfile>,
    ) -> Result<(), ManndError>;
    async fn disconnect(&self) -> Result<(), ManndError>;
    async fn forget_network(&self, id: &NetworkId) -> Result<(), ManndError>;
}
