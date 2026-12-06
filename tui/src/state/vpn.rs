use std::path::PathBuf;

use mannd::{
    state::messages::{NetworkAction, WireguardAction},
    wireguard::WG_DIR,
};

use crate::{
    app::WireguardContext,
    keys::KeyAction,
    state::{AppContext, Cursor, UiCommand},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpnFocus {
    Disconnect,
    Files,
}

#[derive(Debug)]
pub struct VpnState {
    pub focus: VpnFocus,
    pub file_cursor: Cursor,
}

impl Default for VpnState {
    fn default() -> Self {
        Self {
            focus: VpnFocus::Files,
            file_cursor: Cursor::default(),
        }
    }
}

impl VpnState {
    pub fn sync(&mut self, wg: &WireguardContext) {
        self.file_cursor.clamp(wg.names.len());
        if wg.names.is_empty() && wg.active {
            self.focus = VpnFocus::Disconnect;
        }
    }

    pub(crate) fn on_key(&mut self, key: &KeyAction, ctx: &AppContext) -> UiCommand {
        let wg = &ctx.net_ctx.wg_ctx;
        let len = wg.names.len();
        let cols = ctx.vpn_cols.max(1);

        match key {
            KeyAction::Enter => match self.focus {
                VpnFocus::Disconnect if wg.active => {
                    return UiCommand::Network(NetworkAction::Wireguard(
                        WireguardAction::Disconnect,
                    ));
                }
                VpnFocus::Files => {
                    if let Some(name) = wg.names.get(self.file_cursor.index) {
                        let path = PathBuf::from(WG_DIR).join(name);
                        return UiCommand::Network(NetworkAction::Wireguard(
                            WireguardAction::Connect(path),
                        ));
                    }
                }
                VpnFocus::Disconnect => {}
            },
            KeyAction::Left if self.focus == VpnFocus::Files => {
                self.file_cursor.backward_clamped(1);
            }
            KeyAction::Right if self.focus == VpnFocus::Files => {
                self.file_cursor.forward_clamped(1, len);
            }
            KeyAction::Down => match self.focus {
                VpnFocus::Disconnect if len > 0 => self.focus = VpnFocus::Files,
                VpnFocus::Files => self.file_cursor.forward_clamped(cols, len),
                VpnFocus::Disconnect => {}
            },
            KeyAction::Up if self.focus == VpnFocus::Files => {
                if self.file_cursor.index < cols {
                    self.focus = VpnFocus::Disconnect;
                } else {
                    self.file_cursor.backward_clamped(cols);
                }
            }
            _ => {}
        }
        UiCommand::None
    }
}
