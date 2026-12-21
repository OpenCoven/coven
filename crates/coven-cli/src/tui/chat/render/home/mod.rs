//! Native Home view for the existing chat controller. Visual profiles have no
//! authority: only the native controller can launch, attach, stop or send.
mod assets;
mod atlas;
use atlas::tile;
mod attachment;
mod graphics;
mod input;
pub(super) mod motion;
mod orders;
mod panel;
mod transcript;
pub(in crate::tui::chat) use transcript::Transcript;
mod voice;
use super::rail_controls as controls;
use crate::theme;
use crate::tui::chat::app::{App, InputMode};
pub(in crate::tui::chat) use input::{refresh, route};
use ratatui::{
    buffer::Buffer,
    layout::{Margin, Rect},
    style::{Color, Style},
    widgets::{Block, BorderType, Borders, Widget},
    Frame,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

use crate::theme::home::{adapt, mix, BG, DIM, FACES, GROUND, INK, LAV, SURFACE};
fn name(i: usize) -> &'static str {
    FACES.get(i).map_or("Coven", |v| v.0)
}
fn tone(i: usize) -> Color {
    FACES.get(i).map_or(LAV, |v| v.2)
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Menu {
    #[default]
    Closed,
    Tools,
    Orders,
    Setup,
    Harness,
    Model,
    Settings,
    File,
    New,
    Preview,
    Session(usize),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Rail,
    Focus,
    Settings,
    New,
    Session(usize),
    Signal,
    Tools,
    Order,
    Setup,
    Assignment(usize, isize),
    EditOrders,
    Continue,
    Reload,
    Harness,
    File,
    Send,
    Voice,
    Stop,
    Preview,
    Remove,
    Item(usize),
    Browse,
    Review,
    Close,
    Ignore,
}
#[derive(Default)]
pub(in crate::tui::chat) struct State {
    pub(in crate::tui::chat) enabled: bool,
    pub(in crate::tui::chat) too_small: bool,
    pub(in crate::tui::chat) graphics: graphics::Graphics,
    crown: motion::Crown,
    rail_width: u16,
    session_target: Option<String>,
    visible_sessions: HashMap<usize, String>,
    pub(in crate::tui::chat) order: usize,
    pub(in crate::tui::chat) setup: orders::Setup,
    pub(in crate::tui::chat) authors: HashMap<usize, usize>,
    pub(in crate::tui::chat) session_faces: HashMap<String, usize>,
    menu: Menu,
    index: usize,
    hits: Vec<(Rect, Action)>,
    hover: Option<Action>,
    pointer: Option<(u16, u16)>,
    pressed: Option<Action>,
    keyboard: bool,
    tool_focus: Option<Action>,
    local_sessions: Vec<usize>,
    offset: usize,
    collapsed: bool,
    drawer: bool,
    rail_keys: bool,
    compact: bool,
    paused: bool,
    suspended: bool,
    motif: usize,
    phase: f32,
    last: Option<Instant>,
    path: String,
    pub(in crate::tui::chat) models: HashMap<String, String>,
    file: Option<attachment::Attachment>,
    suggestions: Vec<String>,
    listing: Option<std::thread::JoinHandle<Option<Vec<String>>>>,
    attachment_job: Option<attachment::Job>,
    voice: Option<voice::Voice>,
    notice: Option<(Instant, String)>,
}
impl State {
    pub(in crate::tui::chat) fn enable(&mut self) {
        self.enabled = true;
        self.graphics.detect();
        self.paused = true;
        self.phase = 0.73;
    }
    pub(in crate::tui::chat) fn suspend(&mut self, value: bool) {
        self.suspended = value;
    }
    fn hint(&mut self, s: impl Into<String>) {
        self.notice = Some((Instant::now(), s.into()))
    }
    fn hit(&mut self, r: Rect, a: Action) {
        if !r.is_empty() {
            self.hits.push((r, a))
        }
    }
    fn at(&self, x: u16, y: u16) -> Option<Action> {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains((x, y).into()))
            .map(|(_, a)| *a)
    }
    fn hot(&self, a: Action) -> bool {
        self.tool_focus.or(self.hover) == Some(a)
    }
    fn pointer_tile(&self, a: Action) -> bool {
        self.graphics.captures_image_clicks() && !self.keyboard && self.hover == Some(a)
    }
    fn visual(&self, a: Action) -> &'static str {
        if self.pressed == Some(a) {
            "pressed"
        } else if !self.hot(a) {
            "idle"
        } else if self.keyboard {
            "focus"
        } else {
            "hover"
        }
    }
    fn close(&mut self) {
        self.pressed = None;
        self.session_target = None;
        self.rail_keys = false;
        self.menu = Menu::Closed;
        self.hover = None;
        self.index = 0
    }
    fn open(&mut self, m: Menu, i: usize) {
        self.pressed = None;
        self.tool_focus = None;
        self.menu = m;
        self.index = i;
        self.hover = None;
        self.notice = None
    }
    fn running(&self) -> bool {
        !self.paused && !self.suspended && self.menu == Menu::Closed && !self.drawer
    }
}
fn author(app: &App, i: usize) -> Option<usize> {
    if i == app.messages.len() {
        return (!app.home_external()).then_some(app.home.order);
    }
    app.home.authors.get(&i).copied()
}
fn active(app: &App) -> bool {
    app.home.enabled
        && !app.key_guide
        && app.preview_background.is_none()
        && !app.browser.open
        && !app.workspace.open
        && !app.show_help
        && !app.show_session_overlay
}
pub(in crate::tui::chat) fn delay(app: &App) -> Option<Duration> {
    if !app.home.enabled {
        return None;
    }
    let timeout =
        if app.home.setup.busy() || app.home.attachment_job.is_some() || app.home.listing.is_some()
        {
            16
        } else if app.home.voice.is_some() {
            80
        } else if !active(app) {
            return None;
        } else if app.home.running() {
            60
        } else if app.home.notice.is_some() {
            240
        } else {
            return None;
        };
    Some(Duration::from_millis(timeout))
}
pub(in crate::tui::chat) fn advance(app: &mut App) -> bool {
    if !app.home.enabled {
        return false;
    }
    if app.home.setup.poll() {
        return true;
    }
    if app.home.listing.as_ref().is_some_and(|t| t.is_finished()) {
        if let Some(t) = app.home.listing.take() {
            if app.home.menu == Menu::File {
                app.home.suggestions = t.join().ok().flatten().unwrap_or_default();
                return true;
            }
        }
    }
    if attachment::Job::poll(app) {
        return true;
    }
    if let Some(result) = app.home.voice.as_mut().and_then(voice::Voice::poll) {
        app.home.voice = None;
        match result {
            Ok(text) if active(app) && app.can_pick_agent() && app.input.is_empty() => {
                app.insert_str(&text)
            }
            Ok(_) => app.home.hint("Draft changed · dictation discarded"),
            Err(reason) => app.home.hint(reason),
        }
        return true;
    }
    let h = &mut app.home;
    if h.notice
        .as_ref()
        .is_some_and(|(t, _)| t.elapsed() >= Duration::from_secs(5))
    {
        h.notice = None;
        return true;
    }
    if !active(app) || !app.home.running() {
        app.home.last = None;
        return false;
    }
    let dt = app
        .home
        .last
        .map_or(Duration::from_millis(60), |t| t.elapsed());
    if dt < Duration::from_millis(58) {
        return false;
    }
    app.home.last = Some(Instant::now());
    app.home.phase = (app.home.phase
        + dt.as_secs_f32().min(0.1) * if app.is_responding { 3. } else { 1. })
        % 10000.;
    true
}
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(512)
        .collect()
}
fn text(buf: &mut Buffer, r: Rect, label: &str, fg: Color, bold: bool) {
    let r = r.intersection(buf.area);
    if r.is_empty() {
        return;
    }
    let style = Style::default().fg(fg);
    let label = clean(label);
    let s = super::truncate_for_width(&label, r.width as usize);
    buf.set_stringn(
        r.x,
        r.y,
        &s,
        r.width as usize,
        if bold { style.bold() } else { style },
    );
}
fn center(buf: &mut Buffer, r: Rect, label: &str, fg: Color) {
    let gap = r
        .width
        .saturating_sub(label.width().min(u16::MAX as usize) as u16)
        / 2;
    text(
        buf,
        Rect::new(
            r.x + gap,
            r.y + r.height.saturating_sub(1) / 2,
            r.width - gap,
            1,
        ),
        label,
        fg,
        true,
    )
}
fn fill(buf: &mut Buffer, r: Rect, bg: Color) {
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            if let Some(c) = buf.cell_mut((x, y)) {
                c.reset();
                c.set_bg(bg);
            }
        }
    }
}
// A six-column quarter circle sampled in half rows, with a two-sample
// smoothstep across the rim. Mirror the same coverage at all four corners.
fn soften_corners(buf: &mut Buffer, area: Rect) {
    const MASK: [[u16; 6]; 6] = [
        [0, 0, 15, 47, 72, 83],
        [0, 24, 72, 98, 100, 100],
        [15, 72, 100, 100, 100, 100],
        [47, 98, 100, 100, 100, 100],
        [72, 100, 100, 100, 100, 100],
        [83, 100, 100, 100, 100, 100],
    ];
    if area.width < 12 || area.height < 6 {
        return;
    }
    let tint = |color, coverage| match theme::home::pixel_channels(color) {
        Some(_) => mix(BG, color, coverage),
        _ if coverage < 50 => BG,
        _ => color,
    };
    for dy in 0..3u16 {
        for dx in 0..6u16 {
            let outer = MASK[usize::from(2 * dy)][usize::from(dx)];
            let inner = MASK[usize::from(2 * dy + 1)][usize::from(dx)];
            if outer == 100 {
                continue;
            }
            for x in [area.x + dx, area.right() - 1 - dx] {
                for (y, top, bottom) in [
                    (area.y + dy, outer, inner),
                    (area.bottom() - 1 - dy, inner, outer),
                ] {
                    let cell = &mut buf[(x, y)];
                    let (upper, lower) = match cell.symbol() {
                        " " => (cell.bg, cell.bg),
                        "▀" => (cell.fg, cell.bg),
                        "▄" => (cell.bg, cell.fg),
                        _ => continue, // Keep artwork intact.
                    };
                    let upper = tint(upper, top);
                    let lower = tint(lower, bottom);
                    cell.set_fg(upper)
                        .set_bg(lower)
                        .set_char(if upper == lower { ' ' } else { '▀' });
                }
            }
        }
    }
}

