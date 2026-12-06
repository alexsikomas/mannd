use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, EventStream};
use futures::{SinkExt, StreamExt};
use mannd::{
    error::ManndError,
    state::messages::{Capability, NetworkAction, NetworkState, Process},
    store::NetworkSummary,
    wireless::{common::NetworkFlags, wpa_supplicant::WpaInterface},
};
use postcard::{from_bytes, to_allocvec};
use ratatui::{DefaultTerminal, layout::Rect};
use tokio::net::UnixStream;
use tokio_util::{
    bytes::Bytes,
    codec::{Framed, LengthDelimitedCodec},
};
use tracing::instrument;

use crate::{
    components::{layout::get_inner_area, wireguard_ui::VpnMenu},
    keys::Keymap,
    state::{AppContext, EventOutcome, PopupType, PromptState, UiState, View, prompts::InfoPrompt},
    ui::UiContext,
};

pub type Backend = Framed<UnixStream, LengthDelimitedCodec>;

pub struct App {
    backend: Backend,
    caps: Capability,
    keymap: Option<Keymap>,
}

pub struct AppState {
    should_quit: bool,
    redraw: bool,
    caps: Capability,
    net_ctx: NetworkContext,
}

impl AppState {
    fn new(caps: Capability) -> Self {
        Self {
            should_quit: false,
            redraw: true,
            caps,
            net_ctx: NetworkContext::default(),
        }
    }
}

impl App {
    pub const fn new(backend: Backend, caps: Capability, keymap: Keymap) -> Self {
        Self {
            backend,
            caps,
            keymap: Some(keymap),
        }
    }

    #[instrument(err, skip(self))]
    pub async fn run(&mut self) -> Result<(), ManndError> {
        let mut terminal = ratatui::init();
        let res = self.event_loop(&mut terminal).await;

        let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
        ratatui::restore();
        res
    }

