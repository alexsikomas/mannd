pub mod menu;
pub mod prompts;
pub mod vpn;
pub mod wifi;

use crossterm::event::Event;
use mannd::controller::WifiDaemonType;
use mannd::state::messages::{Capability, NetworkAction, WifiAction, WireguardAction};

use crate::app::NetworkContext;
use crate::keys::{KeyAction, Keymap};
pub use crate::state::menu::MainMenuSelection;
pub use crate::state::prompts::{PopupType, PromptState};
pub use crate::state::vpn::VpnState;
pub use crate::state::wifi::WifiState;

#[derive(Debug)]
pub enum EventOutcome {
    Ignored,
    Redraw,
    Network(NetworkAction),
    Exit,
}

#[derive(Debug)]
pub(crate) enum UiCommand {
    None,
    Exit,
    Back,
    ChangeView(View),
    Network(NetworkAction),
    PushPrompt(PromptState),
    PushPromptAndSend(PromptState, NetworkAction),
    PopPrompt,
}

pub struct AppContext<'a> {
    pub net_ctx: &'a NetworkContext,
    pub wifi_daemon: &'a Option<WifiDaemonType>,
    pub vpn_cols: usize,
}

pub struct UiState {
    pub should_block: bool,
    pub current_view: View,
    pub prompt_stack: Vec<PromptState>,
    pub vpn_cols: usize,
    keymap: Keymap,
}

impl UiState {
    pub fn new(caps: &Capability, keymap: Keymap) -> Self {
        Self {
            should_block: false,
            current_view: View::main_menu(caps),
            prompt_stack: Vec::new(),
            vpn_cols: 0,
            keymap,
        }
    }

    pub fn handle_event(
        &mut self,
        event: Event,
        ctx: &AppContext,
        caps: &Capability,
    ) -> EventOutcome {
        if matches!(event, Event::Resize(_, _)) {
            return EventOutcome::Redraw;
        }
        if self.should_block {
            return EventOutcome::Ignored;
        }

        let key_action = match event {
            Event::Paste(s) => KeyAction::Paste(s),
            Event::Key(key) => self.keymap.resolve(key),
            _ => return EventOutcome::Ignored,
        };
        if key_action == KeyAction::None {
            return EventOutcome::Ignored;
        }

        // Active modals consume all input so keys never fall through to the underlying view.
        let cmd = if let Some(prompt) = self.prompt_stack.last_mut() {
            if key_action == KeyAction::Escape {
                UiCommand::PopPrompt
            } else {
                prompt.on_key(&key_action, ctx)
            }
        } else {
            self.current_view.on_key(&key_action, ctx)
        };

        self.apply_command(cmd, caps)
    }

    pub(crate) fn push_prompt(&mut self, prompt: PromptState) {
        if matches!(&prompt, PromptState::Info(info) if info.kind == PopupType::Error) {
            self.remove_general_prompts();
        }
        self.prompt_stack.push(prompt);
    }

    pub(crate) fn clear_prompts(&mut self) {
        self.prompt_stack.clear();
    }

    pub(crate) fn remove_general_prompts(&mut self) {
        self.prompt_stack.retain(|prompt| match prompt {
            PromptState::Info(info) => info.kind != PopupType::General,
            _ => true,
        });
    }

    fn apply_command(&mut self, cmd: UiCommand, caps: &Capability) -> EventOutcome {
        match cmd {
            UiCommand::None => EventOutcome::Redraw,
            UiCommand::Exit => EventOutcome::Exit,
            UiCommand::Back => {
                self.current_view = View::main_menu(caps);
                EventOutcome::Redraw
            }
            UiCommand::ChangeView(view) => {
                self.current_view = view;
                match self.current_view {
                    View::Wifi(_) => {
                        EventOutcome::Network(NetworkAction::Wifi(WifiAction::GetNetworks))
                    }
                    View::Vpn(_) => {
                        EventOutcome::Network(NetworkAction::Wireguard(WireguardAction::GetInfo))
                    }
                    View::MainMenu(_) => EventOutcome::Redraw,
                }
            }
            UiCommand::Network(action) => EventOutcome::Network(action),
            UiCommand::PushPrompt(prompt) => {
                self.push_prompt(prompt);
                EventOutcome::Redraw
            }
            UiCommand::PushPromptAndSend(prompt, action) => {
                self.push_prompt(prompt);
                EventOutcome::Network(action)
            }
            UiCommand::PopPrompt => {
                self.prompt_stack.pop();
                EventOutcome::Redraw
            }
        }
    }
}

