use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Flex, Layout, Offset, Rect},
    style::Style,
    text::Span,
    widgets::Widget,
};

use crate::{
    components::layout::{render_button, render_modal_block},
    state::{PopupType, prompts::InfoPrompt},
    ui::Theme,
};

pub fn render(prompt: &InfoPrompt, area: Rect, buf: &mut Buffer, theme: &Theme) {
    let (title, border_color) = match prompt.kind {
        PopupType::General => (" Info ", theme.primary),
        PopupType::Error => (" Error ", theme.error),
    };

    let inner = render_modal_block(
        area,
        50,
        50,
        title,
        border_color,
        theme.foreground,
        buf,
        theme,
    );

    Span::styled(
        prompt.reason.as_str(),
        Style::new()
            .bg(theme.background)
            .fg(theme.foreground)
            .bold(),
    )
    .into_centered_line()
    .render(inner.offset(Offset { x: 0, y: 1 }), buf);

    let btn_row = Layout::vertical([Constraint::Min(0), Constraint::Length(3)])
        .flex(Flex::Center)
        .split(
            Layout::horizontal([Constraint::Ratio(1, 3); 3])
                .flex(Flex::Center)
                .split(inner)[1],
        )[1];
    let btn_area = Layout::horizontal([Constraint::Percentage(50)])
        .flex(Flex::Center)
        .spacing(1)
        .split(btn_row)[0];

    render_button(
        "OK",
        Style::new().fg(theme.secondary),
        Style::new().fg(theme.secondary).bold(),
        btn_area,
        buf,
    );
}
