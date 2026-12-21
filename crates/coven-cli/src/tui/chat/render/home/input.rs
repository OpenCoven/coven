//! Consume only Home-specific gestures. All sends, interrupts and slash
//! commands are dispatched by the native chat loop.
use super::*;
use crossterm::event::{
    Event, KeyCode as K, KeyEventKind, KeyModifiers as Mods, MouseButton, MouseEventKind as Mouse,
};

pub(in crate::tui::chat) fn refresh(app: &mut App) {
    app.home.local_sessions = app
        .session_overlay_entries
        .iter()
        .filter_map(|&(i, _)| {
            let session = app.sessions.get(i)?;
            (!session.external
                && session.archived_at.is_none()
                && app.project_root.as_deref() == Some(std::path::Path::new(&session.project_root)))
            .then_some(i)
        })
        .collect();
}
fn close(app: &mut App) {
    if app.home.menu == Menu::Harness {
        app.input_mode = InputMode::Normal
    }
    app.home.close()
}
fn clean_switch(app: &App) -> bool {
    app.can_pick_agent() && app.input.is_empty() && app.home.file.is_none()
}
fn choose(app: &mut App, i: usize) {
    if i >= panel::count(app) {
        return;
    }
    let key = app.active_agent_harness().to_owned();
    let menu = app.home.menu;
    let h = &mut app.home;
    h.index = i;
    match menu {
        Menu::Tools => {
            let action = panel::TOOLS[i].1;
            close(app);
            act(app, action, false);
        }
        Menu::Orders => {
            h.order = i;
            h.close();
            h.hint(format!("{} · {} · visual profile", name(i), FACES[i].1))
        }
        Menu::Harness if i == app.agents.len() => {
            close(app);
            if app.active_stream_connected() {
                app.home
                    .hint("Start a new chat to change the connected model");
            } else if app.active_agent.is_none() {
                app.home.hint("Select a harness first");
            } else {
                app.home.path = app.home.models.get(&key).cloned().unwrap_or_default();
                app.home.open(Menu::Model, 0);
            }
        }
        Menu::Model => {
            let model = h.path.trim();
            if model.is_empty() {
                h.models.remove(&key);
            } else if model.len() <= 128 && model.split('/').all(crate::harness::is_safe_model_arg)
            {
                h.models.insert(key, model.to_owned());
            } else {
                h.hint("Invalid model ID");
                return;
            }
            h.close();
            h.hint("Model preference updated for the next launch");
        }
        Menu::Harness => {
            close(app);
            if app.can_pick_agent() && app.active_agent != Some(i) {
                app.switch_agent_by_index(i)
            }
        }
        Menu::Settings => match i {
            0 => h.paused = !h.paused,
            1 => h.motif = (h.motif + 1) % 3,
            2 => {
                h.close();
                h.drawer = false;
                app.open_gallery();
                if app.preview_background.is_none() {
                    app.home.hint("Finish the turn to edit backgrounds");
                }
            }
            5 => act(app, Action::Setup, false),
            3 => {
                h.close();
                app.refresh_rail();
            }
            _ => {
                h.close();
                h.drawer = false;
                app.toggle_help()
            }
        },
        Menu::New => {
            h.close();
            if i == 1 && clean_switch(app) {
                app.home.drawer = false;
                app.rail.history = None;
                app.start_new_conversation()
            }
        }
        Menu::Session(s) => {
            let expected = h.session_target.take();
            h.close();
            let Some(id) = app
                .sessions
                .get(s)
                .filter(|v| Some(&v.id) == expected.as_ref() && v.archived_at.is_none())
                .map(|s| s.id.clone())
            else {
                h.hint("Session changed · select it again");
                return;
            };
            if i == 0 {
                app.home.drawer = false;
                app.browser.open_session(Some(&id), None)
            } else if i == 2 {
                if let Some(index) = app.rail.rows.iter().position(|(row, _)| row.id == id) {
                    app.home.drawer = false;
                    app.open_rail_row(index);
                } else {
                    app.home.hint("Chat unavailable · refresh sessions")
                }
            } else if clean_switch(app)
                && app.active_session_id().is_none()
                && app.sessions[s].project_root == app.home_root()
                && !app.sessions[s].external
                && app.sessions[s].archived_at.is_none()
            {
                app.home.drawer = false;
                app.rail.history = None;
                app.attach_session(&id)
            } else {
                app.home
                    .hint("Attach requires an idle chat in this project")
            }
        }
        Menu::File => {
            if i > 0 {
                h.path.clone_from(&h.suggestions[i - 1]);
            }
            attachment::Job::begin(app, false)
        }
        _ => close(app),
    }
}
fn act(app: &mut App, a: Action, solo: bool) {
    match a {
        Action::Item(i) => choose(app, i),
        Action::Close => {
            if app.home.menu == Menu::Closed {
                app.home.drawer = false
            } else {
                close(app)
            }
        }
        Action::Focus => app.focus_chat = !app.focus_chat,
        Action::Rail => {
            app.focus_chat = false;
            app.home.rail_keys = false;
            if app.home.compact {
                app.home.drawer = !app.home.drawer
            } else {
                app.home.collapsed = !app.home.collapsed
            }
        }
        Action::Settings => app.home.open(Menu::Settings, 0),
        Action::Setup => {
            app.home.drawer = false;
            app.home.rail_keys = false;
            app.home.open(Menu::Setup, 0);
            app.home.setup.reload();
        }
        Action::Assignment(i, step) => app.home.setup.assign(i, step),
        Action::Continue => orders::proceed(&mut app.home),
        Action::EditOrders => orders::key(&mut app.home, K::Esc, Mods::NONE),
        Action::Reload => app.home.setup.reload(),
        Action::Session(_) | Action::Browse | Action::Review if app.home.file.is_some() => app
            .home
            .hint("Remove the staged file with Esc before browsing"),
        Action::Session(i) => {
            let Some(id) = app.home.visible_sessions.get(&i).cloned() else {
                return;
            };
            let Some(index) = app.sessions.iter().position(|s| {
                s.id == id
                    && app.project_root.as_deref() == Some(std::path::Path::new(&s.project_root))
                    && !s.external
                    && s.archived_at.is_none()
            }) else {
                app.home.hint("Session changed · select it again");
                return;
            };
            if !solo {
                if let Some(row) = app.rail.rows.iter().position(|(s, _)| s.id == id) {
                    app.home.drawer = false;
                    app.home.rail_keys = false;
                    app.home.hover = None;
                    app.select_rail_chat(row);
                    return;
                }
            }
            app.home.session_target = Some(id);
            app.home.open(Menu::Session(index), 0)
        }
        Action::New if clean_switch(app) => app.home.open(Menu::New, 0),
        Action::Tools => app.home.open(Menu::Tools, 0),
        Action::Order => app.home.open(Menu::Orders, app.home.order),
        Action::Harness if app.can_pick_agent() && !app.agents.is_empty() => {
            app.home.open(Menu::Harness, app.active_agent.unwrap_or(0))
        }
        Action::File if app.can_pick_agent() => {
            if app.project_root.is_none() {
                app.home.hint("Open a project to attach files")
            } else {
                app.home.path.clear();
                app.home.suggestions.clear();
                if let Some(root) = app
                    .project_root
                    .clone()
                    .filter(|_| app.home.listing.is_none())
                {
                    app.home.listing = std::thread::Builder::new()
                        .name("coven-file-list".into())
                        .spawn(move || attachment::suggestions(&root))
                        .ok();
                }
                app.home.open(Menu::File, 0)
            }
        }
        Action::Voice if app.can_pick_agent() && app.input.is_empty() => {
            match voice::Voice::start() {
                Ok(v) => app.home.voice = Some(v),
                Err(reason) => app.home.hint(reason),
            }
        }
        Action::Stop => {
            if app.home.voice.take().is_none() && app.is_responding {
                app.interrupt_active_session();
            }
        }
        Action::Preview if app.home.file.is_some() => app.home.open(Menu::Preview, 0),
        Action::Remove => {
            app.home.file = None;
            close(app)
        }
        Action::Signal => app.home.motif = (app.home.motif + 1) % 3,
        Action::Browse => app.browser.browse_projects(),
        Action::Review => app.open_collection(0),
        Action::Ignore | Action::Send | Action::Preview => {}
        _ => app.home.hint("Unavailable in this session or draft"),
    }
}
fn stage_text(h: &mut State, s: &str) {
    if h.path.len() + s.len() <= 4096 && !s.chars().any(char::is_control) {
        h.index = 0;
        h.path.push_str(s);
        h.notice = None
    } else {
        h.hint("Enter one path up to 4096 bytes")
    }
}
fn navigate(app: &mut App, step: isize) {
    if app.home.menu == Menu::Setup {
        app.home.setup.move_by(step);
        return;
    }
    if app.home.menu == Menu::Model {
        return;
    }
    if app.home.menu == Menu::File {
        let h = &mut app.home;
        let mut matches = h
            .suggestions
            .iter()
            .enumerate()
            .filter(|(_, file)| file.starts_with(&h.path))
            .map(|(i, _)| i + 1);
        h.index = if step > 0 {
            matches.find(|&i| i > h.index)
        } else {
            matches.rfind(|&i| h.index == 0 || i < h.index)
        }
        .unwrap_or(0);
        h.hover = None;
        return;
    }
    let n = panel::count(app);
    if n > 0 {
        app.home.index = (app.home.index as isize + step).rem_euclid(n as isize) as usize;
    }
    app.home.hover = None;
}
fn modal(app: &mut App, code: K, mods: Mods) {
    if app.home.menu == Menu::Setup {
        orders::key(&mut app.home, code, mods);
        return;
    }
    if code == K::F(10) && matches!(app.home.menu, Menu::Orders | Menu::Settings) {
        act(app, Action::Setup, false);
        return;
    }
    if app.home.menu == Menu::Tools {
        if let K::Char(c @ '1'..='4') = code {
            choose(app, (c as u8 - b'1') as usize);
            return;
        }
    }
    if code == K::Esc {
        close(app);
        return;
    }
    if matches!(app.home.menu, Menu::File | Menu::Model) {
        match code {
            K::Up | K::BackTab if app.home.menu == Menu::File => navigate(app, -1),
            K::Down | K::Tab if app.home.menu == Menu::File => navigate(app, 1),
            K::Enter => choose(app, app.home.index),
            K::Backspace => {
                app.home.index = 0;
                app.home.path.pop();
                app.home.notice = None
            }
            K::Char(c) if !mods.intersects(Mods::CONTROL | Mods::ALT) => {
                stage_text(&mut app.home, &c.to_string())
            }
            _ => {}
        }
        return;
    }
    let step = if app.home.menu == Menu::Orders { 3 } else { 1 };
    match code {
        K::Up => navigate(app, -step),
        K::Down => navigate(app, step),
        K::Left | K::BackTab => navigate(app, -1),
        K::Right | K::Tab => navigate(app, 1),
        K::Home => app.home.index = 0,
        K::End => app.home.index = panel::count(app).saturating_sub(1),
        K::Delete | K::Backspace if app.home.menu == Menu::Preview => {
            act(app, Action::Remove, false)
        }
        K::Enter | K::Char(' ') => choose(app, app.home.index),
        _ => {}
    }
}
fn tool_shortcut(code: K, mods: Mods) -> Option<Action> {
    if code == K::F(5) && mods.is_empty() {
        return Some(Action::Tools);
    }
    if mods != Mods::ALT {
        return None;
    }
    match code {
        K::Char('f') => Some(Action::Order),
        K::Char('a') => Some(Action::File),
        K::Char('h') => Some(Action::Harness),
        K::Char('d') => Some(Action::Voice),
        _ => None,
    }
}

