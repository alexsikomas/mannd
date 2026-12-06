use mannd::wireless::wpa_supplicant::WpaInterface;
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Flex, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};

use crate::{
    components::layout::render_modal_block, state::prompts::WpaInterfacePrompt, ui::Theme,
};

pub fn render(
    prompt: &WpaInterfacePrompt,
    ifaces: &[WpaInterface],
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
) {
    let inner = render_modal_block(
        area,
        75,
        75,
        " Interfaces ",
        theme.info,
        theme.accent,
        buf,
        theme,
    );

    let [info_area, _, list_area] = Layout::vertical([
        Constraint::Percentage(20),
        Constraint::Length(3),
        Constraint::Percentage(60),
    ])
    .flex(Flex::Center)
    .areas(inner);

    let info_text = if let Some(iface) = &prompt.pending_remove {
        format!(
            "Warning: press Enter again to remove managed interface '{iface}'. Move selection to cancel."
        )
    } else {
        "Select unmanaged interfaces to add them. Select managed interfaces and press Enter twice to remove them.".to_string()
    };

    Paragraph::new(info_text)
        .style(Style::new().fg(if prompt.pending_remove.is_some() {
            theme.warning
        } else {
            theme.accent
        }))
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true })
        .render(info_area, buf);

    let (unmanaged, managed) = WpaInterfacePrompt::partitioned_indices(ifaces);
    let selected_idx = unmanaged
        .iter()
        .chain(managed.iter())
        .nth(prompt.interface_cursor.index)
        .copied();

    let mut lines = Vec::new();
    render_iface_section(
        " Unmanaged ",
        &unmanaged,
        ifaces,
        selected_idx,
        None,
        theme,
        &mut lines,
    );
    lines.push(Line::from(""));
    render_iface_section(
        " Managed ",
        &managed,
        ifaces,
        selected_idx,
        prompt.pending_remove.as_deref(),
        theme,
        &mut lines,
    );

    Paragraph::new(lines).wrap(Wrap { trim: false }).render(
        Layout::horizontal([Constraint::Percentage(80)])
            .flex(Flex::Center)
            .split(list_area)[0],
        buf,
    );
}

fn render_iface_section(
    heading: &'static str,
    indices: &[usize],
    ifaces: &[WpaInterface],
    selected_idx: Option<usize>,
    pending_remove: Option<&str>,
    theme: &Theme,
    lines: &mut Vec<Line<'static>>,
) {
    lines.push(Line::from(heading).style(Style::new().fg(theme.info).add_modifier(Modifier::BOLD)));
    if indices.is_empty() {
        lines.push(Line::from(" (none) ").style(Style::new().fg(theme.muted)));
        return;
    }

    for &idx in indices {
        let name = ifaces[idx].name();
        let is_pending = pending_remove == Some(name);
        let mut label = format!(" {name} ");
        if is_pending {
            label.push_str(" [press Enter again to remove]");
        }

        let style = if selected_idx == Some(idx) {
            Style::new()
                .bg(theme.secondary)
                .fg(theme.background)
                .add_modifier(Modifier::BOLD)
        } else if is_pending {
            Style::new().fg(theme.warning)
        } else {
            Style::new().fg(theme.foreground)
        };
        lines.push(Line::from(label).style(style));
    }
}