fn card(buf: &mut Buffer, r: Rect, bg: Color, edge: Color) {
    fill(buf, r, bg);
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(edge))
        .render(r, buf)
}
fn rounded(buf: &mut Buffer, r: Rect, bg: Color) {
    surface(buf, r, bg, SURFACE, mix(bg, INK, 5))
}

// A surface meets its surrounding matte at the center of the terminal's
// rounded line glyphs. Fade the outer rows into it to avoid square halos.
fn surface(buf: &mut Buffer, r: Rect, start: Color, end: Color, edge: Color) {
    if r.width < 3 || r.height < 3 {
        fill(buf, r, start);
        return;
    }
    let matte = buf[(r.x, r.y)].bg;
    card(buf, r, start, edge);
    let dx = u32::from(r.width - 1);
    let dy = u32::from(r.height - 1);
    for x in r.left()..r.right() {
        let horizontal = u32::from(x - r.x) * 70 / dx;
        let side = x == r.left() || x + 1 == r.right();
        for y in r.top()..r.bottom() {
            let vertical = u32::from(y - r.y) * 30 / dy;
            let bg = mix(start, end, (horizontal + vertical) as u16);
            let cap = y == r.top() || y + 1 == r.bottom();
            let coverage = match (side, cap) {
                (true, true) => 12,
                (true, false) | (false, true) => 52,
                _ => 100,
            };
            buf[(x, y)].set_bg(mix(matte, bg, coverage));
        }
    }
}
pub(super) fn show_rail(app: &mut App) {
    app.focus_chat = false;
    app.home.drawer = app.home.compact;
    app.home.collapsed = false;
    app.home.rail_keys = true;
    app.refresh_rail();
}