fn toolbar(app: &mut App, code: K, mods: Mods) -> bool {
    let current = app.home.tool_focus;
    let backwards = code == K::BackTab || code == K::Tab && mods.contains(Mods::SHIFT);
    if current.is_none() {
        if !matches!(code, K::Tab | K::BackTab)
            || app.slash_popup_is_open()
            || app.browser.activity_focused()
            || app.has_pending_cast_confirmation()
            || app.work_pending()
        {
            return false;
        }
        if backwards && app.browser.activity_key(K::BackTab) {
            return true;
        }
    }
    let h = &mut app.home;
    h.hover = None;
    let tools = panel::TOOLS.map(|(_, action)| action);
    // Voice becomes Send or Stop as the draft changes. Never transfer
    // keyboard focus to a different action or submit through the toolbar.
    let n = if h.hits.iter().any(|(_, action)| *action == Action::Voice) {
        4
    } else {
        3
    };
    let choices = &tools[..n];
    match code {
        K::Tab | K::BackTab | K::Left | K::Right | K::Home | K::End => {
            let index = choices.iter().position(|&a| Some(a) == current);
            let next = match code {
                K::Home => 0,
                K::End => n - 1,
                _ if backwards || code == K::Left => index.map_or(n - 1, |i| (i + n - 1) % n),
                _ => index.map_or(0, |i| (i + 1) % n),
            };
            h.tool_focus = Some(choices[next]);
            true
        }
        K::Enter | K::Char(' ') if mods.is_empty() => {
            h.tool_focus = None;
            if let Some(a) = current.filter(|a| choices.contains(a)) {
                act(app, a, false)
            }
            true
        }
        _ => {
            h.tool_focus = None;
            code == K::Esc
        }
    }
}
fn block_submission(app: &mut App) -> bool {
    if app.home.file.is_none() {
        app.home.notice = None;
        return false;
    }
    if !app.can_pick_agent() || app.active_agent.is_none() {
        app.home.hint("Select an available harness before sending");
        return true;
    }
    attachment::Job::begin(app, true);
    true
}
pub(in crate::tui::chat) fn route(app: &mut App, event: &mut Event) -> bool {
    if let Some(job) = app.home.attachment_job.as_mut().filter(|j| !j.cancelled) {
        if matches!(event,Event::Key(k) if k.kind == KeyEventKind::Press && k.code == K::Enter && k.modifiers.is_empty())
        {
            return true;
        }
        if matches!(event, Event::Paste(_) | Event::FocusLost)
            || matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press)
            || matches!(event, Event::Mouse(m) if matches!(m.kind, Mouse::Down(_)))
        {
            job.cancelled = true;
            app.home.notice = None;
        }
    }
    if !active(app) {
        return false;
    }
    let modal_open = app.home.menu != Menu::Closed;
    let drawer = app.home.drawer;
    if matches!(event,Event::Key(k) if k.kind==KeyEventKind::Press&&k.modifiers.contains(Mods::CONTROL)&&k.code==K::Char('d'))
    {
        return false;
    }
    if app.home.too_small {
        return matches!(event, Event::Key(_) | Event::Paste(_) | Event::Mouse(_));
    }
    match event {
        Event::Mouse(m) => {
            let target = app.home.at(m.column, m.row);
            app.home.tool_focus = None;
            let was_keyboard = std::mem::take(&mut app.home.keyboard);
            match m.kind {
                Mouse::Up(MouseButton::Left) => app.home.pressed.take().is_some(),
                Mouse::Moved => {
                    let released = app.home.pressed.take().is_some();
                    let moved =
                        app.home.pointer.replace((m.column, m.row)) != Some((m.column, m.row));
                    let portrait = matches!(
                        target,
                        Some(Action::Order | Action::Harness | Action::Session(_))
                    ) || matches!(app.home.menu, Menu::Orders | Menu::Harness)
                        && matches!(target, Some(Action::Item(_)));
                    if !was_keyboard
                        && !released
                        && app.home.hover == target
                        && !(moved && portrait && app.home.graphics.captures_image_clicks())
                    {
                        return false;
                    }
                    app.home.hover = target;
                    true
                }
                Mouse::Down(MouseButton::Right) => {
                    if let Some(a @ Action::Session(_)) = target {
                        act(app, a, true);
                        return true;
                    }
                    modal_open || drawer
                }
                Mouse::Down(MouseButton::Left) => {
                    if app.home.voice.take().is_some() {
                        app.home.hint("Dictation cancelled");
                        return true;
                    }
                    let Some(a) = target else {
                        return modal_open || drawer;
                    };
                    app.home.pressed = Some(a);
                    if a == Action::Send {
                        *event = Event::Key(K::Enter.into());
                        return block_submission(app);
                    }
                    act(app, a, m.modifiers.contains(Mods::SHIFT));
                    true
                }
                Mouse::ScrollUp | Mouse::ScrollDown => {
                    let step = if m.kind == Mouse::ScrollUp { -1 } else { 1 };
                    if modal_open {
                        navigate(app, step)
                    } else if drawer
                        || (!app.home.compact
                            && !app.home.collapsed
                            && m.column < app.home.rail_width)
                    {
                        app.home.offset = app.home.offset.saturating_add_signed(step);
                    } else {
                        return false;
                    }
                    true
                }
                _ => false,
            }
        }
        Event::FocusLost => {
            app.home.hover = None;
            false
        }
        Event::Paste(value) => {
            app.home.tool_focus = None;
            app.home.voice = None;
            if app.home.menu == Menu::Setup {
                app.home.setup.insert(value);
                return true;
            }
            if matches!(app.home.menu, Menu::File | Menu::Model) {
                stage_text(&mut app.home, value)
            }
            modal_open || drawer
        }
        Event::Key(k) if k.kind == KeyEventKind::Press => {
            app.home.pressed = None;
            app.home.keyboard = true;
            let code = k.code;
            let ctrl = k.modifiers.contains(Mods::CONTROL);
            let shortcut = tool_shortcut(code, k.modifiers);
            if app.home.voice.take().is_some()
                && (code == K::Esc
                    || ctrl && code == K::Char('c')
                    || code == K::Enter
                    || shortcut == Some(Action::Voice))
            {
                app.home.hint("Dictation cancelled");
                return true;
            }
            if !drawer && !app.home.rail_keys && app.rail.history.is_none() {
                if let Some(action) = shortcut.filter(|_| {
                    !modal_open
                        || matches!(
                            app.home.menu,
                            Menu::Tools | Menu::Orders | Menu::Harness | Menu::Model | Menu::File
                        )
                }) {
                    let toggle = matches!(
                        (app.home.menu, action),
                        (Menu::Tools, Action::Tools)
                            | (Menu::Orders, Action::Order)
                            | (Menu::File, Action::File)
                            | (Menu::Harness | Menu::Model, Action::Harness)
                    );
                    app.home.tool_focus = None;
                    close(app);
                    if !toggle {
                        act(app, action, false);
                    }
                    return true;
                }
                if !modal_open && toolbar(app, code, k.modifiers) {
                    return true;
                }
            }
            if modal_open {
                if ctrl && code == K::Char('c') {
                    close(app)
                } else {
                    modal(app, code, k.modifiers)
                }
                return true;
            }
            if (drawer || app.home.rail_keys) && !matches!(code, K::F(6..=8)) {
                if !drawer
                    && !matches!(
                        code,
                        K::Up
                            | K::Down
                            | K::Tab
                            | K::BackTab
                            | K::PageDown
                            | K::PageUp
                            | K::Enter
                            | K::Esc
                            | K::Home
                            | K::End
                            | K::Left
                            | K::Right
                    )
                {
                    app.home.rail_keys = false;
                    return false;
                }
                if matches!(code, K::Esc | K::Right | K::Left) || ctrl && code == K::Char('c') {
                    app.home.drawer = false;
                    app.home.rail_keys = false;
                    app.home.hover = None;
                    app.home.collapsed = code == K::Left;
                } else if matches!(code, K::Home | K::End) {
                    app.home.offset = if code == K::Home { 0 } else { usize::MAX };
                    app.home.hover = None;
                } else if matches!(code, K::Up | K::Down | K::Tab | K::BackTab) {
                    let items = app
                        .home
                        .hits
                        .iter()
                        .filter_map(|(_, a)| {
                            matches!(a, Action::Session(_) | Action::Settings | Action::New)
                                .then_some(*a)
                        })
                        .collect::<Vec<_>>();
                    let reverse = matches!(code, K::Up | K::BackTab);
                    if !items.is_empty() {
                        let i = items
                            .iter()
                            .position(|a| Some(*a) == app.home.hover)
                            .map_or(if reverse { items.len() - 1 } else { 0 }, |i| {
                                if reverse {
                                    (i + items.len() - 1) % items.len()
                                } else {
                                    (i + 1) % items.len()
                                }
                            });
                        app.home.hover = Some(items[i]);
                    }
                } else if matches!(code, K::PageUp | K::PageDown) {
                    app.home.offset = app.home.offset.saturating_add_signed(if code == K::PageUp {
                        -2
                    } else {
                        2
                    });
                    app.home.hover = None;
                } else if code == K::Enter {
                    if let Some(a) = app
                        .home
                        .hover
                        .filter(|a| app.home.hits.iter().any(|(_, item)| item == a))
                    {
                        act(app, a, k.modifiers.contains(Mods::SHIFT))
                    }
                }
                return true;
            }
            if app.rail.history.is_some() && !matches!(code, K::F(6..=8)) {
                return false;
            }
            let a = if k.modifiers.contains(Mods::ALT) {
                match code {
                    K::Char('m') => Action::Signal,
                    K::Char('p') => Action::Preview,
                    K::Char('n') => Action::New,
                    _ => return false,
                }
            } else {
                match code {
                    K::F(6)
                        if !drawer
                            && (app.home.compact || app.home.collapsed || app.focus_chat) =>
                    {
                        show_rail(app);
                        return true;
                    }
                    K::F(6) => Action::Rail,
                    K::F(8) => Action::Settings,
                    K::F(10) => Action::Setup,
                    K::Enter if !k.modifiers.contains(Mods::SHIFT) => return block_submission(app),
                    K::Esc if app.home.file.is_some() => Action::Remove,
                    K::Char('c' | 'l') if ctrl => {
                        app.home.file = None;
                        return false;
                    }
                    K::F(2 | 3) if app.home.file.is_some() => {
                        app.home
                            .hint("Remove the staged file with Esc before browsing");
                        return true;
                    }
                    _ => return false,
                }
            };
            act(app, a, false);
            true
        }
        _ => false,
    }
}
