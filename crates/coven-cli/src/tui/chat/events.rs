//! Chat TUI event loop. Reads keyboard events via crossterm and dispatches
//! to `App` methods; calls `render_ui` between events.

use super::workspace::ChatWorkspace;
use std::io::Stdout;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::SynchronizedUpdate;
use ratatui::{backend::CrosstermBackend, Terminal};

#[cfg(test)]
use super::app::CHAT_TICK_INTERVAL;
use super::app::{App, InputMode, InterruptOutcome, SlashCommandResult};
use super::render::render_ui;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalWait {
    Blocking,
    Timed(Duration),
}

fn next_terminal_wait(tick_timeout: Option<Duration>) -> TerminalWait {
    match tick_timeout {
        Some(timeout) => TerminalWait::Timed(timeout),
        None => TerminalWait::Blocking,
    }
}

fn read_terminal_event(wait: TerminalWait) -> Result<Option<Event>> {
    match wait {
        TerminalWait::Blocking => Ok(Some(event::read()?)),
        TerminalWait::Timed(timeout) if event::poll(timeout)? => Ok(Some(event::read()?)),
        TerminalWait::Timed(_) => Ok(None),
    }
}

// Only collapse adjacent resize notifications. Keep the first subsequent
// event for dispatch after the hit targets have been laid out again.
fn coalesce_resize(mut read: impl FnMut() -> Result<Option<Event>>) -> Result<Option<Event>> {
    for _ in 0..64 {
        match read()? {
            Some(Event::Resize(..)) => {}
            next => return Ok(next),
        }
    }
    Ok(None)
}

fn terminal_event_requests_redraw(input_event: &Event) -> bool {
    use crossterm::event::{MouseButton, MouseEventKind};
    match input_event {
        Event::Key(key) => key.kind == KeyEventKind::Press,
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ),
        _ => true,
    }
}

