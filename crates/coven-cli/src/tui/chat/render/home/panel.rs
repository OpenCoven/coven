use super::super::Composer;
use super::*;
use graphics::Control;

pub(super) fn dim(buf: &mut Buffer, area: Rect) {
    shade(buf, area, 68)
}
fn shade(buf: &mut Buffer, area: Rect, amount: u16) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let c = &mut buf[(x, y)];
            c.set_fg(mix(c.fg, theme::home::SCRIM, amount));
            c.set_bg(mix(c.bg, theme::home::SCRIM, amount));
        }
    }
}
pub(super) fn composer(f: &mut Frame, app: &mut App, r: Rect) -> Rect {
    let tight = r.width < 50;
    let accent = tone(app.home.order);
    let layered = app.home.graphics.layered();
    let inline = app.home.graphics.inline();
    let key = if (layered || inline) && tight {
        4
    } else if r.width < 30 {
        2
    } else if r.width < 34 {
        3
    } else if tight {
        4
    } else {
        6
    };
    // Reserve the disclosure separately from the shared harness logo.
    let extra = if (inline || layered) && !tight {
        1
    } else if !inline && !layered && r.height >= 16 && !tight {
        2
    } else {
        0
    };
    let tile_height = if layered || (inline && r.height >= 10) || extra == 2 {
        3
    } else {
        1
    };
    let avatar = if tight { 4 } else { 6 };
    let text_x = r.x + avatar + 2;
    let start = r.right() - key * 3 - extra - 1;
    let width = start - text_x - 1;
    let entry = Composer::new(&app.input, app.cursor_pos, usize::from(width - 1));
    let rows = (entry.rows.len().min(5) as u16).min(r.height.saturating_sub(7).max(1));
    let preview = if app.home.file.is_some() {
        if r.height > 12 {
            3
        } else {
            1
        }
    } else {
        0
    };
    // Keep the portraits and buttons inside the outline, even with an
    // attachment or a wrapped draft above them.
    let content = if layered { rows } else { rows.max(tile_height) };
    let height = content + 2 + preview + u16::from(layered && preview > 0 && rows == 1);
    let box_r = Rect::new(r.x, r.bottom() - height, r.width, height);
    let buf = f.buffer_mut();
    let bg = theme::home::EDITOR;
    let edge = mix(
        theme::home::RIM,
        accent,
        if app.input.is_empty() { 29 } else { 69 },
    );
    let rim = if !app.input.is_empty() || app.home.file.is_some() {
        "typing"
    } else if matches!(
        app.home.hover,
        Some(Action::Order | Action::Harness | Action::Voice | Action::File)
    ) {
        "hover"
    } else {
        "idle"
    };
    if app
        .home
        .graphics
        .skin(app.home.order, "composer", rim, box_r)
    {
        fill(buf, box_r, BG);
    } else {
        app.home.graphics.frame(box_r, BG);
        surface(buf, box_r, mix(bg, accent, 6), SURFACE, edge);
    }
    let y = r.bottom() - u16::from(!layered) - tile_height;
    let pic = Rect::new(r.x + 1, y, avatar, tile_height);
    let pulse = (app.is_responding && app.home.running()).then_some(app.home.phase);
    let state = app.home.visual(Action::Order);
    if !app.home.hover_portrait(
        buf,
        pic,
        Action::Order,
        tile(
            app.home.order,
            "avatar",
            state,
            pic.width == 4 && pic.height == 3,
        ),
    ) {
        app.home
            .graphics
            .portrait(buf, pic, app.home.order, state, pulse);
    }
    // Single-row glyphs also own the adjacent rim, never the file preview.
    let hitbox = |tile: Rect| {
        if tile.height == 1 {
            let top = tile
                .y
                .saturating_sub(1)
                .max(box_r.y + preview + u16::from(preview > 0));
            Rect::new(tile.x, top, tile.width, box_r.bottom() - top)
        } else {
            tile
        }
    };
    app.home.hit(hitbox(pic), Action::Order);
    if let Some(file) = &app.home.file {
        let a = Rect::new(r.x + 2, box_r.y + 1, r.width - 7, preview);
        file.draw(buf, a);
        app.home.hit(a, Action::Preview);
        let remove = Rect::new(a.right(), a.y, 4, 1);
        center(buf, remove, "×", accent);
        app.home.hit(remove, Action::Remove);
    }
    let first = (entry.caret.0 + 1).saturating_sub(rows as usize);
    let first_y = r.bottom() - content - 1 + (content - rows) / 2;
    if app.input.is_empty() {
        let label = if app.work_pending() || app.has_pending_cast_confirmation() {
            "Type your decision".to_string()
        } else if app.home_external() {
            "Session input…".to_owned()
        } else {
            let who = name(app.home.order);
            if width as usize > who.width() + 9 {
                app.home.hit(
                    Rect::new(text_x + 9, first_y, who.width() as u16, 1),
                    Action::Order,
                );
            }
            format!("Message {who}…")
        };
        text(
            buf,
            Rect::new(text_x + 1, first_y, width - 1, 1),
            if label.width() < usize::from(width) {
                &label
            } else {
                "Message…"
            },
            DIM,
            false,
        )
    } else {
        for (i, line) in entry
            .rows
            .iter()
            .skip(first)
            .take(rows as usize)
            .enumerate()
        {
            let bounds = Rect::new(text_x, first_y + i as u16, width, 1);
            app.copy_map.add(text_x, bounds, line);
            text(buf, bounds, line, INK, false);
        }
    }
    let busy = app.is_responding;
    let last = if busy || app.home.voice.is_some() {
        Action::Stop
    } else if app.has_pending_cast_confirmation() || app.work_pending() {
        Action::Ignore
    } else if app.input.is_empty() && app.home.file.is_none() {
        Action::Voice
    } else {
        Action::Send
    };
    let mut left = start;
    for a in [Action::File, Action::Harness, last] {
        let span = key + if a == Action::Harness { extra } else { 0 };
        let target = Rect::new(left, y, span, tile_height);
        left += span;
        let tile = target;
        let hot = app.home.hot(a);
        let control = match a {
            Action::File if app.home.file.is_some() => Some(Control::Attached),
            Action::File => Some(Control::Attach),
            Action::Stop if app.home.voice.is_some() => Some(Control::Listening),
            Action::Stop => Some(Control::Stop),
            Action::Voice => Some(Control::Voice),
            Action::Send => Some(Control::Send),
            _ => None,
        };
        let state = if a == Action::Send && app.active_agent.is_none() && !app.home_external() {
            "disabled"
        } else {
            app.home.visual(a)
        };
        let show_image = (inline || layered) && !app.home.pointer_tile(a);
        if show_image
            && control.is_some_and(|c| app.home.graphics.button(target, app.home.order, c, state))
        {
            app.home.hit(hitbox(target), a);
            continue;
        }
        let tint = match a {
            Action::Stop | Action::Send => mix(theme::home::RIM, accent, if hot { 95 } else { 81 }),
            Action::Harness if app.home.menu == Menu::Harness => mix(SURFACE, INK, 10),
            _ if hot => mix(SURFACE, INK, 11),
            Action::File => mix(SURFACE, INK, 3),
            _ => mix(SURFACE, INK, 6),
        };
        if a == Action::Ignore {
            continue;
        }
        // Tool buttons share the composer's rim. Inset independent frames
        // would put a second set of corners behind the transparent PNGs.
        // A one-cell chamfer at each corner softens the tool edge. Leave
        // the interior flat for transparent graphics and compact glyphs.
        for pos in tile.positions() {
            let corner = tile.height > 1
                && (pos.x == tile.left() || pos.x + 1 == tile.right())
                && (pos.y == tile.top() || pos.y + 1 == tile.bottom());
            let cell = &mut buf[pos];
            cell.set_bg(if corner { mix(cell.bg, tint, 44) } else { tint });
        }
        match a {
            Action::Harness if inline || layered => {
                let logo = assets::Logo::for_harness(app.home_harness());
                app.home.harness_logo(
                    buf,
                    Rect {
                        width: key,
                        ..target
                    },
                    a,
                    logo,
                );
                if extra > 0 {
                    center(
                        buf,
                        Rect::new(target.right() - 1, y, 1, tile_height),
                        if app.home.menu == Menu::Harness {
                            "⌃"
                        } else {
                            "⌄"
                        },
                        DIM,
                    );
                }
            }
            Action::Harness => {
                let logo = assets::Logo::for_harness(app.home_harness());
                if tile.width >= 7 {
                    logo.draw(buf, Rect { width: 1, ..tile });
                    center(
                        buf,
                        Rect {
                            x: tile.x + 1,
                            width: tile.width - 1,
                            ..tile
                        },
                        "Model ⌄",
                        INK,
                    );
                } else {
                    logo.draw(buf, tile);
                }
            }
            Action::Stop => center(buf, tile, "■", BG),
            Action::Send => center(buf, tile, "↑", BG),
            Action::Voice => center(buf, tile, if tile.width >= 3 { "Mic" } else { "♩" }, INK),
            Action::File if tile.width >= 4 && app.home.file.is_none() => {
                center(buf, tile, "File", INK)
            }
            _ => center(
                buf,
                tile,
                if app.home.file.is_some() { "◆" } else { "+" },
                INK,
            ),
        }
        app.home.hit(hitbox(target), a);
    }
    if app.home.menu == Menu::Closed
        && !app.home.drawer
        && app.home.tool_focus.is_none()
        && !app.key_guide
        && !app.show_help
        && !app.show_session_overlay
    {
        f.set_cursor_position((
            text_x + (entry.caret.1 as u16).min(width - 1),
            first_y + (entry.caret.0 - first) as u16,
        ));
    }
    box_r
}

