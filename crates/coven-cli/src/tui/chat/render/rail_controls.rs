//! Shared cell geometry for the Chat and Sessions rail headers.
use super::*;
use crate::theme::collections as colors;
use ratatui::{
    buffer::Buffer,
    widgets::{BorderType, Widget},
};

pub(in crate::tui::chat) const WIDTH: u16 = 23;
pub(in crate::tui::chat) const TOGGLE: u16 = 5;
pub(in crate::tui::chat) const SELECTOR: u16 = WIDTH - TOGGLE - 3;
pub(in crate::tui::chat) const GLYPH: &str = "◫";

pub(in crate::tui::chat) fn paint(buf: &mut Buffer, r: Rect, hot: bool) {
    let (bg, edge) = if hot {
        (colors::CURRENT, colors::TILE_EDGE)
    } else {
        (colors::TILE, colors::EDGE)
    };
    let mut block = Block::default().style(Style::new().bg(bg));
    if r.height >= 3 {
        block = block
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(edge));
    }
    block.render(r, buf);
    if r.width == TOGGLE {
        buf.set_string(
            r.x + r.width / 2,
            r.y + (r.height - 1) / 2,
            GLYPH,
            Style::new().fg(colors::LILAC).add_modifier(Modifier::BOLD),
        );
    }
}