#[derive(Debug)]
pub enum View {
    MainMenu(SelectableList<MainMenuSelection>),
    Wifi(WifiState),
    Vpn(VpnState),
}

impl View {
    pub fn main_menu(caps: &Capability) -> Self {
        let mut items = Vec::new();
        if caps.wifi_daemon.is_some() {
            items.push(MainMenuSelection::Wifi);
        }
        if caps.wireguard.installed {
            items.push(MainMenuSelection::Vpn);
        }
        items.push(MainMenuSelection::Exit);
        Self::MainMenu(SelectableList::new(items))
    }

    fn on_key(&mut self, key: &KeyAction, ctx: &AppContext) -> UiCommand {
        if *key == KeyAction::Escape {
            return match self {
                Self::MainMenu(_) => UiCommand::Exit,
                Self::Wifi(_) | Self::Vpn(_) => UiCommand::Back,
            };
        }

        match self {
            Self::MainMenu(list) => {
                if !list.on_key(key)
                    && *key == KeyAction::Enter
                    && let Some(selection) = list.selected()
                {
                    return selection.execute(ctx.wifi_daemon.as_ref());
                }
                UiCommand::None
            }
            Self::Wifi(state) => state.on_key(key, ctx),
            Self::Vpn(state) => state.on_key(key, ctx),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectableList<T> {
    pub items: Vec<T>,
    pub cursor: Cursor,
}

impl<T> SelectableList<T> {
    pub fn new(items: Vec<T>) -> Self {
        Self {
            items,
            cursor: Cursor::default(),
        }
    }

    pub fn selected(&self) -> Option<&T> {
        self.items.get(self.cursor.index)
    }

    pub fn on_key(&mut self, key: &KeyAction) -> bool {
        match key {
            KeyAction::Up => {
                self.cursor.prev(self.items.len());
                true
            }
            KeyAction::Down => {
                self.cursor.next(self.items.len());
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub index: usize,
}

impl Cursor {
    pub fn clamp(&mut self, len: usize) {
        if len == 0 {
            self.index = 0;
        } else if self.index >= len {
            self.index = len - 1;
        }
    }

    pub fn next(&mut self, len: usize) {
        if len > 0 {
            self.index = (self.index + 1) % len;
        }
    }

    pub fn prev(&mut self, len: usize) {
        if len > 0 {
            self.index = self.index.checked_sub(1).unwrap_or(len - 1);
        }
    }

    pub fn forward_clamped(&mut self, step: usize, len: usize) {
        if len > 0 {
            self.index = self.index.saturating_add(step).min(len - 1);
        }
    }

    pub fn backward_clamped(&mut self, step: usize) {
        self.index = self.index.saturating_sub(step);
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TextInput {
    pub value: String,
}

impl TextInput {
    pub fn handle_key(&mut self, key: &KeyAction) -> bool {
        match key {
            KeyAction::Char(c) => {
                self.value.push(*c);
                true
            }
            KeyAction::Paste(s) => {
                self.value.push_str(s);
                true
            }
            KeyAction::Backspace => {
                self.value.pop();
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::prompts::InfoPrompt;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn active_modal_blocks_keys_from_reaching_underlying_view() {
        let caps = Capability::default();
        let mut ui = UiState::new(&caps, Keymap::default());
        ui.push_prompt(PromptState::Info(InfoPrompt::new(
            "notice".into(),
            PopupType::General,
        )));

        let net_ctx = NetworkContext::default();
        let ctx = AppContext {
            net_ctx: &net_ctx,
            wifi_daemon: &caps.wifi_daemon,
            vpn_cols: 0,
        };

        // Unhandled key inside InfoPrompt must not move MainMenu or exit.
        let outcome = ui.handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            &ctx,
            &caps,
        );
        assert!(matches!(outcome, EventOutcome::Redraw));
        assert_eq!(ui.prompt_stack.len(), 1);
    }
}