fn basename(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or(path)
}
fn face(app: &App, i: usize) -> Option<usize> {
    let s = &app.sessions[i];
    if let Some(id) = &s.familiar_id {
        return app.home.setup.face(id);
    }
    app.home.session_faces.get(&s.id).copied()
}
pub(super) fn status(buf: &mut Buffer, app: &mut App, r: Rect) {
    let h = &app.home;
    let accent = tone(h.order);
    let shown = match h.tool_focus.or(h.hover) {
        Some(Action::Session(i)) => app.sessions.get(i).map(|s| {
            let title = if s.title.is_empty() { &s.id } else { &s.title };
            format!(
                "{title} · {} · {} · Right-click for options",
                s.harness, s.status
            )
        }),
        Some(Action::Signal) => Some(format!(
            "{} · Alt+M to change",
            ["Wave", "Helix", "Orbit"][h.motif]
        )),
        Some(Action::Order) => Some(format!("{} · {} · Alt+F", name(h.order), FACES[h.order].1)),
        Some(Action::Harness) => Some(format!("{} · Alt+H to change", app.active_agent_label())),
        Some(Action::Voice) => Some("Dictate a draft · Alt+D".into()),
        Some(Action::File) => Some("Attach project file · Alt+A".into()),
        Some(Action::Send) => Some("Send · Enter".into()),
        Some(Action::Stop) => Some("Stop".into()),
        Some(Action::New) => Some("Start a new conversation".into()),
        _ => None,
    };
    if app.has_pending_cast_confirmation() || app.work_pending() {
        let action = if app.work_pending() {
            "Review one turn · Esc cancel"
        } else {
            "Cast confirmation · type accept or reject"
        };
        text(buf, r, action, accent, true);
        return;
    }
    if h.tool_focus.is_some() {
        let label = shown.unwrap_or_default();
        let help = if usize::from(r.width) >= label.width() + 33 {
            "  ← → Move   ↵ Open   Esc Draft"
        } else {
            ""
        };
        text(buf, r, &format!("{label}{help}"), accent, true);
        return;
    }
    let important = app.home_external() || app.drafting_follow_up();
    let info = if important {
        None
    } else if h.voice.is_some() {
        Some("Listening…  Esc cancels".to_string())
    } else {
        h.notice.as_ref().map(|n| n.1.clone()).or(shown)
    };
    if let Some(label) = info {
        text(buf, r, &label, accent, false);
        return;
    }
    let keys = if r.width >= 79 {
        36
    } else if r.width >= 67 {
        24
    } else {
        0
    };
    let mut status = if app.active_agent.is_none() && !important {
        format!("{} · No agents · coven doctor", app.chat_status())
    } else if app.home_harness() == "agy" {
        let scope = if app.editing_with_agy() {
            "editing"
        } else {
            "read only"
        };
        format!("{} · Antigravity · {scope}", app.chat_status())
    } else {
        format!("{} · {}", app.chat_status(), app.home_harness())
    };
    if r.width >= 54 {
        status.push_str(" · ");
        status.push_str(basename(app.project_label()));
    }
    text(
        buf,
        Rect {
            width: r.width - keys,
            ..r
        },
        &status,
        if important || app.is_responding {
            accent
        } else {
            DIM
        },
        false,
    );
    if keys != 0 {
        for (i, (s, a)) in [
            ("F3 Review", Action::Review),
            ("F2 Browse", Action::Browse),
            ("F5 Tools", Action::Tools),
        ]
        .into_iter()
        .take(usize::from(keys / 12))
        .enumerate()
        {
            let b = Rect::new(r.right() - (i as u16 + 1) * 12, r.y, 12, 1);
            center(buf, b, s, if app.home.hot(a) { accent } else { DIM });
            app.home.hit(b, a);
        }
    }
}
pub(super) fn rail_control(
    buf: &mut Buffer,
    app: &mut App,
    target: Rect,
    action: Action,
    matte: Color,
) {
    controls::paint(buf, target, app.home.hot(action));
    app.home.graphics.frame(target, matte);
    app.home.hit(target, action);
}

