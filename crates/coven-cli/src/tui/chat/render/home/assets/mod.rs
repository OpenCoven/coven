//! Small terminal glyphs drawn at their final display size. A photograph
//! sampled down to four or six pixels loses the face entirely.
use crate::theme::home::{ICON, INK};
use ratatui::{buffer::Buffer, layout::Rect};
use unicode_width::UnicodeWidthStr;

// Ears, face, collar and (where space permits) the body. Keep the middle
// two lines readable on their own in a session row.
const PORTRAITS: [[&str; 4]; 9] = [
    ["⢀⣀  ⣀⡀", "⣷⠤⠤⣾", "•ᴗ•", "⠸⣆◇⣰⠇"],
    ["⢀⡴⠒⠒⢦⡀", "⣴⠊⠑⣦", "╱∷∷╲", "⡜⢇⣀⡸⢣"],
    ["⢀    ⡀", "⢣⣀⣀⡜", "◉⌄◉", "⠸⣄⠿⣠⠇"],
    ["⢀⡤  ⢰⡀", "⠑⢧⣸⠇", "•ᴗ•", "⠰⣄♡⣠⠆"],
    ["⣀    ⣀", "⢻⠦⠴⡟", "▪ᴥ▪", "⢀⠏◇⠹⡀"],
    ["⡀    ⢀", "⠹⣄⣠⠏", "˙ᴗ˙", "⣀⡼✧⢧⣀"],
    ["⢀⡴⠒⠒⢦⡀", "⢸⠉⠉⡇", "⠸•⠿⠦", "⢠⣾⡿⠃"],
    ["⢀⡀  ⢀⡀", "⢻⠙⠋⡟", "˘ᴥ˘", "⢸⢢♢⡔⡇"],
    ["⠐⠒⢦⡴⠒⠂", "⣤⢣⡜⣤", "◉✦◉", "⠘⠯⣀⣀⠽⠃"],
];

pub(super) fn avatar(buf: &mut Buffer, area: Rect, order: usize) {
    if area.is_empty() || area.width < 2 {
        return;
    }
    let Some(lines) = PORTRAITS.get(order) else {
        mark(buf, area, '◇');
        return;
    };
    if area.height == 1 || area.width < 4 {
        mark(
            buf,
            area,
            ['✧', '✳', '◉', '♡', '♢', '✦', '◒', '◇', '❖'][order],
        );
        return;
    }
    let height = area.height.min(4);
    let top = area.y + (area.height - height) / 2;
    let start = usize::from(height < 4);
    for row in 0..height {
        let part = start + usize::from(row);
        let line = lines[part];
        let width = line.width() as u16;
        let left = area.x + area.width.saturating_sub(width) / 2;
        for (offset, ch) in line.chars().take(area.width as usize).enumerate() {
            if let Some(cell) = buf.cell_mut((left + offset as u16, top + row)) {
                cell.set_char(ch)
                    .set_fg(if part == 2 { INK } else { super::tone(order) });
            }
        }
    }
}

// Use the actual harness identifier, independent of the account or visual profile.
#[derive(Clone, Copy)]
pub(super) struct Logo(usize, char);
impl Logo {
    const CLAUDE: usize = 9;
    const CODEX: usize = 10;
    pub(super) fn control(self, open: bool) -> Option<super::graphics::Control> {
        use super::graphics::Control;
        match (self.0, open) {
            (Self::CLAUDE, true) => Some(Control::ClaudeOpen),
            (Self::CLAUDE, false) => Some(Control::Claude),
            (Self::CODEX, true) => Some(Control::CodexOpen),
            (Self::CODEX, false) => Some(Control::Codex),
            _ => None,
        }
    }
    pub(super) fn for_harness(name: &str) -> Self {
        // The controller supplies lowercase IDs on the hot path.
        let lower;
        let key = if name.bytes().any(|c| c.is_ascii_uppercase()) {
            lower = name.to_ascii_lowercase();
            &lower
        } else {
            name
        };
        match key {
            "claude" | "claude code" => Self(Self::CLAUDE, '✳'),
            "codex" => Self(Self::CODEX, '⬡'),
            "copilot" | "copilot-cli" | "github copilot cli" => Self(13, '◉'),
            "agy" | "antigravity cli" => Self(14, '✦'),
            _ => Self(usize::MAX, '›'),
        }
    }
    pub(super) fn tile(self) -> usize {
        self.0
    }
    pub(super) fn draw(self, buf: &mut Buffer, area: Rect) {
        mark(buf, area, self.1);
    }
}
fn mark(buf: &mut Buffer, area: Rect, glyph: char) {
    if !area.is_empty() {
        let x = area.left() + area.width / 2;
        let y = area.top() + area.height / 2;
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_char(glyph).set_fg(ICON);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_order_art_at_each_scale() {
        for side in [2, 4, 6, 8, 12, 16] {
            let area = Rect::new(3, 4, side, side / 2);
            let mut seen = Vec::new();
            for order in 0..PORTRAITS.len() {
                let mut buf = Buffer::empty(area);
                avatar(&mut buf, area, order);
                assert!(buf
                    .content()
                    .iter()
                    .all(|c| c.symbol() != "▀" && c.symbol().width() == 1));
                assert!(!seen.contains(&buf));
                seen.push(buf);
            }
        }
    }

    #[test]
    fn nonzero_origin_clips_instead_of_resizing() {
        let area = Rect::new(0, 0, 8, 4);
        let clip = Rect::new(5, 3, 6, 2);
        let mut full = Buffer::empty(area);
        let mut view = Buffer::empty(clip);
        avatar(&mut full, area, 2);
        avatar(&mut view, area, 2);
        for pos in clip.positions() {
            if area.contains(pos) {
                assert_eq!(view[pos], full[pos]);
            } else {
                assert_eq!(view[pos].symbol(), " ");
            }
        }
    }

    #[test]
    fn tiny_rectangles_and_unknown_names_do_not_claim_an_identity() {
        let area = Rect::new(0, 0, 4, 2);
        let mut buf = Buffer::empty(area);
        avatar(&mut buf, Rect::default(), usize::MAX);
        avatar(&mut buf, Rect::new(0, 0, 1, 1), 4);
        assert_eq!(buf, Buffer::empty(area));
        Logo::for_harness("Claude Code").draw(&mut buf, area);
        let claude = buf.clone();
        Logo::for_harness("codex").draw(&mut buf, area);
        assert_ne!(buf, claude);
        Logo::for_harness("unknown").draw(&mut buf, area);
        assert_eq!(buf[(2, 1)].symbol(), "›");
    }
}
