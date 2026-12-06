use mannd::{
    config::{ThemeConfig, ThemePalette},
    error::ManndError,
};
use ratatui::{
    Frame,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, BorderType, Borders},
};

use crate::{
    app::NetworkContext,
    components::{
        main_menu, password_prompt, popup_prompt, wifi_menu, wireguard_ui, wpa_interface_ui,
    },
    state::{PromptState, UiState, View},
};

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub background: Color,
    pub foreground: Color,
    pub muted: Color,
    pub error: Color,
    pub warning: Color,
    pub success: Color,
    pub info: Color,
    pub primary: Color,
    pub secondary: Color,
    pub tertiary: Color,
    pub accent: Color,
}

impl Theme {
    pub fn from_config(config: &ThemeConfig) -> Result<Self, ManndError> {
        let palette = config
            .palettes
            .get(config.selected.as_str())
            .ok_or_else(|| ManndError::SectionNotFound(config.selected.clone()))?;
        Self::try_from(palette)
    }
}

impl TryFrom<&ThemePalette> for Theme {
    type Error = ManndError;

    fn try_from(value: &ThemePalette) -> Result<Self, Self::Error> {
        Ok(Self {
            background: parse_hex_color(&value.background)?,
            foreground: parse_hex_color(&value.foreground)?,
            muted: parse_hex_color(&value.muted)?,
            error: parse_hex_color(&value.error)?,
            warning: parse_hex_color(&value.warning)?,
            success: parse_hex_color(&value.success)?,
            info: parse_hex_color(&value.info)?,
            primary: parse_hex_color(&value.primary)?,
            secondary: parse_hex_color(&value.secondary)?,
            tertiary: parse_hex_color(&value.tertiary)?,
            accent: parse_hex_color(&value.accent)?,
        })
    }
}

fn parse_hex_color(value: &str) -> Result<Color, ManndError> {
    let invalid =
        || ManndError::InvalidPropertyFormat(format!("expected #RRGGBB hex colour, got: {value}"));
    let bytes = value.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !value.is_ascii() {
        return Err(invalid());
    }
    let r = u8::from_str_radix(&value[1..3], 16).map_err(|_| invalid())?;
    let g = u8::from_str_radix(&value[3..5], 16).map_err(|_| invalid())?;
    let b = u8::from_str_radix(&value[5..7], 16).map_err(|_| invalid())?;
    Ok(Color::Rgb(r, g, b))
}

pub fn render(
    frame: &mut Frame<'_>,
    state: &UiState,
    net_ctx: &NetworkContext,
    theme: &Theme,
) -> Option<usize> {
    let outer_area = frame.area();
    let title_block = Block::new()
        .border_type(BorderType::Rounded)
        .borders(Borders::all())
        .style(Style::new().fg(theme.foreground).bg(theme.background))
        .title(
            Line::from(" mannd ")
                .style(Style::new().fg(theme.primary).add_modifier(Modifier::BOLD))
                .centered(),
        );

    let inner_area = title_block.inner(outer_area);
    frame.render_widget(title_block, outer_area);
    frame.render_widget(
        Block::new().style(Style::new().fg(theme.background).bg(theme.background)),
        inner_area,
    );

    let buf = frame.buffer_mut();
    let vpn_cols = match &state.current_view {
        View::MainMenu(list) => {
            main_menu::render(list, inner_area, buf, theme);
            None
        }
        View::Wifi(wifi_state) => {
            wifi_menu::render(&net_ctx.networks, wifi_state, inner_area, buf, theme);
            None
        }
        View::Vpn(vpn_state) => Some(wireguard_ui::render(
            vpn_state,
            &net_ctx.wg_ctx.names,
            net_ctx.wg_ctx.active,
            inner_area,
            buf,
            theme,
        )),
    };

    for prompt in &state.prompt_stack {
        match prompt {
            PromptState::Info(info) => popup_prompt::render(info, inner_area, buf, theme),
            PromptState::WpaInterface(wpa) => {
                if let Some(ifaces) = &net_ctx.wpa_interfaces {
                    wpa_interface_ui::render(wpa, ifaces, inner_area, buf, theme);
                }
            }
            PromptState::PskConnect(psk) => password_prompt::render(psk, inner_area, buf, theme),
        }
    }

    vpn_cols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_parser_handles_valid_and_non_ascii_inputs() {
        assert_eq!(
            parse_hex_color("#282828").unwrap(),
            Color::Rgb(0x28, 0x28, 0x28)
        );
        assert_eq!(
            parse_hex_color("#fabd2f").unwrap(),
            Color::Rgb(0xfa, 0xbd, 0x2f)
        );
        for bad in ["", "#12345", "1234567", "#zzzzzz", "#ééé"] {
            assert!(
                matches!(
                    parse_hex_color(bad),
                    Err(ManndError::InvalidPropertyFormat(_))
                ),
                "{bad:?}"
            );
        }
    }
}