pub(super) fn rail(buf: &mut Buffer, app: &mut App, r: Rect) {
    let accent = tone(app.home.order);
    let ground = mix(GROUND, accent, 3);
    fill(buf, r, ground);
    let tall = r.height >= 24;
    let order = app.home.order;
    let layered = app.home.graphics.layered();
    let head_h = if r.height >= 12 { 3 } else { 2 };
    let toggle = Rect::new(1, 1, controls::TOGGLE, head_h);
    rail_control(buf, app, toggle, Action::Rail, ground);
    let add = Rect::new(r.right() - 5, 1, 4, head_h);
    let icon = tile(order, "plus", app.home.visual(Action::New), false);
    if app.home.pointer_tile(Action::New)
        || !app
            .home
            .graphics
            .push(icon, Rect::new(add.x + 1, head_h - 1, 2, 1))
    {
        center(
            buf,
            Rect::new(add.x, head_h - 1, 4, 1),
            "+",
            if app.home.hot(Action::New) {
                INK
            } else {
                accent
            },
        );
    }
    app.home.hit(add, Action::New);
    let root = app.home_root();
    let title = Rect::new(
        toggle.right() + 1,
        head_h - 1,
        add.x - toggle.right() - 1,
        1,
    );
    text(buf, title, basename(&root), INK, true);
    let total = app.home.local_sessions.len();
    if total > 0 {
        let count = total.to_string();
        if basename(&root).width() + count.len() + 2 <= title.width as usize {
            text(
                buf,
                Rect::new(
                    title.right() - count.len() as u16 - 1,
                    title.y,
                    count.len() as u16,
                    1,
                ),
                &count,
                DIM,
                false,
            );
        }
    }
    let path = clean(&root);
    let width = (r.width - 4) as usize;
    let caption = if path.width() > width {
        let mut start = path.len();
        let mut used = 1;
        for (i, c) in path.char_indices().rev() {
            used += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if used > width {
                break;
            }
            start = i;
        }
        format!("…{}", &path[start..])
    } else {
        path
    };
    text(
        buf,
        Rect::new(2, head_h + 1, r.width - 4, 1),
        &caption,
        DIM,
        false,
    );
    let bottom = r.bottom() - if tall && !layered { 2 } else { 1 };
    let mut y = head_h + 2 + u16::from(layered && r.height >= 17);
    let limit = usize::from(bottom.saturating_sub(y + 1) / 3);
    let count = app.home.local_sessions.len().min(limit);
    app.home.offset = app.home.offset.min(app.home.local_sessions.len() - count);
    if count == 0 {
        if y + 1 < bottom {
            let msg = if app.rail.unavailable {
                "Chats unavailable"
            } else if app.rail.loading() {
                "Loading…"
            } else {
                "No chats here"
            };
            text(buf, Rect::new(2, y + 1, r.width - 4, 1), msg, DIM, false);
        }
    } else {
        let group = Rect::new(1, y, r.width - 2, 1 + count as u16 * 3);
        let bg = mix(SURFACE, accent, 1);
        if !app.home.graphics.skin(order, "rail", "card", group) {
            app.home.graphics.frame(group, ground);
            surface(
                buf,
                group,
                bg,
                mix(bg, GROUND, 29),
                theme::home::PROJECT_EDGE,
            );
        }
        y += 1;
        for index in app.home.offset..app.home.offset + count {
            let i = app.home.local_sessions[index];
            let s = &app.sessions[i];
            let a = Action::Session(i);
            let known = face(app, i);
            let color = known.map_or(LAV, tone);
            let selected = app
                .rail
                .history
                .as_ref()
                .map(|v| v.session.id.as_str())
                .or_else(|| app.active_session_id())
                .or_else(|| app.workspace.timeline.session())
                == Some(s.id.as_str());
            app.home.visible_sessions.insert(i, s.id.clone());
            let hot = app.home.hot(a);
            let row = Rect::new(2, y, r.width - 4, 2);
            if selected || hot {
                let state = if selected {
                    "selected"
                } else {
                    app.home.visual(a)
                };
                if !app
                    .home
                    .graphics
                    .skin(known.unwrap_or(order), "menu", state, row)
                {
                    let (start, end) = if selected { (15, 6) } else { (8, 3) };
                    for x in row.left()..row.right() {
                        let amount = start - (start - end) * (x - row.x) / (row.width - 1);
                        for y in row.top()..row.bottom() {
                            buf[(x, y)].set_bg(mix(SURFACE, color, amount));
                        }
                    }
                }
                if selected {
                    text(
                        buf,
                        Rect::new(row.right() - 1, row.y, 1, 1),
                        "•",
                        color,
                        false,
                    );
                }
            }
            let portrait = Rect::new(2, y, 4, 2);
            if let Some(id) = known {
                let state = if selected && !hot {
                    "focus"
                } else {
                    app.home.visual(a)
                };
                let icon = tile(id, "session", state, false);
                if !app.home.hover_portrait(buf, portrait, a, icon)
                    && !app.home.graphics.push(icon, portrait)
                {
                    assets::avatar(buf, portrait, id);
                }
            } else {
                // A session without an explicit profile keeps its recorded harness.
                app.home
                    .harness_logo(buf, portrait, a, assets::Logo::for_harness(&s.harness));
            }
            let title = if s.title.is_empty() {
                s.id.as_str()
            } else {
                &s.title
            };
            text(buf, Rect::new(7, y, r.width - 10, 1), title, INK, selected);
            let available = r.width - 9;
            let status = s.status.width().min(usize::from(available - 5)) as u16;
            text(
                buf,
                Rect::new(7, y + 1, available - status - 1, 1),
                &s.harness,
                DIM,
                false,
            );
            text(
                buf,
                Rect::new(row.right() - status, y + 1, status, 1),
                &s.status,
                if selected || hot { color } else { DIM },
                false,
            );
            app.home.hit(row, a);
            y += 3;
        }
    }
    let foot = Rect::new(0, bottom, r.width, r.bottom() - bottom);
    rounded(
        buf,
        foot,
        mix(
            SURFACE,
            accent,
            if app.home.hot(Action::Settings) {
                12
            } else {
                2
            },
        ),
    );
    if foot.height == 2 {
        fill(
            buf,
            Rect::new(0, bottom + 1, foot.width, 1),
            mix(buf[(0, bottom)].bg, GROUND, 38),
        );
    }
    let icon = tile(order, "settings", app.home.visual(Action::Settings), false);
    let settings = Rect::new(foot.x + (foot.width - 11) / 2, bottom, 2, 1);
    if !app.home.pointer_tile(Action::Settings) && app.home.graphics.push(icon, settings) {
        text(
            buf,
            Rect::new(settings.x + 3, bottom, 8, 1),
            "Settings",
            INK,
            false,
        );
    } else {
        center(buf, foot, "⚙ Settings", theme::home::ICON);
    }
    app.home.hit(foot, Action::Settings)
}