pub(super) fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
) -> Result<()> {
    use super::render::home;
    let reduced = std::env::var_os("COVEN_REDUCE_MOTION").is_some()
        || std::env::var_os("COVEN_REDUCED_MOTION").is_some();
    let mut display = super::browser::MediaDisplay::default();
    let mut selection = super::selection::Selection::default();
    let mut focused = true;
    let mut needs_redraw = true;
    let mut resized = false;
    let mut queued = None;
    loop {
        app.home.suspend(reduced || !focused);
        needs_redraw |= selection.poll(&app.copy_map);
        if needs_redraw {
            app.browser
                .ambient
                .begin(reduced || !focused || app.is_responding);
            // Keep the clear and repaint together on terminals supporting
            // synchronized updates. Always query the real size: resize events
            // can be stale, or a shrink and grow can end at the old size.
            std::io::stdout().sync_update(|out| -> std::io::Result<()> {
                if resized {
                    terminal.resize(terminal.size()?.into())?;
                }
                terminal.draw(|f| {
                    render_ui(f, app);
                    selection.paint(f, app.rail.area);
                    app.home.graphics.reserve(f.buffer_mut(), resized);
                })?;
                app.home.graphics.sync(&mut *out)?;
                app.browser.paint_media(&mut display, out, resized)?;
                Ok(())
            })??;
            resized = false;
            needs_redraw = false;
        }

        let tick = app.tick_timeout().into_iter().chain(home::delay(app)).min();
        let wait = app.browser.ambient.wait(Instant::now(), tick);
        let next = match queued.take() {
            Some(event) => Some(event),
            None => read_terminal_event(next_terminal_wait(selection.wait(wait)))?,
        };
        if let Some(mut input_event) = next {
            if terminal_event_requests_redraw(&input_event) {
                needs_redraw = true;
            }
            if selection.handle(&input_event, &app.copy_map)? {
                needs_redraw = true;
                continue;
            }
            if home::route(app, &mut input_event) {
                needs_redraw = true;
                app.tick();
                home::advance(app);
                continue;
            }
            match input_event {
                Event::Resize(..) => {
                    resized = true;
                    queued = coalesce_resize(|| {
                        read_terminal_event(TerminalWait::Timed(Duration::ZERO))
                    })?;
                }
                Event::FocusGained => {
                    if !focused {
                        app.refresh_rail();
                    }
                    focused = true;
                }
                Event::FocusLost => {
                    focused = false;
                    app.browser.pause_media();
                }
                event if app.preview_background.is_some() => {
                    use crossterm::event::MouseEventKind;
                    let key = match event {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            if key.modifiers.contains(KeyModifiers::CONTROL)
                                && key.code == KeyCode::Char('d')
                            {
                                return Ok(());
                            }
                            key.code
                        }
                        Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollUp => {
                            KeyCode::Left
                        }
                        Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollDown => {
                            KeyCode::Right
                        }
                        _ => continue,
                    };
                    if let Some(preview) = app.preview_background.as_mut() {
                        match key {
                            KeyCode::Left | KeyCode::Right => {
                                preview.scene = preview.scene.step(key == KeyCode::Right);
                                preview.hide_art = false;
                                app.scene_save_failed = false;
                            }
                            KeyCode::Up | KeyCode::Down => {
                                preview.motion = preview.motion.step(key == KeyCode::Down);
                                app.scene_save_failed = false;
                            }
                            KeyCode::Char('n' | 'N') => {
                                preview.hide_art = !preview.hide_art;
                                app.scene_save_failed = false;
                            }
                            KeyCode::Char('c' | 'C') => {
                                preview.palette = preview.palette.toggle();
                                app.scene_save_failed = false;
                            }
                            KeyCode::Enter => app.save_background(),
                            KeyCode::Esc | KeyCode::F(4) => app.preview_background = None,
                            _ => {}
                        }
                    }
                }
                // One route for the keyboard and clickable F3 controls, including
                // while streaming, reading history, or inspecting a run.
                Event::Key(key)
                    if key.kind == KeyEventKind::Press
                        && key.code == KeyCode::F(3)
                        && key.modifiers.is_empty() =>
                {
                    app.open_collection(0);
                }
                Event::Key(key)
                    if app.browser.open
                        && key.kind == KeyEventKind::Press
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    match key.code {
                        KeyCode::Char('d') => return Ok(()),
                        KeyCode::Char('c') if !app.browser.cancel() => {
                            app.interrupt_active_session();
                        }
                        _ => {}
                    }
                }
                event if app.browser.open => app.browse(event),
                Event::Key(key) if app.workspace.open && key.kind == KeyEventKind::Press => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

                    match key.code {
                        KeyCode::Char('g') if ctrl => app.workspace.toggle(),
                        KeyCode::Char('c') if ctrl => {
                            app.interrupt_active_session();
                        }
                        KeyCode::Char('d') if ctrl => return Ok(()),
                        code if !ctrl => app.workspace.on_key(code),
                        _ => {}
                    }
                }
                Event::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }

                    if app.rail.history.is_some() {
                        if key.modifiers.contains(KeyModifiers::CONTROL) {
                            if key.code == KeyCode::Char('d') {
                                return Ok(());
                            }
                        } else {
                            app.rail_key(key.code);
                        }
                        continue;
                    }
                    if app.show_session_overlay {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') => {
                                app.show_session_overlay = false;
                            }
                            KeyCode::Char('r') => app.refresh_sessions(),
                            _ => {}
                        }
                        continue;
                    }

                    if app.input_mode == InputMode::AgentSelect {
                        match key.code {
                            KeyCode::Up if app.agent_select_index > 0 => {
                                app.agent_select_index -= 1;
                            }
                            KeyCode::Down if app.agent_select_index + 1 < app.agents.len() => {
                                app.agent_select_index += 1;
                            }
                            KeyCode::Enter => {
                                let idx = app.agent_select_index;
                                app.switch_agent_by_index(idx);
                            }
                            KeyCode::Esc => {
                                app.input_mode = InputMode::Normal;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if app.key_guide {
                        match key.code {
                            KeyCode::F(1) | KeyCode::Esc => app.key_guide = false,
                            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                                super::render::guide_key(app, c);
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if app.show_help {
                        match key.code {
                            KeyCode::F(1) | KeyCode::Esc | KeyCode::Char('q') => {
                                app.show_help = false;
                                app.help_scroll = 0;
                            }
                            // Scroll the overlay so the full binding list is
                            // reachable on short terminals. Over-scroll is
                            // clamped to the content during render.
                            KeyCode::Up | KeyCode::Char('k') => {
                                app.help_scroll = app.help_scroll.saturating_sub(1);
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                app.help_scroll = app.help_scroll.saturating_add(1);
                            }
                            KeyCode::PageUp => {
                                app.help_scroll = app.help_scroll.saturating_sub(10);
                            }
                            KeyCode::PageDown => {
                                app.help_scroll = app.help_scroll.saturating_add(10);
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if key.modifiers.is_empty()
                        && !app.slash_popup_is_open()
                        && app.rail_key(key.code)
                    {
                        continue;
                    }
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && app.browser.activity_key(key.code)
                    {
                        continue;
                    }
                    match key.code {
                        KeyCode::F(1) if app.native_chat => app.key_guide = true,
                        KeyCode::F(9) if app.native_chat => app.focus_chat = !app.focus_chat,
                        KeyCode::F(4) => app.open_gallery(),
                        KeyCode::F(2) => app.browser.browse_projects(),
                        KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.workspace.toggle()
                        }
                        KeyCode::Char('j')
                            if app.native_chat && key.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            app.insert_newline()
                        }
                        KeyCode::Enter
                            if key.modifiers.contains(KeyModifiers::SHIFT)
                                || (app.native_chat
                                    && key.modifiers.contains(KeyModifiers::ALT)) =>
                        {
                            app.insert_newline();
                        }
                        // Tab completes the highlighted slash-command suggestion
                        // when open. The native harness picker retains drafts.
                        // Pasted tabs always go through the paste path.
                        KeyCode::Tab => {
                            if app.slash_popup_is_open() {
                                app.apply_slash_suggestion();
                            } else if app.input.is_empty()
                                || (app.native_chat && app.can_pick_agent())
                            {
                                app.pick_agent();
                            } else {
                                app.insert_char('\t');
                            }
                        }
                        // Enter completes the suggestion if the input is still
                        // a partial command; otherwise it submits as usual.
                        KeyCode::Enter
                            if app.slash_popup_is_open() && app.apply_slash_suggestion() => {}
                        KeyCode::Enter => match app.handle_input() {
                            Some(SlashCommandResult::Quit) => return Ok(()),
                            Some(SlashCommandResult::Unknown(cmd)) => {
                                app.push_system_message(&format!("Unknown command: {cmd}"));
                            }
                            _ => {}
                        },
                        // First Ctrl+C cancels the current activity (modal,
                        // input, or running session) and arms an exit prompt.
                        // A second Ctrl+C within ~2s actually exits — matches
                        // Claude Code's safety net against stray ^C presses.
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            if matches!(app.handle_interrupt(), InterruptOutcome::Quit) {
                                return Ok(());
                            }
                        }
                        // Ctrl+D is the explicit "I want out" shortcut — no
                        // double-tap because it's typed deliberately on an
                        // empty line, the way shells treat EOF.
                        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            return Ok(());
                        }
                        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.toggle_help();
                        }
                        // Ctrl+L = clear the visible transcript, the standard
                        // shell/Claude-Code muscle-memory keybind.
                        KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.clear_transcript();
                        }
                        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.delete_word_before_cursor();
                        }
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.input.clear();
                            app.cursor_pos = 0;
                        }
                        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.move_cursor_home();
                        }
                        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.move_cursor_end();
                        }
                        KeyCode::Char(c) => {
                            app.insert_char(c);
                        }
                        KeyCode::Backspace => {
                            app.delete_char_before_cursor();
                        }
                        KeyCode::Delete => {
                            app.delete_char_at_cursor();
                        }
                        KeyCode::Left => {
                            app.move_cursor_left();
                        }
                        KeyCode::Right => {
                            app.move_cursor_right();
                        }
                        KeyCode::Home => {
                            app.move_cursor_home();
                        }
                        KeyCode::End => {
                            app.move_cursor_end();
                        }
                        KeyCode::Up if app.slash_popup_is_open() => {
                            app.slash_popup_select_prev();
                        }
                        KeyCode::Down if app.slash_popup_is_open() => {
                            app.slash_popup_select_next();
                        }
                        KeyCode::Up if !app.input_history.is_empty() => {
                            app.history_previous();
                        }
                        KeyCode::Down if app.history_index.is_some() => {
                            app.history_next();
                        }
                        KeyCode::PageUp => {
                            let page = if app.native_chat {
                                app.chat_page
                            } else {
                                terminal.size()?.height.saturating_sub(6) as usize
                            };
                            app.scroll_offset = app.scroll_offset.saturating_sub(page);
                        }
                        KeyCode::PageDown => {
                            let page = if app.native_chat {
                                app.chat_page
                            } else {
                                terminal.size()?.height.saturating_sub(6) as usize
                            };
                            app.scroll_offset = app.scroll_offset.saturating_add(page);
                            // Will be clamped during render
                        }
                        KeyCode::Esc if app.cancel_pending_cast_confirmation() => {}
                        // Esc dismisses the slash-command popup before it
                        // touches the input — typing more re-opens it.
                        KeyCode::Esc if app.slash_popup_is_open() => {
                            app.dismiss_slash_popup();
                        }
                        KeyCode::Esc if !app.input.is_empty() => {
                            app.input.clear();
                            app.cursor_pos = 0;
                        }
                        // With nothing left to cancel locally, Esc interrupts
                        // the running daemon session — same effect as `/kill`
                        // with the active session id.
                        KeyCode::Esc if app.is_responding || !app.can_pick_agent() => {
                            app.interrupt_active_session();
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) if app.workspace.open => {
                    use crossterm::event::MouseEventKind;
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            app.workspace.scroll = app.workspace.scroll.saturating_sub(3)
                        }
                        MouseEventKind::ScrollDown => {
                            app.workspace.scroll = app.workspace.scroll.saturating_add(3)
                        }
                        _ => {}
                    }
                }
                Event::Mouse(_) | Event::Paste(_)
                    if app.native_chat && (app.show_help || app.show_session_overlay) => {}
                Event::Paste(_)
                    if app.key_guide
                        || (app.native_chat && app.input_mode == InputMode::AgentSelect) => {}
                Event::Mouse(mouse) => {
                    use super::render::ChatAction;
                    use crossterm::event::{MouseButton, MouseEventKind};
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            if app.rail.focused
                                && !app.rail.area.contains((mouse.column, mouse.row).into())
                            {
                                app.rail.focused = false;
                                continue;
                            }
                            let Some(&(_, action)) = app
                                .chat_hits
                                .iter()
                                .find(|(r, _)| r.contains((mouse.column, mouse.row).into()))
                            else {
                                continue;
                            };
                            match action {
                                // Route pointer shortcuts through the same state checks as
                                // keyboard input, including confirmation and draft handling.
                                ChatAction::Key(code) => queued = Some(Event::Key(code.into())),
                                ChatAction::Complete(i) => {
                                    app.slash_suggestion_index = i;
                                    app.apply_slash_suggestion();
                                }
                                ChatAction::Guide(c) => super::render::guide_key(app, c),
                                ChatAction::Agents => app.pick_agent(),
                                ChatAction::Choose(i) => app.switch_agent_by_index(i),
                                ChatAction::Background => app.open_gallery(),
                                ChatAction::Browse => app.browser.browse_projects(),
                                ChatAction::Chat(index) => app.open_rail_row(index),
                                ChatAction::HideRail => {
                                    app.rail.collapsed = true;
                                    app.rail.focused = false;
                                }
                                ChatAction::Activity => {
                                    app.browser.activity_key(KeyCode::BackTab);
                                }
                                ChatAction::Inspect(index) => app.browser.inspect_activity(index),
                                ChatAction::Stop => {
                                    app.interrupt_active_session();
                                }
                            }
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if app.key_guide
                                || app.input_mode == InputMode::AgentSelect
                                || app.slash_popup_is_open() =>
                        {
                            if !app.key_guide {
                                let code = if mouse.kind == MouseEventKind::ScrollUp {
                                    KeyCode::Up
                                } else {
                                    KeyCode::Down
                                };
                                queued = Some(Event::Key(code.into()));
                            }
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if app.rail.area.contains((mouse.column, mouse.row).into()) =>
                        {
                            app.rail.step(if mouse.kind == MouseEventKind::ScrollUp {
                                -2
                            } else {
                                2
                            });
                        }
                        MouseEventKind::ScrollUp => {
                            if let Some(view) = &mut app.rail.history {
                                view.scroll(-3)
                            } else {
                                app.scroll_offset = app.scroll_offset.saturating_sub(3);
                            }
                        }
                        MouseEventKind::ScrollDown => {
                            if let Some(view) = &mut app.rail.history {
                                view.scroll(3)
                            } else {
                                app.scroll_offset = app.scroll_offset.saturating_add(3);
                            }
                        }
                        _ => {}
                    }
                }
                Event::Paste(value) if app.workspace.open => app.workspace.paste(&value),
                Event::Paste(_) if app.rail.history.is_some() => {}
                Event::Paste(value) => {
                    app.rail.focused = false;
                    app.browser.blur_activity();
                    app.insert_str(&value);
                }
            }
        }

        needs_redraw |= home::advance(app);
        if app.browser.ambient.advance(Instant::now()) {
            needs_redraw = true;
        }
        if app.tick() {
            needs_redraw = true;
        }
    }
}

