use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Flex, Layout, Rect},
    style::Style,
    text::Line,
    widgets::{Block, BorderType, Borders, Widget},
};

use crate::{
    components::layout::{panel_with_toolbar, rounded_block, selection_style},
    state::{VpnState, vpn::VpnFocus},
    ui::Theme,
};

// min cols, max cols, target cell width
const COLS: (usize, usize, u16) = (2, 6, 30);
const ROW_H: u16 = 6;

pub fn render(
    state: &VpnState,
    names: &[String],
    wg_on: bool,
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
) -> usize {
    let (outer, toolbar_area, grid_area) = panel_with_toolbar(area, 80, 90);
    let cols = calc_max_cols(grid_area);

    rounded_block(
        " WireGuard ",
        Style::new().fg(theme.primary),
        Style::new().fg(theme.accent).bold(),
    )
    .render(outer, buf);

    render_toolbar(state, wg_on, toolbar_area, buf, theme);

    if names.is_empty() || cols == 0 {
        return cols;
    }

    let rows = (grid_area.height / ROW_H) as usize;
    if rows == 0 {
        return cols;
    }

    let items_per_page = rows * cols;
    let selected_item = state.file_cursor.index;
    let current_page = selected_item / items_per_page;

    let rows_layout =
        Layout::vertical(vec![Constraint::Percentage(97 / (rows as u16)); rows]).split(grid_area);
    let col_layout =
        Layout::horizontal(vec![Constraint::Percentage(100 / (cols as u16)); cols])
            .flex(Flex::Center);
    let mut item_areas = Vec::with_capacity(items_per_page);
    for row in rows_layout.iter() {
        item_areas.extend_from_slice(&col_layout.split(*row));
    }

    for (slot, cell) in item_areas.into_iter().enumerate() {
        let i = items_per_page * current_page + slot;
        let Some(name) = names.get(i) else {
            break;
        };
        let is_selected = selected_item == i && state.focus == VpnFocus::Files;
        let (border_style, text_style) = selection_style(theme, is_selected);
        Block::new()
            .borders(Borders::ALL)
            .border_style(border_style)
            .border_type(BorderType::Rounded)
            .style(text_style)
            .title_top(Line::from(format!(" {name} ")).left_aligned())
            .render(cell, buf);
    }

    cols
}

fn render_toolbar(state: &VpnState, wg_on: bool, area: Rect, buf: &mut Buffer, theme: &Theme) {
    let toolbar = Layout::horizontal([Constraint::Percentage(95)])
        .flex(Flex::Center)
        .split(area)[0];
    let focused = state.focus == VpnFocus::Disconnect;
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(if focused { theme.accent } else { theme.muted }));
    let inner = block.inner(toolbar);
    block.render(toolbar, buf);

    let label_color = if wg_on && focused {
        theme.info
    } else if wg_on {
        theme.foreground
    } else {
        theme.muted
    };
    Line::from("Disconnect")
        .centered()
        .style(label_color)
        .render(inner, buf);
}

fn calc_max_cols(area: Rect) -> usize {
    for i in (COLS.0..=COLS.1).rev() {
        if area.width / (i as u16) > COLS.2 {
            return i;
        }
    }
    0
}