pub(super) fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    app.home.hits.clear();
    app.home.visible_sessions.clear();
    if app.home.too_small {
        fill(f.buffer_mut(), area, GROUND);
        center(f.buffer_mut(), area, "Resize to 28 × 9", DIM);
        return;
    }
    let compact = area.width < 96 || area.height < 24;
    if app.home.compact != compact {
        app.home.rail_keys = false;
        app.home.drawer = false;
        app.home.compact = compact;
    }
    let rail_width = (area.width / 4).clamp(26, 34);
    app.home.rail_width = rail_width;
    let accent = tone(app.home.order);
    let rail = Rect::new(area.x, area.y, rail_width, area.height);
    let inset = if compact || app.home.collapsed || app.focus_chat {
        0
    } else {
        rail_width
    };
    let stage = Rect::new(area.x + inset, area.y, area.width - inset, area.height);
    let buf = f.buffer_mut();
    // Keep static backgrounds flat. Only explicit motion paints a field.
    if app.focus_chat {
        fill(buf, stage, BG);
        Block::default()
            .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(mix(BG, accent, 12)))
            .render(Rect::new(stage.x, stage.y, stage.width, 1), buf);
    } else {
        let matte = if inset > 0 {
            mix(GROUND, accent, 3)
        } else {
            GROUND
        };
        fill(buf, stage, matte);
        surface(buf, stage, BG, BG, mix(BG, accent, 8));
        app.home.graphics.frame(stage, matte);
    }
    let inner = stage.inner(Margin::new(1, 1));
    // Share the available width across painting, wrapping and hit testing.
    let content = if app.focus_chat { stage } else { inner };
    let (x, w) = (content.x, content.width);
    let top = inner.y;
    let header = Rect::new(inner.x, top, inner.width, 3);
    let height = if area.height < 17 || app.focus_chat {
        1
    } else {
        3
    };
    if height == 3 {
        motion::signal(
            buf,
            header,
            app.home.phase + app.browser.ambient.wave_phase(),
            app.is_responding,
            accent,
            app.home.motif,
        );
        let n = (header.width.min(200) * 32 / 100).clamp(10, 46);
        app.home.hit(
            Rect::new(header.x + (header.width - n) / 2, top, n, 3),
            Action::Signal,
        )
    }
    if app.focus_chat {
        text(buf, Rect::new(x, top, w, 1), "F9  Exit focus", DIM, false);
        app.home.hit(Rect::new(x, top, 14, 1), Action::Focus);
    } else if inset == 0 {
        let toggle = Rect::new(inner.x + 1, top, controls::TOGGLE, height);
        panel::rail_control(buf, app, toggle, Action::Rail, BG);
    }
    let reading = app.rail.history.is_some();
    let interactive = !app.home.drawer && app.home.menu == Menu::Closed;
    let (input_area, body) = if reading {
        let col = Rect::new(x, top + height, w, inner.bottom() - top - height);
        super::chrome::recorded_chat(f, app, col);
        if !interactive {
            app.chat_hits.clear();
        }
        (Rect::new(x, col.bottom(), w, 1), col)
    } else {
        draw_live(f, app, inner, content, height, accent)
    };
    if inset != 0 || app.home.drawer {
        app.rail.area = rail;
        if app.home.drawer {
            app.home.graphics.begin();
            panel::dim(f.buffer_mut(), area);
            app.home.hits.clear();
            app.home.visible_sessions.clear();
            app.home.hit(area, Action::Close);
        }
        panel::rail(f.buffer_mut(), app, rail)
    }
    if !reading && app.slash_popup_is_open() && !app.home.drawer && app.home.menu == Menu::Closed {
        app.home.graphics.begin();
        super::chrome::palette(f, app, body)
    }
    if !reading && app.input_mode == InputMode::AgentSelect && app.home.menu == Menu::Closed {
        app.home.open(Menu::Harness, app.agent_select_index)
    }
    if app.home.menu != Menu::Closed {
        panel::menu(f.buffer_mut(), app, area, input_area, rail)
    }
    if app.key_guide || app.show_help || app.show_session_overlay {
        app.home.graphics.begin();
    }
    if !interactive {
        app.copy_map.clear();
    }
    adapt(f.buffer_mut());
}

