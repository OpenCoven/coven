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
    let key = if layered && tight {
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
    // A three-row logo needs six columns, plus its disclosure arrow.
    let roomy = !layered && r.height >= 16 && !tight;
    let extra = if roomy { 2 } else { 0 };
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
    let content = rows.max(1 + extra);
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
    let tile_height = if layered { 3 } else { 1 + extra };
    let y = r.bottom() - u16::from(!layered) - tile_height;
    let pic = Rect::new(r.x + 1, y, avatar, tile_height);
    let pulse = (app.is_responding && app.home.running()).then_some(app.home.phase);
    app.home.graphics.portrait(
        buf,
        pic,
        app.home.order,
        app.home.visual(Action::Order),
        pulse,
    );
    app.home.hit(pic, Action::Order);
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
            format!("Message {}…", name(app.home.order))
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
        let tile = Rect::new(target.x, y, (span - 1).max(2), tile_height);
        let hot = app.home.hot(a);
        let control = match a {
            Action::File if app.home.file.is_some() => Some(Control::Attached),
            Action::File => Some(Control::Attach),
            Action::Harness => assets::Logo::for_harness(app.home_harness())
                .control(app.home.menu == Menu::Harness),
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
        if (roomy || layered)
            && control.is_some_and(|c| app.home.graphics.button(target, app.home.order, c, state))
        {
            app.home.hit(target, a);
            continue;
        }
        if layered && a == Action::Harness {
            let logo = assets::Logo::for_harness(app.home_harness());
            app.home.graphics.harness(buf, target, logo);
            app.home.hit(target, a);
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
        let icon = Rect::new(tile.x, tile.y + tile.height / 2, tile.width, 1);
        match a {
            Action::Harness => {
                let logo = assets::Logo::for_harness(app.home_harness());
                app.home.graphics.harness(
                    buf,
                    Rect {
                        width: tile.width - u16::from(key > 4),
                        ..tile
                    },
                    logo,
                );
                if key > 4 {
                    text(
                        buf,
                        Rect::new(tile.right() - 1, icon.y, 1, 1),
                        if app.home.menu == Menu::Harness {
                            "⌃"
                        } else {
                            "⌄"
                        },
                        DIM,
                        false,
                    )
                }
            }
            Action::Stop => center(buf, tile, "■", BG),
            Action::Send => center(buf, tile, "↑", BG),
            Action::Voice if app.home.graphics.push(12, icon) => {}
            Action::File if app.home.graphics.push(11, icon) => {}
            Action::Voice => center(buf, tile, "♩", INK),
            _ => center(
                buf,
                tile,
                if app.home.file.is_some() { "◆" } else { "+" },
                INK,
            ),
        }
        app.home.hit(target, a);
    }
    if app.home.menu == Menu::Closed
        && !app.home.drawer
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
        return FACES
            .iter()
            .position(|(n, _, _)| n.eq_ignore_ascii_case(id));
    }
    app.home.session_faces.get(&s.id).copied()
}
pub(super) fn status(buf: &mut Buffer, app: &mut App, r: Rect) {
    let h = &app.home;
    let accent = tone(h.order);
    let shown = match h.hover {
        Some(Action::Session(i)) => app.sessions.get(i).map(|s| {
            let who = s
                .familiar_id
                .as_deref()
                .unwrap_or_else(|| face(app, i).map_or("Unbound", name));
            format!(
                "{who} · {} · {} · {} · Right-click for options",
                face(app, i).map_or("No Order", |v| FACES[v].1),
                s.harness,
                s.status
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
    let keys = if r.width >= 67 { 24 } else { 0 };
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
        for (i, (s, a)) in [("F2 Browse", Action::Browse), ("F3 Review", Action::Review)]
            .into_iter()
            .enumerate()
        {
            let b = Rect::new(r.right() - keys + i as u16 * 12, r.y, 12, 1);
            center(buf, b, s, if h.hot(a) { accent } else { DIM })
        }
        app.home
            .hit(Rect::new(r.right() - 24, r.y, 12, 1), Action::Browse);
        app.home
            .hit(Rect::new(r.right() - 12, r.y, 12, 1), Action::Review);
    }
}
pub(super) fn rail_control(
    buf: &mut Buffer,
    app: &mut App,
    target: Rect,
    action: Action,
    matte: Color,
) {
    let active =
        app.home.hot(action) || (action == Action::Projects && app.home.menu == Menu::Projects);
    controls::paint(buf, target, active);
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
    let icons = app.home.graphics.inline_images();
    let toggle = Rect::new(1, 1, controls::TOGGLE, head_h);
    let projects = Rect::new(toggle.right() + 1, 1, controls::SELECTOR, head_h);
    rail_control(buf, app, toggle, Action::Rail, ground);
    rail_control(buf, app, projects, Action::Projects, ground);
    let current = app.home_root();
    let visible = app
        .home
        .projects
        .iter()
        .filter(|p| !app.home.hidden.contains(*p))
        .collect::<Vec<_>>();
    let display = visible.first().map_or(current.as_str(), |s| s.as_str());
    let label = if visible.len() > 1 {
        format!("{} +{}", basename(display), visible.len() - 1)
    } else {
        basename(display).to_string()
    };
    text(
        buf,
        Rect::new(projects.x + 2, head_h - 1, projects.width - 6, 1),
        &label,
        INK,
        true,
    );
    text(
        buf,
        Rect::new(projects.right() - 3, head_h - 1, 1, 1),
        if app.home.menu == Menu::Projects {
            "⌃"
        } else {
            "⌄"
        },
        theme::collections::DIM,
        false,
    );
    let bottom = r.bottom() - if tall && !layered { 2 } else { 1 };
    let mut y = head_h + 1 + u16::from(layered && r.height >= 17);
    // One pass over the snapshot, even with many visible projects.
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for &(i, _) in &app.session_overlay_entries {
        if let Some(s) = app
            .sessions
            .get(i)
            .filter(|s| !s.external && s.archived_at.is_none())
        {
            groups.entry(&s.project_root).or_default().push(i);
        }
    }
    let mut entries = vec![];
    for (idx, path) in app.home.projects.iter().enumerate() {
        if app.home.hidden.contains(path) {
            continue;
        }
        let sessions = groups
            .get(path.as_str())
            .filter(|_| !app.home.folded.contains(path));
        entries.push((idx, None));
        if let Some(sessions) = sessions {
            entries.extend(sessions.iter().map(|&i| (idx, Some(i))));
        }
    }
    app.home.offset = app.home.offset.min(entries.len().saturating_sub(1));
    let mut rest = &entries[app.home.offset..];
    while let Some(&(idx, first)) = rest.first() {
        let path = &app.home.projects[idx];
        let local = path == &current;
        let has_header = first.is_none();
        let top = if has_header { 2 } else { 1 };
        if y + top + 1 > bottom {
            break;
        }
        if has_header {
            rest = &rest[1..];
        }
        // The reference leaves one row between the project and its chats.
        // Recover that space in the compact drawer before dropping a row.
        let gap = u16::from(tall && has_header && bottom - y - top >= 4);
        let limit = usize::from((bottom - y - top - gap) / 3);
        let count = rest
            .iter()
            .take(limit)
            .take_while(|(project, _)| *project == idx)
            .count();
        if !has_header && count == 0 {
            break;
        }
        let spacer = if count == 0 { 0 } else { gap };
        let height = top + spacer + (3 * count as u16).max(1);
        let group = Rect::new(1, y, r.width - 2, height);
        let a = Action::Fold(idx);
        let bg = mix(SURFACE, accent, if app.home.hot(a) { 9 } else { 1 });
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
        if has_header {
            let folded = app.home.folded.contains(path);
            let target = Rect::new(
                1,
                y,
                r.width - if local { 6 } else { 2 },
                top + u16::from(layered && (count == 0 || spacer > 0)),
            );
            if icons {
                if app.home.hot(a) {
                    app.home.graphics.skin(order, "menu", "hover", target);
                }
                let arrow = tile(
                    order,
                    if folded { "fold" } else { "unfold" },
                    app.home.visual(a),
                    false,
                );
                app.home.graphics.push(arrow, Rect::new(2, y + 1, 2, 1));
                text(
                    buf,
                    Rect::new(4, y + 1, target.width - 4, 1),
                    basename(path),
                    INK,
                    true,
                );
            } else {
                text(
                    buf,
                    Rect::new(2, y + 1, target.width - 2, 1),
                    &format!("{} {}", if folded { "›" } else { "⌄" }, basename(path)),
                    INK,
                    true,
                );
                if tall && !folded {
                    text(
                        buf,
                        Rect::new(r.width - 10, y, 8, 1),
                        "⠉⠉⠒⠒⠤⢄⡀⢀",
                        mix(bg, accent, 22),
                        false,
                    );
                }
            }
            app.home.hit(target, a);
            if local {
                let add = Rect::new(r.width - 5, y, 4, target.height);
                let icon = tile(order, "plus", app.home.visual(Action::New), false);
                if !app
                    .home
                    .graphics
                    .push(icon, Rect::new(add.x + 1, y + 1, 2, 1))
                {
                    center(
                        buf,
                        Rect::new(add.x, y + 1, 4, 1),
                        "+",
                        if app.home.hot(Action::New) {
                            INK
                        } else {
                            accent
                        },
                    );
                }
                app.home.hit(add, Action::New);
            }
        }
        y += top + spacer;
        for &(_, id) in &rest[..count] {
            let Some(i) = id else { continue };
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
                if !app
                    .home
                    .graphics
                    .push(tile(id, "session", state, false), portrait)
                {
                    assets::avatar(buf, portrait, id);
                }
            } else {
                // The harness is recorded even when a session has no visual profile.
                // Never infer a familiar identity from the current composer.
                app.home
                    .graphics
                    .harness(buf, portrait, assets::Logo::for_harness(&s.harness));
            }
            let title = if s.title.is_empty() {
                s.id.as_str()
            } else {
                &s.title
            };
            text(buf, Rect::new(7, y, r.width - 10, 1), title, INK, selected);
            let detail = if hot && !selected {
                let who = s
                    .familiar_id
                    .as_deref()
                    .unwrap_or_else(|| known.map_or("Unbound", name));
                format!("{who} · {}", known.map_or("No Order", |k| FACES[k].1))
            } else {
                format!("{} · {}", s.harness, s.status)
            };
            text(
                buf,
                Rect::new(7, y + 1, r.width - 10, 1),
                &detail,
                if selected || hot { color } else { DIM },
                false,
            );
            app.home.hit(row, a);
            y += 3;
        }
        rest = &rest[count..];
        y = group.bottom() + u16::from(tall);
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
    if app.home.graphics.push(icon, settings) {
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

pub(super) fn count(app: &App) -> usize {
    match app.home.menu {
        Menu::Orders => 9,
        Menu::File => 1 + app.home.suggestions.len(),
        Menu::Settings => 5,
        Menu::Harness => app.agents.len() + 1,
        Menu::Projects => app.home.projects.len() + 1,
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
        Menu::Projects if i == 0 => ("All projects".into(), h.hidden.is_empty()),
        Menu::Projects => {
            let p = &h.projects[i - 1];
            (basename(p).to_owned(), !h.hidden.contains(p))
        }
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
            _ => ("Commands & help".into(), false),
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
    let accent = tone(app.home.order);
    let left = matches!(
        m,
        Menu::Projects | Menu::Settings | Menu::Session(_) | Menu::New
    );
    let title = match m {
        Menu::Orders => "Familiar · visual profile",
        Menu::Projects => "Projects",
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
        Menu::Projects => 4,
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
        app.home.hit(button, Action::Item(0));
        if !model {
            let mut row = y + 5;
            for i in 0..app.home.suggestions.len() {
                if row >= button.y {
                    break;
                }
                let file = &app.home.suggestions[i];
                if !file.starts_with(&app.home.path) {
                    continue;
                }
                let r = Rect::new(x + 2, row, width - 4, 1);
                if app.home.hover == Some(Action::Item(i + 1)) {
                    fill(buf, r, mix(SURFACE, accent, 14));
                }
                text(buf, r, file, INK, false);
                app.home.hit(r, Action::Item(i + 1));
                row += 1;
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
    let i0 = if grid {
        0
    } else {
        (app.home.index + 1).saturating_sub(usize::from(rows))
    };
    for j in 0..rows * cols {
        let i = i0 + usize::from(j);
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
                if !app.home.graphics.layered()
                    || !app
                        .home
                        .graphics
                        .push(tile(i, "avatar", state, false), bounds)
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
                app.home.graphics.harness(
                    buf,
                    Rect {
                        width: 6,
                        x: cell.x + 1,
                        ..cell
                    },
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
                    cell.y + (step - 1) / 2,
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
                Rect::new(cell.right() - 2, cell.y + (step - 1) / 2, 1, 1),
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
                Rect::new(cell.x, cell.y + if grid { 0 } else { (step - 1) / 2 }, 1, 1),
                "›",
                tint,
                true,
            )
        }
        app.home.hit(cell, Action::Item(i))
    }
}