pub(super) const TOOLS: [(&str, Action); 4] = [
    ("Familiar", Action::Order),
    ("Attach file", Action::File),
    ("Model & harness", Action::Harness),
    ("Dictate draft", Action::Voice),
];
pub(super) fn count(app: &App) -> usize {
    match app.home.menu {
        Menu::Tools => TOOLS.len(),
        Menu::Orders => 9,
        Menu::File => 1 + app.home.suggestions.len(),
        Menu::Settings => 6,
        Menu::Harness => app.agents.len() + 1,
        Menu::New => 2,
        Menu::Session(i)
            if app
                .sessions
                .get(i)
                .is_some_and(|s| s.project_root == app.home_root()) =>
        {
            3
        }
        _ => 1,
    }
}
fn label(app: &App, i: usize) -> (String, bool) {
    let h = &app.home;
    match h.menu {
        Menu::Tools => (format!("{}  {}", i + 1, TOOLS[i].0), false),
        Menu::Settings => match i {
            0 => (
                format!("Motion          {}", if h.paused { "Off" } else { "On" }),
                !h.paused,
            ),
            1 => (
                format!("Signal          {}", ["Wave", "Helix", "Orbit"][h.motif]),
                false,
            ),
            2 => ("Background      F4".into(), false),
            3 => ("Refresh sessions".into(), false),
            4 => ("Commands & help".into(), false),
            _ => ("Familiar Orders F10".into(), false),
        },
        Menu::New => (["Cancel", "End threads · start new"][i].into(), false),
        Menu::Session(_) => (
            ["Review in browser", "Attach for input", "Read chat"][i].into(),
            false,
        ),
        Menu::Harness if i == app.agents.len() => (
            format!(
                "Model · {}",
                h.models
                    .get(app.active_agent_harness())
                    .map_or("default", String::as_str)
            ),
            false,
        ),
        Menu::Harness => (app.agents[i].label.clone(), app.active_agent == Some(i)),
        _ => (String::new(), false),
    }
}
pub(super) fn menu(buf: &mut Buffer, app: &mut App, area: Rect, composer: Rect, rail: Rect) {
    let m = app.home.menu;
    if m == Menu::Setup {
        orders::draw(buf, app, area);
        return;
    }
    let accent = tone(app.home.order);
    let left = matches!(m, Menu::Settings | Menu::Session(_) | Menu::New);
    let title = match m {
        Menu::Tools => "Chat tools",
        Menu::Orders => "Familiar · visual profile",
        Menu::Settings => "Settings",
        Menu::New => "New conversation?",
        Menu::Session(_) => "Session",
        Menu::Harness => "Harness",
        Menu::File => "Project path",
        Menu::Model => "Model ID",
        Menu::Preview => "Project reference",
        _ => return,
    };
    let width = match m {
        Menu::Orders => 47,
        Menu::File | Menu::Model | Menu::Preview => 64,
        Menu::Harness => 29,
        _ => (rail.width - 2).max(30),
    }
    .min(area.width - 2);
    let count = count(app);
    let grid = m == Menu::Orders;
    let cols = if grid { 3 } else { 1 };
    let available = area.height - 5;
    let step = if grid {
        (available / 3).clamp(1, 6)
    } else if (m == Menu::Harness || app.home.graphics.layered())
        && usize::from(available) >= count.saturating_mul(3)
    {
        3
    } else if usize::from(available) >= count.saturating_mul(2) {
        2
    } else {
        1
    };
    let rows = if grid {
        3
    } else {
        count.min(usize::from(available / step)) as u16
    };
    let height = match m {
        Menu::File => 12,
        Menu::Model => 7,
        Menu::Preview => 10,
        _ => rows * step + 4,
    }
    .min(area.height - 1);
    let x = if left {
        rail.x + 1
    } else if matches!(m, Menu::Harness | Menu::Model) {
        composer.right().saturating_sub(width)
    } else {
        composer.x
    }
    .clamp(1, area.width - width - 1);
    let y = match m {
        Menu::Settings => rail.bottom().saturating_sub(height + 2),
        _ => composer.top().saturating_sub(height),
    }
    .clamp(0, area.height - height);
    let panel = Rect::new(x, y, width, height);
    app.home.graphics.cover(panel);
    if matches!(m, Menu::Harness | Menu::Orders) {
        shade(buf, area, 27);
    }
    app.home.hits.clear();
    app.home.hit(area, Action::Close);
    app.home.hit(panel, Action::Ignore);
    if app
        .home
        .graphics
        .skin(app.home.order, "menu", "surface", panel)
    {
        fill(buf, panel, BG);
    } else {
        app.home.graphics.frame(panel, BG);
        card(buf, panel, SURFACE, mix(SURFACE, accent, 24));
    }
    text(buf, Rect::new(x + 2, y + 1, width - 5, 1), title, INK, true);
    if grid && width >= 44 {
        let setup = Rect::new(panel.right() - 15, y + 1, 10, 1);
        center(buf, setup, "F10 Orders", accent);
        app.home.hit(setup, Action::Setup);
    }
    let close = Rect::new(panel.right() - 4, y + 1, 3, 1);
    let icon = tile(
        app.home.order,
        "close",
        app.home.visual(Action::Close),
        false,
    );
    if !app.home.graphics.layered() || !app.home.graphics.push(icon, close) {
        center(buf, close, "×", DIM);
    }
    app.home.hit(close, Action::Close);
    if matches!(m, Menu::File | Menu::Model) {
        let model = m == Menu::Model;
        let button = Rect::new(panel.right() - 11, panel.bottom() - 2, 9, 1);
        fill(buf, button, mix(SURFACE, accent, 24));
        center(buf, button, if model { "Apply" } else { "Attach" }, INK);
        app.home.hit(
            Rect {
                height: 2,
                ..button
            },
            Action::Item(0),
        );
        if !model {
            let row = y + 5;
            let limit = usize::from(button.y - row);
            let files = app
                .home
                .suggestions
                .iter()
                .enumerate()
                .filter(|(_, file)| file.starts_with(&app.home.path));
            let skip = files
                .clone()
                .take_while(|(i, _)| *i < app.home.index)
                .count()
                .saturating_sub(limit);
            for (row, (i, file)) in (row..button.y).zip(files.skip(skip)) {
                let r = Rect::new(x + 2, row, width - 4, 1);
                if app.home.index == i + 1 || app.home.hover == Some(Action::Item(i + 1)) {
                    fill(buf, r, mix(SURFACE, accent, 14));
                }
                text(buf, r, file, INK, false);
                app.home.hits.push((r, Action::Item(i + 1)));
            }
        }
        let path = &app.home.path;
        let mut value = path.as_str();
        while value.width() > usize::from(width - 6) {
            value = &value[value.chars().next().unwrap().len_utf8()..]
        }
        text(
            buf,
            Rect::new(x + 2, y + 3, width - 4, 1),
            &format!("› {value}▏"),
            accent,
            false,
        );
        text(
            buf,
            Rect::new(x + 2, y + 4, width - 4, 1),
            app.home.notice.as_ref().map_or(
                if model {
                    "Blank uses the harness default"
                } else {
                    "Only the project path is sent"
                },
                |n| n.1.as_str(),
            ),
            DIM,
            false,
        );
        return;
    }
    if m == Menu::Preview {
        if let Some(file) = &app.home.file {
            file.draw(buf, Rect::new(x + 2, y + 2, width - 4, height - 4));
        }
        text(
            buf,
            Rect::new(x + 2, panel.bottom() - 2, width - 4, 1),
            "Esc back · Delete removes",
            DIM,
            false,
        );
        return;
    }
    // Keep model selection reachable by pointer even at nine rows.
    let pinned = m == Menu::Harness && count > usize::from(rows);
    let page = usize::from(rows) - usize::from(pinned);
    let i0 = if grid {
        0
    } else {
        (app.home.index + 1)
            .min(count - usize::from(pinned))
            .saturating_sub(page)
    };
    for j in 0..rows * cols {
        let i = if pinned && j == rows - 1 {
            count - 1
        } else {
            i0 + usize::from(j)
        };
        if i >= count {
            break;
        }
        let w = (width - 2) / cols;
        let cell = Rect::new(x + 1 + (j % cols) * w, y + 3 + (j / cols) * step, w, step);
        let hover = app.home.hot(Action::Item(i));
        let focus = app.home.index == i;
        let (name, selected) = if grid {
            (name(i).to_owned(), i == app.home.order)
        } else {
            label(app, i)
        };
        let tint = if grid { tone(i) } else { accent };
        let k = if selected {
            16
        } else if hover {
            10
        } else if focus {
            7
        } else {
            1
        };
        let mode = if app.home.pressed == Some(Action::Item(i)) {
            "pressed"
        } else if selected {
            "selected"
        } else if hover {
            "hover"
        } else {
            "focus"
        };
        if k > 1
            && app
                .home
                .graphics
                .skin(if grid { i } else { app.home.order }, "menu", mode, cell)
        {
            fill(buf, cell, SURFACE);
        } else if !app.home.graphics.layered() {
            fill(buf, cell, mix(SURFACE, tint, k));
        }
        if grid {
            if step > 2 {
                let bounds = Rect {
                    height: step - 2,
                    ..cell
                };
                let state = if focus {
                    "focus"
                } else {
                    app.home.visual(Action::Item(i))
                };
                let icon = tile(i, "avatar", state, false);
                if !app.home.hover_portrait(buf, bounds, Action::Item(i), icon)
                    && !app.home.graphics.push(icon, bounds)
                {
                    app.home.graphics.avatar(buf, bounds, i);
                }
            }
            let top = cell.bottom() - step.min(2);
            center(
                buf,
                Rect {
                    y: top,
                    height: 1,
                    ..cell
                },
                &name,
                if selected { tint } else { INK },
            );
            if step > 1 {
                center(
                    buf,
                    Rect {
                        y: top + 1,
                        height: 1,
                        ..cell
                    },
                    FACES[i].1,
                    DIM,
                )
            }
        } else {
            let offset = if m == Menu::Harness && i < app.agents.len() {
                app.home.harness_logo(
                    buf,
                    Rect {
                        width: 6,
                        x: cell.x + 1,
                        ..cell
                    },
                    Action::Item(i),
                    assets::Logo::for_harness(&app.agents[i].harness),
                );
                8
            } else {
                2
            };
            text(
                buf,
                Rect::new(
                    cell.x + offset,
                    cell.y + step / 2,
                    cell.width - offset - if m == Menu::Harness { 3 } else { 1 },
                    1,
                ),
                &name,
                if selected || hover || focus { INK } else { DIM },
                selected,
            )
        }
        if m == Menu::Harness && selected {
            text(
                buf,
                Rect::new(cell.right() - 2, cell.y + step / 2, 1, 1),
                "✓",
                tint,
                true,
            );
        }
        if grid && selected && step > 2 {
            text(
                buf,
                Rect::new(cell.right() - 2, cell.y, 1, 1),
                "✓",
                tint,
                true,
            );
        }
        if focus || hover {
            text(
                buf,
                Rect::new(cell.x, cell.y + if grid { 0 } else { step / 2 }, 1, 1),
                "›",
                tint,
                true,
            )
        }
        app.home.hit(cell, Action::Item(i))
    }
}

impl State {
    fn harness_logo(&mut self, buf: &mut Buffer, bounds: Rect, action: Action, logo: assets::Logo) {
        if !self.hover_portrait(buf, bounds, action, logo.tile()) {
            self.graphics.harness(buf, bounds, logo);
        }
    }

    fn hover_portrait(&mut self, buf: &mut Buffer, r: Rect, action: Action, icon: usize) -> bool {
        if !self.pointer_tile(action) {
            return false;
        }
        let Some(pos) = self.pointer else {
            return false;
        };
        let bounds = if r.width == 4 && r.height == 3 && action == Action::Order {
            r
        } else {
            let h = r.height.min(r.width / 2);
            Rect::new(
                r.x + (r.width - 2 * h) / 2,
                r.y + (r.height - h) / 2,
                2 * h,
                h,
            )
        };
        bounds.contains(pos.into()) && self.graphics.clickable_portrait(buf, bounds, icon, pos)
    }
}
