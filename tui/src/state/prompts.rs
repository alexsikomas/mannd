use mannd::{
    state::messages::{NetworkAction, WifiAction, WpaAction},
    store::{
        NetworkOptions, NetworkProfile, NetworkSummary, Secret, SecurityKind, WifiCredentials,
    },
    wireless::wpa_supplicant::WpaInterface,
};

use crate::{
    keys::KeyAction,
    state::{AppContext, Cursor, TextInput, UiCommand},
};

#[derive(Debug)]
pub enum PromptState {
    PskConnect(PskConnectionPrompt),
    WpaInterface(WpaInterfacePrompt),
    Info(InfoPrompt),
}

impl PromptState {
    pub(crate) fn on_key(&mut self, key: &KeyAction, ctx: &AppContext) -> UiCommand {
        match self {
            Self::PskConnect(prompt) => prompt.on_key(key),
            Self::Info(prompt) => prompt.on_key(key),
            Self::WpaInterface(prompt) => prompt.on_key(key, ctx),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PskField {
    Password,
    Show,
    Back,
    Connect,
}

#[derive(Debug)]
pub struct PskConnectionPrompt {
    pub network: NetworkSummary,
    pub password: TextInput,
    pub show_password: bool,
    pub focus: PskField,
}

impl PskConnectionPrompt {
    pub fn new(network: NetworkSummary) -> Self {
        Self {
            network,
            password: TextInput::default(),
            show_password: false,
            focus: PskField::Password,
        }
    }

    fn build_profile(&self) -> NetworkProfile {
        let credentials = Self::credentials_for(self.network.id.security, &self.password.value);
        NetworkProfile::new(
            self.network.id.clone(),
            credentials,
            NetworkOptions::default(),
        )
    }

    // A 64-character hex string is a raw PSK, anything else is a passphrase.
    fn credentials_for(security: SecurityKind, password: &str) -> WifiCredentials {
        match security {
            SecurityKind::Open | SecurityKind::Owe => WifiCredentials::None,
            SecurityKind::Wpa2
                if password.len() == 64
                    && password.as_bytes().iter().all(u8::is_ascii_hexdigit) =>
            {
                WifiCredentials::PskHex(Secret::new(password))
            }
            _ => WifiCredentials::Passphrase(Secret::new(password)),
        }
    }

    fn on_key(&mut self, key: &KeyAction) -> UiCommand {
        match key {
            KeyAction::Up | KeyAction::Down => {
                self.focus = match self.focus {
                    PskField::Password | PskField::Show => PskField::Connect,
                    PskField::Back | PskField::Connect => PskField::Password,
                };
            }
            KeyAction::Left | KeyAction::Right => {
                self.focus = match self.focus {
                    PskField::Password => PskField::Show,
                    PskField::Show => PskField::Password,
                    PskField::Back => PskField::Connect,
                    PskField::Connect => PskField::Back,
                };
            }
            KeyAction::Enter => match self.focus {
                PskField::Connect => {
                    return UiCommand::Network(NetworkAction::Wifi(WifiAction::Connect(
                        self.build_profile(),
                    )));
                }
                PskField::Back => return UiCommand::PopPrompt,
                PskField::Show => self.show_password = !self.show_password,
                PskField::Password => {}
            },
            _ if self.focus == PskField::Password => {
                self.password.handle_key(key);
            }
            _ => {}
        }
        UiCommand::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupType {
    General,
    Error,
}

#[derive(Debug)]
pub struct InfoPrompt {
    pub reason: String,
    pub kind: PopupType,
}

impl InfoPrompt {
    pub const fn new(reason: String, kind: PopupType) -> Self {
        Self { reason, kind }
    }

    fn on_key(&self, key: &KeyAction) -> UiCommand {
        match key {
            KeyAction::Enter | KeyAction::Backspace => UiCommand::PopPrompt,
            _ => UiCommand::None,
        }
    }
}

#[derive(Debug, Default)]
pub struct WpaInterfacePrompt {
    pub interface_cursor: Cursor,
    pub pending_remove: Option<String>,
}

impl WpaInterfacePrompt {
    pub fn partitioned_indices(ifaces: &[WpaInterface]) -> (Vec<usize>, Vec<usize>) {
        let mut unmanaged = Vec::new();
        let mut managed = Vec::new();
        for (idx, iface) in ifaces.iter().enumerate() {
            if iface.is_managed() {
                managed.push(idx);
            } else {
                unmanaged.push(idx);
            }
        }
        (unmanaged, managed)
    }

    fn on_key(&mut self, key: &KeyAction, ctx: &AppContext) -> UiCommand {
        let Some(ifaces) = &ctx.net_ctx.wpa_interfaces else {
            return UiCommand::None;
        };

        let (mut ordered, managed) = Self::partitioned_indices(ifaces);
        ordered.extend(managed);

        if ordered.is_empty() {
            self.interface_cursor.index = 0;
            self.pending_remove = None;
            return UiCommand::None;
        }
        self.interface_cursor.clamp(ordered.len());

        match key {
            KeyAction::Enter => {
                let Some(selected) = ordered
                    .get(self.interface_cursor.index)
                    .and_then(|&idx| ifaces.get(idx))
                else {
                    return UiCommand::None;
                };
                match selected {
                    WpaInterface::Unmanaged(iface) => {
                        self.pending_remove = None;
                        UiCommand::Network(NetworkAction::Wpa(WpaAction::CreateInterface(
                            iface.clone(),
                        )))
                    }
                    WpaInterface::Managed(_) => {
                        let name = selected.name().to_string();
                        if self.pending_remove.as_deref() == Some(name.as_str()) {
                            self.pending_remove = None;
                            UiCommand::Network(NetworkAction::Wpa(WpaAction::RemoveInterface(name)))
                        } else {
                            self.pending_remove = Some(name);
                            UiCommand::None
                        }
                    }
                }
            }
            KeyAction::Up => {
                self.pending_remove = None;
                self.interface_cursor.prev(ordered.len());
                UiCommand::None
            }
            KeyAction::Down => {
                self.pending_remove = None;
                self.interface_cursor.next(ordered.len());
                UiCommand::None
            }
            _ => UiCommand::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_credentials_from_security_and_password() {
        assert!(matches!(
            PskConnectionPrompt::credentials_for(SecurityKind::Open, "ignored"),
            WifiCredentials::None
        ));
        assert!(matches!(
            PskConnectionPrompt::credentials_for(SecurityKind::Wpa2, "short-pass"),
            WifiCredentials::Passphrase(_)
        ));
        assert!(matches!(
            PskConnectionPrompt::credentials_for(SecurityKind::Wpa2, &"a".repeat(64)),
            WifiCredentials::PskHex(_)
        ));
        assert!(matches!(
            PskConnectionPrompt::credentials_for(SecurityKind::Wpa3Sae, &"a".repeat(64)),
            WifiCredentials::Passphrase(_)
        ));
    }
}
