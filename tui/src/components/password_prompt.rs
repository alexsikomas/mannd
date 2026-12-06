use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Flex, Layout, Margin, Rect, Spacing},
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph, Widget},
};

use crate::{
    components::layout::{render_button, render_modal_block},
    state::prompts::{PskConnectionPrompt, PskField},
    ui::Theme,
};

pub fn render(prompt: &PskConnectionPrompt, area: Rect, buf: &mut Buffer, theme: &Theme) {
    let inner = render_modal_block(
        area,
        75,
        75,
        " Connect ",
        theme.info,
        theme.accent,
        buf,
        theme,
    );

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .margin(1)
    .split(inner);

    let ssid_line = Line::from(vec![
        Span::styled("  SSID: ", Style::new().fg(theme.tertiary)),
        Span::styled(
            prompt.network.id.ssid.as_str(),
            Style::new().fg(theme.accent),
        ),
    ]);
    Paragraph::new(ssid_line).render(chunks[0], buf);

    let control_style =
        |active: bool| Style::new().fg(if active { theme.accent } else { theme.muted });

    let password_box = Block::new()
        .title_top(Line::from(" Password ").style(Style::new().fg(theme.tertiary)))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(control_style(prompt.focus == PskField::Password));

    let show_block = Block::new()
        .title_top(Line::from(" Show ").centered())
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(control_style(prompt.focus == PskField::Show));

    let password_areas = Layout::horizontal([Constraint::Percentage(100), Constraint::Length(10)])
        .flex(Flex::Center)
        .spacing(Spacing::Space(1))
        .split(chunks[2]);

    let text_area = Layout::horizontal([Constraint::Percentage(98)])
        .flex(Flex::Center)
        .split(password_box.inner(password_areas[0]))[0];

    password_box.render(password_areas[0], buf);
    show_block.render(password_areas[1], buf);

    let password = &prompt.password.value;
    let visible_width = usize::from(text_area.width);
    if prompt.show_password {
        Paragraph::new(tail_chars(password, visible_width)).render(text_area, buf);
        Line::from("X")
            .centered()
            .render(password_areas[1].inner(Margin::new(1, 1)), buf);
    } else {
        let stars = "*".repeat(password.chars().count().min(visible_width));
        Paragraph::new(stars).render(text_area, buf);
    }

    let button_row = Layout::vertical([Constraint::Min(0), Constraint::Length(3)])
        .flex(Flex::Center)
        .split(
            Layout::horizontal([Constraint::Min(0), Constraint::Percentage(60)])
                .flex(Flex::Center)
                .split(inner)[1],
        )[1];
    let buttons = Layout::horizontal([
        Constraint::Percentage(20),
        Constraint::Percentage(30),
        Constraint::Percentage(1),
    ])
    .flex(Flex::End)
    .spacing(1)
    .split(button_row);

    let muted_label = Style::new().fg(theme.muted);
    render_button(
        "Back",
        control_style(prompt.focus == PskField::Back),
        muted_label,
        buttons[0],
        buf,
    );
    render_button(
        "Connect",
        control_style(prompt.focus == PskField::Connect),
        muted_label,
        buttons[1],
        buf,
    );
}

fn tail_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().rev().nth(max_chars - 1) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_chars_slices_safely_on_utf8_boundaries() {
        assert_eq!(tail_chars("abcdef", 3), "def");
        assert_eq!(tail_chars("ab", 5), "ab");
        assert_eq!(tail_chars("pässwörd🔐", 4), "örd🔐");
        assert_eq!(tail_chars("päss", 0), "");
    }
}
