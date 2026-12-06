use crate::{
    controller::WifiDaemonType,
    store::{NetworkId, NetworkProfile, NetworkSummary},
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
    Disconnect,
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
    Busy,
    SetNetworks(Vec<NetworkSummary>),
    SetWpaInterfaces(Vec<WpaInterface>),
    SetWireguardInfo { names: Vec<String>, active: bool },
    Started(Process),
    Connected(NetworkId),
    Disconnected,
    ForgotNetwork(NetworkId),
    Failed { process: Process, reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Process {
    WifiConnect,
    WifiScan,
    Generic,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Capability {
    pub wifi_daemon: Option<WifiDaemonType>,
    pub networkd_active: bool,
    pub wireguard: WireguardCapability,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WireguardCapability {
    pub installed: bool,
}
