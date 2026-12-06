use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Flex, Layout, Rect},
    style::Style,
    widgets::Widget,
};

use crate::{
    components::layout::{render_centered_list, rounded_block},
    state::{MainMenuSelection, SelectableList},
    ui::Theme,
};

pub fn render(
    list: &SelectableList<MainMenuSelection>,
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
) {
    let max_item_width = list
        .items
        .iter()
        .map(|item| item.as_str().len() as u16)
        .max()
        .unwrap_or(10);
    let box_width = max_item_width + 18;
    let box_height = list.items.len() as u16 + 4;

    let centered_area = Layout::vertical([Constraint::Length(box_height)])
        .flex(Flex::Center)
        .split(
            Layout::horizontal([Constraint::Length(box_width)])
                .flex(Flex::Center)
                .split(area)[0],
        )[0];

    let select_block = rounded_block(
        " Select ",
        Style::new().fg(theme.primary),
        Style::new().fg(theme.accent),
    );
    let inner_area = select_block.inner(centered_area);
    select_block.render(centered_area, buf);

    render_centered_list(
        list.items.iter().map(MainMenuSelection::as_str),
        Some(list.cursor.index),
        inner_area,
        buf,
        theme,
    );
}
