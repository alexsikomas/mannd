use std::{collections::HashMap, future::pending, path::Path, process::Command};

use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, instrument};
use zbus::{Message, OwnedVariant, proxy::SignalStream};

use crate::{
    controller::{Controller, WifiDaemonType},
    error::ManndError,
    state::messages::{
        Capability, NetworkAction, NetworkState, Process, WifiAction, WireguardAction,
        WireguardCapability, WpaAction,
    },
    store::LoadedStore,
    wireguard::{WG_DIR, wg_ini::list_wg_profiles},
    wireless::wifi_config::WifiConfig,
};

#[derive(Debug)]
pub struct NetworkActor {
    controller: Controller,
    scan_signal: Option<SignalStream<'static>>,
}

impl NetworkActor {
    #[instrument(err, skip(loaded, wifi_config))]
    pub async fn new(loaded: LoadedStore, wifi_config: WifiConfig) -> Result<Self, ManndError> {
        let mut controller = Controller::new(loaded, wifi_config).await?;
        controller.connect_wifi_adapter().await;
        Ok(Self {
            controller,
            scan_signal: None,
        })
    }

    pub async fn run(
        mut self,
        mut actions: mpsc::Receiver<NetworkAction>,
        states: mpsc::Sender<NetworkState>,
        mut shutdown: oneshot::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                // top to bottom priority
                biased;
                _ = &mut shutdown => break,
                action = actions.recv() => {
                    let Some(action) = action else { break; };
                    tokio::select! {
                        biased;
                        _ = &mut shutdown => break,
                        () = self.handle_action(action, &states) => {}
                    }
                }
                signal = next_scan_signal(&mut self.scan_signal) => {
                    if let Some(msg) = signal {
                        if self.is_scan_done(&msg) {
                            self.scan_signal = None;
                            tokio::select! {
                                biased;
                                _ = &mut shutdown => break,
                                () = self.handle_wifi_action(&WifiAction::GetNetworks, &states) => {}
                            }
                        }
                    } else {
                        self.scan_signal = None;
                        send_failed(&states, Process::WifiScan, "Wi-Fi scan signal stream closed").await;
                    }
                }
            }
        }

        self.controller.exit().await;
    }

    // Actions carry passphrases, so no argument may be recorded in the span.
    #[instrument(skip_all)]
    pub async fn handle_action(
        &mut self,
        action: NetworkAction,
        states: &mpsc::Sender<NetworkState>,
    ) {
        match action {
            NetworkAction::GetCapabilities => {
                // Retry adapter detection in case mannd started before iwd/wpa_supplicant.
                if self.controller.get_wifi_daemon_type().is_none() {
                    self.controller.connect_wifi_adapter().await;
                }
                let caps = Capability {
                    wifi_daemon: self.controller.get_wifi_daemon_type(),
                    networkd_active: self.controller.networkd_status().await,
                    wireguard: WireguardCapability {
                        installed: Command::new("wg")
                            .arg("--version")
                            .output()
                            .is_ok_and(|o| o.status.success()),
                    },
                };
                let _ = states.send(NetworkState::SetCapabilities(caps)).await;
            }
            NetworkAction::Wifi(wifi_action) => {
                self.handle_wifi_action(&wifi_action, states).await;
            }
            NetworkAction::Wireguard(wg_action) => {
                self.handle_wireguard_action(&wg_action, states).await;
            }
            NetworkAction::Wpa(wpa_action) => {
                self.handle_wpa_action(&wpa_action, states).await;
            }
        }
    }

    #[instrument(skip_all)]
    async fn handle_wifi_action(
        &mut self,
        action: &WifiAction,
        states: &mpsc::Sender<NetworkState>,
    ) {
        match action {
            WifiAction::Scan => {
                let _ = states.send(NetworkState::Started(Process::WifiScan)).await;
                match self.controller.scan().await {
                    Ok(stream) => self.scan_signal = Some(stream),
                    Err(e) => {
                        tracing::error!("[Wi-Fi]: Scan failed: {e}");
                        send_failed(states, Process::WifiScan, e).await;
                    }
                }
            }
            WifiAction::GetNetworks => match self.controller.get_networks().await {
                Ok(aps) => {
                    let _ = states.send(NetworkState::SetNetworks(aps)).await;
                }
                Err(e) => {
                    tracing::error!("[Wi-Fi]: Failed to get networks: {e}");
                    send_failed(states, Process::WifiScan, e).await;
                }
            },
            WifiAction::Connect(profile) => {
                let _ = states
                    .send(NetworkState::Started(Process::WifiConnect))
                    .await;
                match self.controller.connect_network(profile).await {
                    Ok(()) => {
                        info!("Connection to network was successful");
                        let _ = states
                            .send(NetworkState::Connected(profile.id.clone()))
                            .await;
                    }
                    Err(e) => {
                        tracing::error!(ssid = %profile.id.ssid, "[Wi-Fi]: Connection failed: {e}");
                        send_failed(states, Process::WifiConnect, e).await;
                    }
                }
            }
            WifiAction::ConnectKnown(id) => {
                let _ = states
                    .send(NetworkState::Started(Process::WifiConnect))
                    .await;
                match self.controller.connect_known(id).await {
                    Ok(()) => {
                        let _ = states.send(NetworkState::Connected(id.clone())).await;
                    }
                    Err(e) => {
                        tracing::warn!(ssid = %id.ssid, "[Wi-Fi]: Known connect failed: {e}");
                        send_failed(states, Process::WifiConnect, e).await;
                    }
                }
            }
            WifiAction::Disconnect => match self.controller.disconnect_network().await {
                Ok(()) => {
                    info!("[Wi-Fi]: Disconnected from active network");
                    let _ = states.send(NetworkState::Disconnected).await;
                }
                Err(e) => {
                    tracing::error!("[Wi-Fi]: Disconnect failed: {e}");
                    send_failed(states, Process::Generic, e).await;
                }
            },
            WifiAction::Forget(id) => match self.controller.remove_network(id).await {
                Ok(()) => {
                    info!("[Wi-Fi]: Network {} forgotten", id.ssid);
                    let _ = states.send(NetworkState::ForgotNetwork(id.clone())).await;
                }
                Err(e) => {
                    tracing::error!(ssid = %id.ssid, "[Wi-Fi]: Failed to forget network: {e}");
                    send_failed(states, Process::Generic, e).await;
                }
            },
        }
    }

    #[instrument(skip_all)]
    async fn handle_wireguard_action(
        &mut self,
        action: &WireguardAction,
        states: &mpsc::Sender<NetworkState>,
    ) {
        let op = match action {
            WireguardAction::GetInfo => Ok(()),
            WireguardAction::Connect(file) => self.controller.connect_wireguard_conf(file).await,
            WireguardAction::Disconnect => self.controller.disconnect_wireguard().await,
        };
        if let Err(e) = op {
            tracing::error!(?action, "[Wireguard]: Action failed: {e}");
            send_failed(states, Process::Generic, e).await;
        }

        match list_wg_profiles(Path::new(WG_DIR)) {
            Ok(names) => {
                let active = self.controller.is_wireguard_connected();
                let _ = states
                    .send(NetworkState::SetWireguardInfo { names, active })
                    .await;
            }
            Err(e) => {
                tracing::error!("[Wireguard]: Failed to list profiles: {e}");
                send_failed(states, Process::Generic, e).await;
            }
        }
    }

    #[instrument(skip_all)]
    async fn handle_wpa_action(&mut self, action: &WpaAction, states: &mpsc::Sender<NetworkState>) {
        if matches!(
            action,
            WpaAction::CreateInterface(_) | WpaAction::RemoveInterface(_)
        ) {
            self.scan_signal = None;
        }

        let res = match action {
            WpaAction::GetInterfaces => Ok(()),
            WpaAction::CreateInterface(ifname) => {
                self.controller.wpa_create_interface(ifname).await
            }
            WpaAction::RemoveInterface(ifname) => {
                self.controller.wpa_remove_interface(ifname).await
            }
        };
        if let Err(e) = res {
            tracing::error!(?action, "[WPA]: Action failed: {e}");
            send_failed(states, Process::Generic, e).await;
        }

        if self.controller.get_wifi_daemon_type() != Some(WifiDaemonType::Wpa) {
            if matches!(action, WpaAction::GetInterfaces) {
                send_failed(
                    states,
                    Process::Generic,
                    "WPA interface actions require wpa_supplicant",
                )
                .await;
            }
            return;
        }

        match self.controller.wpa_interfaces().await {
            Ok(interfaces) => {
                let _ = states
                    .send(NetworkState::SetWpaInterfaces(interfaces))
                    .await;
            }
            Err(e) => {
                tracing::error!("[WPA]: Failed to get interfaces: {e}");
                send_failed(states, Process::Generic, e).await;
            }
        }
    }

    fn is_scan_done(&self, msg: &Message) -> bool {
        match self.controller.get_wifi_daemon_type() {
            Some(WifiDaemonType::Iwd) => {
                let Ok((iface, changed, _)) =
                    msg.body()
                        .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                else {
                    return false;
                };
                iface == "net.connman.iwd.Station"
                    && changed
                        .get("Scanning")
                        .is_some_and(|v| v.downcast_ref::<bool>().ok() == Some(false))
            }
            Some(WifiDaemonType::Wpa) => msg
                .header()
                .member()
                .is_some_and(|m| m.as_str() == "ScanDone"),
            None => false,
        }
    }
}

async fn send_failed(states: &mpsc::Sender<NetworkState>, process: Process, reason: impl ToString) {
    let _ = states
        .send(NetworkState::Failed {
            process,
            reason: reason.to_string(),
        })
        .await;
}

async fn next_scan_signal(stream: &mut Option<SignalStream<'static>>) -> Option<Message> {
    match stream {
        Some(s) => s.next().await,
        None => pending().await,
    }
}