    async fn event_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<(), ManndError> {
        crossterm::execute!(std::io::stdout(), EnableBracketedPaste)?;

        let mut state = AppState::new(self.caps.clone());
        let keymap = self.keymap.take().unwrap_or_default();
        let mut ui = UiState::new(&self.caps, keymap);
        let mut events = EventStream::new();

        while !state.should_quit {
            if state.redraw {
                if let View::Vpn(_) = &ui.current_view {
                    let terminal_area = Rect::from(terminal.size()?);
                    let inner_area = get_inner_area(terminal_area);
                    ui.vpn_cols = VpnMenu::build_layout_no_render(inner_area).cols;
                }
                let context = AppContext {
                    net_ctx: &state.net_ctx,
                    wifi_daemon: &state.caps.wifi_daemon,
                    vpn_cols: ui.vpn_cols,
                };
                let _ = terminal.draw(|f| UiContext::render(f, &ui, &context));
                state.redraw = false;
            }

            tokio::select! {
                frame = self.backend.next() => {
                    let Some(Ok(frame)) = frame else {
                        return Err(lost_connection());
                    };
                    let msg = from_bytes::<NetworkState>(&frame)?;
                    handle_state_update(&mut state, &mut ui, msg);
                    state.redraw = true;
                }
                Some(Ok(event)) = events.next() => {
                    let context = AppContext {
                        net_ctx: &state.net_ctx,
                        wifi_daemon: &state.caps.wifi_daemon,
                        vpn_cols: ui.vpn_cols,
                    };
                    match ui.handle_event(event, &context, &state.caps) {
                        EventOutcome::Ignored => {}
                        EventOutcome::Redraw => state.redraw = true,
                        EventOutcome::Exit => state.should_quit = true,
                        EventOutcome::Network(action) => {
                            state.redraw = true;
                            send_action(&mut self.backend, &action).await?;
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

async fn send_action(backend: &mut Backend, action: &NetworkAction) -> Result<(), ManndError> {
    let bytes = to_allocvec(action)?;
    backend
        .send(Bytes::from(bytes))
        .await
        .map_err(|_| lost_connection())
}

fn lost_connection() -> ManndError {
    ManndError::ConnectionFailed("Lost connection to the mannd daemon".into())
}

fn handle_state_update(state: &mut AppState, ui: &mut UiState, msg: NetworkState) {
    match msg {
        NetworkState::SetNetworks(aps) => {
            state.net_ctx.networks = aps;
            sync_wifi_view(state, ui);
            ui.remove_general_prompts();
        }
        NetworkState::SetWireguardInfo { names, active } => {
            state.net_ctx.wg_ctx = WireguardContext { names, active };
            if let View::Vpn(vpn_state) = &mut ui.current_view {
                vpn_state.sync(&state.net_ctx.wg_ctx);
            }
        }
        NetworkState::SetWpaInterfaces(ifaces) => {
            state.net_ctx.wpa_interfaces = Some(ifaces);
        }
        NetworkState::Started(Process::WifiConnect) => {
            ui.should_block = true;
            ui.push_prompt(PromptState::Info(InfoPrompt::new(
                "Connecting...".to_string(),
                PopupType::General,
            )));
        }
        NetworkState::Started(Process::WifiScan) => {
            ui.push_prompt(PromptState::Info(InfoPrompt::new(
                "Scanning...".to_string(),
                PopupType::General,
            )));
        }
        NetworkState::Connected(id) => {
            ui.should_block = false;
            for net in &mut state.net_ctx.networks {
                net.flags.remove(NetworkFlags::CONNECTED);
            }
            // A profile may pin a BSSID that the scanned row does not carry.
            let found =
                state
                    .net_ctx
                    .networks
                    .iter()
                    .position(|net| net.id == id)
                    .or_else(|| {
                        state.net_ctx.networks.iter().position(|net| {
                            net.id.ssid == id.ssid && net.id.security == id.security
                        })
                    });
            if let Some(found) = found {
                let mut net = state.net_ctx.networks.remove(found);
                net.flags |= NetworkFlags::CONNECTED | NetworkFlags::KNOWN;
                state.net_ctx.networks.insert(0, net);
            }
            sync_wifi_view(state, ui);
            ui.clear_prompts();
        }
        NetworkState::Disconnected => {
            if let Some(found) = state
                .net_ctx
                .networks
                .iter_mut()
                .find(|net| net.flags.contains(NetworkFlags::CONNECTED))
            {
                found.flags &= !NetworkFlags::CONNECTED;
            }
            sync_wifi_view(state, ui);
            ui.clear_prompts();
        }
        NetworkState::ForgotNetwork(id) => {
            if let Some(found) = state.net_ctx.networks.iter().position(|net| net.id == id) {
                if state.net_ctx.networks[found]
                    .flags
                    .contains(NetworkFlags::NEARBY)
                {
                    state.net_ctx.networks[found].flags &=
                        !(NetworkFlags::CONNECTED | NetworkFlags::KNOWN);
                } else {
                    state.net_ctx.networks.remove(found);
                }
            }
            sync_wifi_view(state, ui);
            ui.clear_prompts();
        }
        NetworkState::Failed { process, reason } => {
            if !matches!(process, Process::WifiScan) {
                ui.should_block = false;
            }
            ui.push_prompt(PromptState::Info(InfoPrompt::new(reason, PopupType::Error)));
        }
        NetworkState::SetCapabilities(_)
        | NetworkState::Busy
        | NetworkState::Started(Process::Generic) => {}
    }
}

fn sync_wifi_view(state: &AppState, ui: &mut UiState) {
    if let View::Wifi(wifi_state) = &mut ui.current_view {
        wifi_state.sync_networks(&state.net_ctx.networks);
    }
}

#[derive(Default)]
pub struct NetworkContext {
    pub networks: Vec<NetworkSummary>,
    pub wpa_interfaces: Option<Vec<WpaInterface>>,
    pub wg_ctx: WireguardContext,
}

#[derive(Default)]
pub struct WireguardContext {
    pub names: Vec<String>,
    pub active: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use mannd::store::{NetworkId, SecurityKind};

    fn summary(ssid: &str, security: SecurityKind, flags: NetworkFlags) -> NetworkSummary {
        NetworkSummary {
            id: NetworkId::new(ssid, security),
            flags,
            signal_dbm: Some(-50),
            seen_bssid: Some("00:11:22:33:44:55".to_string()),
            freq_mhz: Some(5180),
        }
    }

    #[test]
    fn connected_success_matches_scanned_row_by_network_id() {
        let mut state = AppState::new(Capability::default());
        let mut ui = UiState::new(&Capability::default(), Keymap::default());
        ui.should_block = true;
        state.net_ctx.networks = vec![
            summary(
                "old-net",
                SecurityKind::Wpa2,
                NetworkFlags::CONNECTED | NetworkFlags::KNOWN | NetworkFlags::NEARBY,
            ),
            summary("target-net", SecurityKind::Wpa2, NetworkFlags::NEARBY),
        ];

        let target_id = NetworkId::new("target-net", SecurityKind::Wpa2);
        handle_state_update(
            &mut state,
            &mut ui,
            NetworkState::Connected(target_id.clone()),
        );

        assert!(!ui.should_block);
        assert_eq!(state.net_ctx.networks[0].id, target_id);
        assert!(
            state.net_ctx.networks[0]
                .flags
                .contains(NetworkFlags::CONNECTED | NetworkFlags::KNOWN)
        );
        assert!(
            !state.net_ctx.networks[1]
                .flags
                .contains(NetworkFlags::CONNECTED)
        );
    }

    #[test]
    fn forgot_network_clears_flags_when_nearby_and_removes_when_out_of_range() {
        let mut state = AppState::new(Capability::default());
        let mut ui = UiState::new(&Capability::default(), Keymap::default());
        state.net_ctx.networks = vec![
            summary(
                "nearby-known",
                SecurityKind::Wpa2,
                NetworkFlags::KNOWN | NetworkFlags::NEARBY,
            ),
            summary("away-known", SecurityKind::Wpa2, NetworkFlags::KNOWN),
        ];

        handle_state_update(
            &mut state,
            &mut ui,
            NetworkState::ForgotNetwork(NetworkId::new("nearby-known", SecurityKind::Wpa2)),
        );
        assert_eq!(state.net_ctx.networks.len(), 2);
        assert!(
            !state.net_ctx.networks[0]
                .flags
                .contains(NetworkFlags::KNOWN)
        );

        handle_state_update(
            &mut state,
            &mut ui,
            NetworkState::ForgotNetwork(NetworkId::new("away-known", SecurityKind::Wpa2)),
        );
        assert_eq!(state.net_ctx.networks.len(), 1);
        assert_eq!(state.net_ctx.networks[0].id.ssid, "nearby-known");
    }

    #[test]
    fn connected_success_falls_back_to_ssid_when_profile_pins_a_bssid() {
        let mut state = AppState::new(Capability::default());
        let mut ui = UiState::new(&Capability::default(), Keymap::default());
        ui.should_block = true;
        state.net_ctx.networks = vec![summary("home", SecurityKind::Wpa2, NetworkFlags::NEARBY)];

        let pinned = NetworkId::new("home", SecurityKind::Wpa2)
            .with_pinned_bssid(Some("00:11:22:33:44:55".to_string()));
        handle_state_update(&mut state, &mut ui, NetworkState::Connected(pinned));

        assert_eq!(state.net_ctx.networks.len(), 1);
        assert!(
            state.net_ctx.networks[0]
                .flags
                .contains(NetworkFlags::CONNECTED | NetworkFlags::KNOWN)
        );
    }
}