fn draw_live(
    f: &mut Frame,
    app: &mut App,
    inner: Rect,
    content: Rect,
    height: u16,
    accent: Color,
) -> (Rect, Rect) {
    let area = f.area();
    let (x, w, top) = (content.x, content.width, inner.y);
    // Use the bottom frame as the status line on taller panes. This
    // returns a row to the composer without hiding connection or approval state.
    let footer = if area.height >= 24 && app.focus_chat {
        inner.bottom()
    } else {
        inner.bottom() - 1
    };
    let input_area = panel::composer(f, app, Rect::new(x, top + height, w, footer - top - height));
    let body = Rect::new(
        x,
        top + height,
        w,
        input_area.top().saturating_sub(top + height),
    );
    let interactive = !app.home.drawer
        && app.home.menu == Menu::Closed
        && !app.show_help
        && !app.key_guide
        && !app.show_session_overlay
        && !app.work_pending()
        && !app.has_pending_cast_confirmation()
        && !app.slash_popup_is_open()
        && app.input_mode == InputMode::Normal;
    let body = if interactive {
        app.browser.render_activity(
            f,
            body,
            app.workspace.timeline.session(),
            app.active_agent
                .and_then(|i| app.agents.get(i))
                .map(|a| a.harness.as_str()),
            &mut app.chat_hits,
        )
    } else {
        app.browser.blur_activity();
        body
    };
    app.chat_page = usize::from(body.height.saturating_sub(1).max(1));
    let no_agent = "No agents available. Run `coven doctor` to check your setup.";
    let welcome = app
        .messages
        .iter()
        .all(|m| m.startup_notice || m.content == no_agent)
        && app.partial_reply.is_empty();
    if welcome {
        let buf = f.buffer_mut();
        // Layered panels put the outline behind the controls, freeing a row
        // above the prompt. Text panels reserve the rim on its own row.
        let layered = app.home.graphics.layered();
        let setup_hint = app.home.setup.needed() && body.height >= 8 && !app.focus_chat;
        let count = 2 + u16::from(layered && body.height >= 17) + u16::from(setup_hint);
        let gap = u16::from(body.height >= 15)
            + u16::from(body.height >= 25)
            + u16::from(!layered && body.height >= 28);
        let art_height = body
            .height
            .saturating_sub(gap + count + u16::from(!layered && area.height >= 24));
        let art_width = w.saturating_sub(2).min(114) * 44 / 114;
        let cap = art_height.min(art_width).min(44);
        let background = app.browser.ambient.background;
        let tiara =
            background.scene == crate::tui::chat::scenes::Scene::Tiara && !background.hide_art;
        let slot = Rect::new(x, body.y + gap, w, art_height);
        let drawn = if tiara {
            cap
        } else {
            background.art_height(slot)
        };
        let offset = if drawn >= 8 {
            art_height.saturating_sub(drawn) / 2
        } else {
            0
        };
        app.browser.ambient.draw(
            buf,
            body,
            if tiara { Rect::default() } else { slot },
            &[],
            interactive,
        );
        if background.motion != crate::tui::chat::ambient::Motion::Off {
            soften_corners(buf, body);
        }
        if tiara && body.height >= 8 + count {
            let tint = if background.palette == crate::theme::BackdropPalette::Mono {
                DIM
            } else {
                accent
            };
            app.home.crown.draw(buf, slot, app.home.phase, tint);
        }
        if body.height >= count {
            center(
                buf,
                Rect::new(
                    x,
                    slot.bottom() - offset
                        + u16::from(!layered && (offset > 0 || area.height >= 24)),
                    w,
                    1,
                ),
                "What are we working on?",
                INK,
            );
            if setup_hint {
                let r = Rect::new(x, body.bottom() - 1, w, 1);
                center(buf, r, "F10  Set up Orders", accent);
                app.home
                    .hit(Rect::new(x + (w - 18) / 2, r.y, 18, 1), Action::Setup);
            }
        }
    } else {
        transcript::draw(f, app, body)
    }
    let status = Rect::new(x, footer, w, 1);
    if footer == inner.bottom() {
        fill(f.buffer_mut(), status, BG);
    }
    panel::status(f.buffer_mut(), app, status);
    if !interactive {
        app.copy_map.clear();
    }
    (input_area, body)
}

#[cfg(test)]
mod tests;
