use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Flex, Layout, Rect},
    style::{Color, Style},
    text::Line,
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget},
};

use crate::ui::Theme;

pub fn centered_rect(area: Rect, h_pct: u16, v_pct: u16) -> Rect {
    Layout::horizontal([Constraint::Percentage(h_pct)])
        .flex(Flex::Center)
        .split(
            Layout::vertical([Constraint::Percentage(v_pct)])
                .flex(Flex::Center)
                .areas::<1>(area)[0],
        )[0]
}

pub fn rounded_block(title: &str, border_style: Style, title_style: Style) -> Block<'_> {
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(border_style)
        .title_top(Line::from(title).centered().style(title_style))
}

#[allow(clippy::too_many_arguments)]
pub fn render_modal_block(
    area: Rect,
    h_pct: u16,
    v_pct: u16,
    title: &str,
    border_color: Color,
    title_color: Color,
    buf: &mut Buffer,
    theme: &Theme,
) -> Rect {
    let outer = centered_rect(area, h_pct, v_pct);
    Clear.render(outer, buf);
    buf.set_style(
        outer,
        Style::new().fg(theme.background).bg(theme.background),
    );

    let block = rounded_block(
        title,
        Style::new().fg(border_color).bg(theme.background),
        Style::new().fg(title_color).bold(),
    );
    let inner = block.inner(outer);
    block.render(outer, buf);
    inner
}

pub fn render_centered_list<'a>(
    items: impl ExactSizeIterator<Item = &'a str>,
    selected: Option<usize>,
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
) {
    let chunks = Layout::vertical(vec![Constraint::Length(1); items.len()])
        .flex(Flex::Center)
        .split(area);

    for (i, label) in items.enumerate() {
        let Some(&chunk) = chunks.get(i) else {
            break;
        };
        let is_selected = selected == Some(i);
        let fg = if is_selected {
            theme.background
        } else {
            theme.foreground
        };
        if is_selected {
            let highlight = Layout::horizontal([Constraint::Percentage(95)])
                .flex(Flex::Center)
                .split(chunk)[0];
            Block::default()
                .style(Style::new().bg(theme.secondary))
                .render(highlight, buf);
        }
        Paragraph::new(label)
            .centered()
            .style(Style::new().fg(fg).bold())
            .render(chunk, buf);
    }
}

pub fn render_button(
    label: &str,
    border_style: Style,
    label_style: Style,
    area: Rect,
    buf: &mut Buffer,
) {
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(border_style);
    let inner = block.inner(area);
    block.render(area, buf);
    Line::from(label)
        .style(label_style)
        .centered()
        .render(inner, buf);
}

pub fn panel_with_toolbar(area: Rect, h_pct: u16, v_pct: u16) -> (Rect, Rect, Rect) {
    let outer = centered_rect(area, h_pct, v_pct);
    let inner = Rect {
        x: outer.x + 1,
        y: outer.y + 1,
        width: outer.width.saturating_sub(2),
        height: outer.height.saturating_sub(1),
    };

    let [select_area, content_vert] =
        Layout::vertical([Constraint::Max(3), Constraint::Fill(1)]).areas::<2>(inner);
    let content_area = Layout::horizontal([Constraint::Percentage(90)])
        .flex(Flex::Center)
        .split(content_vert)[0];

    (outer, select_area, content_area)
}

pub fn selection_style(theme: &Theme, is_selected: bool) -> (Style, Style) {
    if is_selected {
        (Style::new().fg(theme.accent), Style::new().fg(theme.info))
    } else {
        (Style::new().fg(theme.muted), Style::new().fg(theme.muted))
    }
}
