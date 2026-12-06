use mannd::{
    store::{NetworkSummary, SecurityKind},
    wireless::common::NetworkFlags,
};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{List, ListDirection, ListItem, ListState, StatefulWidget, Widget},
};

use crate::{
    components::layout::{render_centered_list, rounded_block},
    state::{
        WifiState,
        wifi::{ConnectionAction, ConnectionFocus},
    },
    ui::Theme,
};

pub fn render(
    networks: &[NetworkSummary],
    state: &WifiState,
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
) {
    let networks_focused = state.focused_area == ConnectionFocus::Networks;
    let (actions_title_style, networks_title_style) = if networks_focused {
        (
            Style::new().fg(theme.accent),
            Style::new().fg(theme.accent).bold(),
        )
    } else {
        (
            Style::new().fg(theme.accent).bold(),
            Style::new().fg(theme.accent),
        )
    };

    let main_chunks =
        Layout::horizontal([Constraint::Percentage(70), Constraint::Percentage(30)]).split(area);

    let network_block = rounded_block(
        " Network Status ",
        Style::new().fg(if networks_focused {
            theme.primary
        } else {
            theme.muted
        }),
        networks_title_style,
    );

    let items: Vec<ListItem<'_>> = networks
        .iter()
        .map(|network| {
            let style = network_style(network, networks_focused, theme);
            let spans = vec![
                Span::styled(network.id.ssid.as_str(), style),
                security_span(network.id.security, style),
            ];
            ListItem::new(Line::from(spans))
        })
        .collect();

    let network_list = List::new(items)
        .block(network_block)
        .direction(ListDirection::TopToBottom)
        .scroll_padding(1)
        .highlight_symbol("> ")
        .highlight_style(Style::new().fg(theme.accent).bold());

    let mut list_state = ListState::default();
    list_state.select((!networks.is_empty()).then_some(state.network_cursor.index));
    StatefulWidget::render(network_list, main_chunks[0], buf, &mut list_state);

    let selection_block = rounded_block(
        " Options ",
        Style::new().fg(theme.muted),
        actions_title_style,
    );
    let selection_area = selection_block.inner(main_chunks[1]);
    selection_block.render(main_chunks[1], buf);

    let selected = (!networks_focused).then_some(state.actions.cursor.index);
    render_centered_list(
        state
            .actions
            .items
            .iter()
            .map(|a| ConnectionAction::as_str(*a)),
        selected,
        selection_area,
        buf,
        theme,
    );
}

fn security_span(security: SecurityKind, style: Style) -> Span<'static> {
    match security {
        SecurityKind::Open => Span::styled(" (Open)", style),
        SecurityKind::Owe => Span::styled(" (OWE)", style),
        SecurityKind::Wpa2 | SecurityKind::Wpa3Sae | SecurityKind::Wpa3Transition => {
            Span::styled("  ", style.bold())
        }
        SecurityKind::Enterprise => Span::styled("  (EAP)", style.bold()),
        SecurityKind::Unsupported => Span::styled(" (Unsupported)", style),
    }
}

fn network_style(ap: &NetworkSummary, is_focused: bool, theme: &Theme) -> Style {
    if !is_focused {
        return Style::new();
    }
    if ap.flags.contains(NetworkFlags::CONNECTED) {
        Style::new().fg(theme.success).bold()
    } else if ap.flags.contains(NetworkFlags::KNOWN) {
        Style::new().fg(theme.tertiary).bold()
    } else {
        Style::new()
    }
}
