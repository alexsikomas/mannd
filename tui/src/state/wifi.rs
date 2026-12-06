use mannd::{
    controller::WifiDaemonType,
    state::messages::{NetworkAction, WifiAction, WpaAction},
    store::{NetworkOptions, NetworkProfile, NetworkSummary, SecurityKind, WifiCredentials},
    wireless::common::NetworkFlags,
};

use crate::{
    keys::KeyAction,
    state::{
        AppContext, Cursor, PopupType, SelectableList, UiCommand,
        prompts::{InfoPrompt, PromptState, PskConnectionPrompt, WpaInterfacePrompt},
    },
};

#[derive(Debug)]
pub struct WifiState {
    pub focused_area: ConnectionFocus,
    pub actions: SelectableList<ConnectionAction>,
    pub network_cursor: Cursor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionAction {
    Scan,
    Connect,
    Disconnect,
    Interfaces,
    Forget,
}

impl ConnectionAction {
    const fn is_permanent(self) -> bool {
        matches!(self, Self::Scan | Self::Interfaces)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scan => "Scan",
            Self::Connect => "Connect",
            Self::Disconnect => "Disconnect",
            Self::Interfaces => "Interfaces",
            Self::Forget => "Forget",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConnectionFocus {
    Networks,
    Actions,
}

impl WifiState {
    pub fn new(daemon: &WifiDaemonType) -> Self {
        let mut actions = vec![ConnectionAction::Scan];
        if *daemon == WifiDaemonType::Wpa {
            actions.push(ConnectionAction::Interfaces);
        }

        Self {
            focused_area: ConnectionFocus::Actions,
            actions: SelectableList::new(actions),
            network_cursor: Cursor::default(),
        }
    }

    pub fn sync_networks(&mut self, networks: &[NetworkSummary]) {
        self.network_cursor.clamp(networks.len());
        self.refresh_available_actions(networks);
    }

    pub fn refresh_available_actions(&mut self, networks: &[NetworkSummary]) {
        self.actions.items.retain(|a| a.is_permanent());

        if let Some(ap) = networks.get(self.network_cursor.index) {
            let flags = ap.flags;
            if flags.contains(NetworkFlags::NEARBY)
                && !flags.contains(NetworkFlags::CONNECTED)
                && ap.id.security.is_supported()
            {
                self.actions.items.push(ConnectionAction::Connect);
            }
            if flags.contains(NetworkFlags::CONNECTED) {
                self.actions.items.push(ConnectionAction::Disconnect);
            }
            if flags.contains(NetworkFlags::KNOWN) {
                self.actions.items.push(ConnectionAction::Forget);
            }
        }

        self.actions.cursor.clamp(self.actions.items.len());
    }

    pub(crate) fn on_key(&mut self, key: &KeyAction, ctx: &AppContext) -> UiCommand {
        if matches!(key, KeyAction::Left | KeyAction::Right) {
            self.focused_area = match self.focused_area {
                ConnectionFocus::Actions => ConnectionFocus::Networks,
                ConnectionFocus::Networks => ConnectionFocus::Actions,
            };
            return UiCommand::None;
        }

        match self.focused_area {
            ConnectionFocus::Actions => {
                self.actions.on_key(key);
                if *key == KeyAction::Enter {
                    return self.activate_action(&ctx.net_ctx.networks);
                }
            }
            ConnectionFocus::Networks => match key {
                KeyAction::Down => {
                    self.network_cursor.next(ctx.net_ctx.networks.len());
                    self.refresh_available_actions(&ctx.net_ctx.networks);
                }
                KeyAction::Up => {
                    self.network_cursor.prev(ctx.net_ctx.networks.len());
                    self.refresh_available_actions(&ctx.net_ctx.networks);
                }
                _ => {}
            },
        }
        UiCommand::None
    }

    fn activate_action(&self, networks: &[NetworkSummary]) -> UiCommand {
        match self.actions.selected() {
            Some(ConnectionAction::Scan) => {
                UiCommand::Network(NetworkAction::Wifi(WifiAction::Scan))
            }
            Some(ConnectionAction::Disconnect) => {
                UiCommand::Network(NetworkAction::Wifi(WifiAction::Disconnect))
            }
            Some(ConnectionAction::Interfaces) => UiCommand::PushPromptAndSend(
                PromptState::WpaInterface(WpaInterfacePrompt::default()),
                NetworkAction::Wpa(WpaAction::GetInterfaces),
            ),
            Some(ConnectionAction::Forget) => networks
                .get(self.network_cursor.index)
                .filter(|n| n.flags.contains(NetworkFlags::KNOWN))
                .map_or(UiCommand::None, |n| {
                    UiCommand::Network(NetworkAction::Wifi(WifiAction::Forget(n.id.clone())))
                }),
            Some(ConnectionAction::Connect) => {
                let Some(network) = networks.get(self.network_cursor.index) else {
                    return UiCommand::None;
                };
                if network.flags.contains(NetworkFlags::KNOWN) {
                    return UiCommand::Network(NetworkAction::Wifi(WifiAction::ConnectKnown(
                        network.id.clone(),
                    )));
                }
                match network.id.security {
                    SecurityKind::Open | SecurityKind::Owe => {
                        let profile = NetworkProfile::new(
                            network.id.clone(),
                            WifiCredentials::None,
                            NetworkOptions::default(),
                        );
                        UiCommand::Network(NetworkAction::Wifi(WifiAction::Connect(profile)))
                    }
                    SecurityKind::Wpa2 | SecurityKind::Wpa3Sae | SecurityKind::Wpa3Transition => {
                        UiCommand::PushPrompt(PromptState::PskConnect(PskConnectionPrompt::new(
                            network.clone(),
                        )))
                    }
                    SecurityKind::Enterprise => {
                        UiCommand::PushPrompt(PromptState::Info(InfoPrompt::new(
                            "Enterprise (802.1X) networks are not supported yet".to_string(),
                            PopupType::Error,
                        )))
                    }
                    SecurityKind::Unsupported => {
                        UiCommand::PushPrompt(PromptState::Info(InfoPrompt::new(
                            "This network's security mode is not supported".to_string(),
                            PopupType::Error,
                        )))
                    }
                }
            }
            None => UiCommand::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mannd::store::NetworkId;

    fn nearby(security: SecurityKind) -> NetworkSummary {
        NetworkSummary {
            id: NetworkId::new("corp", security),
            flags: NetworkFlags::NEARBY,
            signal_dbm: Some(-60),
            seen_bssid: None,
            freq_mhz: None,
        }
    }

    #[test]
    fn connect_action_hidden_for_enterprise_and_unsupported_networks() {
        let mut wifi = WifiState::new(&WifiDaemonType::Iwd);

        for security in [SecurityKind::Enterprise, SecurityKind::Unsupported] {
            wifi.refresh_available_actions(&[nearby(security)]);
            assert!(!wifi.actions.items.contains(&ConnectionAction::Connect));
        }

        for security in [
            SecurityKind::Open,
            SecurityKind::Wpa2,
            SecurityKind::Wpa3Sae,
        ] {
            wifi.refresh_available_actions(&[nearby(security)]);
            assert!(wifi.actions.items.contains(&ConnectionAction::Connect));
        }
    }
}
