use crate::{
    controller::WifiDaemonType,
    store::{NetworkId, NetworkProfile, NetworkSummary, WgMeta},
    wireless::wpa_supplicant::WpaInterface,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum NetworkAction {
    GetCapabilities,
    Wifi(WifiAction),
    Wireguard(WireguardAction),
    Wpa(WpaAction),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum WifiAction {
    Scan,
    GetNetworks,
    Connect(NetworkProfile),
    ConnectKnown(NetworkId),
    Disconnect,
    Forget(NetworkId),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum WireguardAction {
    Toggle,
    GetInfo,
    Connect(PathBuf),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum WpaAction {
    GetInterfaces,
    CreateInterface(String),
    RemoveInterface(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum NetworkState {
    SetCapabilities(Capability),
    /// Sent to a client that connects while another one is being served
    Busy,

    // wifi
    SetNetworks(Vec<NetworkSummary>),
    SetInterfaces(Vec<String>),

    // wpa
    SetWpaInterfaces(Vec<WpaInterface>),

    // wireguard
    SetWireguardInfo {
        names: Vec<String>,
        meta: Vec<WgMeta>,
        active: bool,
    },

    // FUTURE: NETWORKD
    // SetNetworkdFiles(Vec<PathBuf>),
    Start(Started),
    Success(Success),
    Failed(Failure),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Started(pub Process);

#[derive(Debug, Serialize, Deserialize)]
pub enum Success {
    Generic,
    Connected(NetworkId),
    Disconnected,
    ForgotNetwork(NetworkId),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Process {
    WifiConnect,
    WifiScan,
    Generic,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Failure {
    pub process: Process,
    pub reason: String,
}

impl Failure {
    pub fn new(process: Process, reason: impl Into<String>) -> Self {
        Self {
            process,
            reason: reason.into(),
        }
    }
}

// determines what options will be visible/selectable
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Capability {
    pub wifi_daemon: Option<WifiDaemonType>,
    pub networkd_active: bool,
    // installed, wg-mannd interface active
    pub wireguard: WireguardCapability,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WireguardCapability {
    pub installed: bool,
}

// /// For connecting to APs used by wpa and iwd
// #[derive(Builder, Debug, Serialize, Deserialize, Clone)]
// pub struct ApConnectInfo {
//     pub ssid: String,
//     pub security: Security,
//     pub credentials: Credentials,
// }
//
// #[derive(Debug, Clone, Serialize, Deserialize)]
// pub enum Credentials {
//     Password(String),
//     // Eap(EapInfo),
// }