#[cfg(test)]
struct ScheduleMetrics {
    draws: u64,
    polls: u64,
    streaming: bool,
}

#[cfg(test)]
fn schedule_metrics(duration_ms: u64, streaming: bool) -> ScheduleMetrics {
    let polls = if streaming {
        duration_ms / CHAT_TICK_INTERVAL.as_millis() as u64
    } else {
        0
    };
    ScheduleMetrics {
        // Idle mode renders only the initial frame. Streaming renders that
        // frame plus one spinner/session-update frame per tick.
        draws: polls + 1,
        polls,
        streaming,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_terminal_wait_blocks_when_app_has_no_tick_deadline() {
        assert_eq!(next_terminal_wait(None), TerminalWait::Blocking);
    }

    #[test]
    fn next_terminal_wait_uses_the_remaining_active_tick_budget() {
        assert_eq!(
            next_terminal_wait(Some(Duration::from_millis(37))),
            TerminalWait::Timed(Duration::from_millis(37))
        );
    }

    #[test]
    fn resize_bursts_preserve_the_next_input_and_its_order() {
        let mut events = [
            Event::Resize(30, 10),
            Event::Resize(120, 34),
            Event::Paste("draft".into()),
            Event::FocusLost,
        ]
        .into_iter();
        let next = coalesce_resize(|| Ok(events.next())).unwrap();
        assert_eq!(next, Some(Event::Paste("draft".into())));
        assert_eq!(events.next(), Some(Event::FocusLost));
    }

    #[test]
    fn pointer_motion_is_idle_but_clicks_and_wheel_redraw() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let redraw = |kind| {
            terminal_event_requests_redraw(&Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::empty(),
            }))
        };
        assert!(!redraw(MouseEventKind::Moved));
        assert!(!redraw(MouseEventKind::Up(MouseButton::Left)));
        assert!(redraw(MouseEventKind::Down(MouseButton::Left)));
        assert!(redraw(MouseEventKind::ScrollDown));
    }

    #[test]
    fn ignored_key_events_do_not_request_a_redraw() {
        let release = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::empty(),
            KeyEventKind::Release,
        ));
        let repeat = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::empty(),
            KeyEventKind::Repeat,
        ));
        let press = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::empty(),
            KeyEventKind::Press,
        ));

        assert!(!terminal_event_requests_redraw(&release));
        assert!(!terminal_event_requests_redraw(&repeat));
        assert!(terminal_event_requests_redraw(&press));
    }

    #[test]
    fn schedule_metrics_model_idle_blocking_and_active_tick_cadence() {
        let idle = schedule_metrics(10_000, false);
        assert_eq!((idle.draws, idle.polls), (1, 0));
        assert!(!idle.streaming);

        let streaming = schedule_metrics(10_000, true);
        assert_eq!((streaming.draws, streaming.polls), (84, 83));
        assert!(streaming.streaming);
    }

    #[test]
    #[ignore]
    fn benchmark_schedule_metrics_emit_json() {
        let idle = schedule_metrics(10_000, false);
        let streaming = schedule_metrics(10_000, true);
        println!(
            "COVEN_BENCHMARK_TUI={}",
            serde_json::json!({
                "idle": { "draws": idle.draws, "polls": idle.polls, "durationMs": 10_000 },
                "streaming": { "draws": streaming.draws, "polls": streaming.polls, "durationMs": 10_000 }
            })
        );
    }
}
