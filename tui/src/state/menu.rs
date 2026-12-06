use mannd::controller::WifiDaemonType;

use crate::state::{UiCommand, View, vpn::VpnState, wifi::WifiState};

#[derive(Debug, PartialEq, Eq)]
pub enum MainMenuSelection {
    Wifi,
    Vpn,
    Exit,
}

impl MainMenuSelection {
    pub(crate) fn execute(&self, daemon: Option<&WifiDaemonType>) -> UiCommand {
        match self {
            Self::Wifi => daemon.map_or(UiCommand::None, |daemon| {
                UiCommand::ChangeView(View::Wifi(WifiState::new(daemon)))
            }),
            Self::Vpn => UiCommand::ChangeView(View::Vpn(VpnState::default())),
            Self::Exit => UiCommand::Exit,
        }
    }

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Wifi => "Wi-Fi",
            Self::Vpn => "VPN",
            Self::Exit => "Exit",
        }
    }
}
