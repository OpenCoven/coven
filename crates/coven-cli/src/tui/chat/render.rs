//! Chat TUI render functions. Pure view code; reads `App` state and emits
//! ratatui widgets. The entry point is `render_ui`; the other render_* fns
//! are private helpers it composes.

mod chrome;
pub(super) mod home;
pub(super) mod rail_controls;
pub(super) use chrome::{guide_key, Transcript};

use super::ambient::{Background, Surface};
use super::workspace::ChatWorkspace;
use ratatui::{
    layout::{Alignment, Constraint, Layout, Margin, Rect},
    style::{Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, Borders, Clear, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
    Frame,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::{
    self, Status, AGENT_LABEL, DIM, HINT_KEY, HINT_LABEL, PRIMARY, PRIMARY_STRONG, SCROLL_TRACK,
    SURFACE, SURFACE_STRONG, TEXT, TEXT_DIM, USER_LABEL,
};

use super::app::{App, InputMode, MessageRole, SPINNER_FRAMES};
use super::highlight;

#[derive(Clone, Copy)]
pub(super) enum ChatAction {
    Key(crossterm::event::KeyCode),
    Complete(usize),
    Guide(char),
    Agents,
    Choose(usize),
    Browse,
    Background,
    Activity,
    Inspect(usize),
    Chat(usize),
    HideRail,
    Stop,
}

pub(super) fn render_ui(f: &mut Frame, app: &mut App) {
    app.home.graphics.begin();
    app.copy_map.clear();
    app.chat_hits.clear();
    app.rail.area = Rect::default();
    let area = f.area();

    app.home.too_small = area.width < 28 || area.height < 9;
    // Guard against impossibly small terminals
    if area.is_empty() {
        return;
    }
    if area.width < 10 || area.height < 5 {
        app.browser.blur_activity();
        f.buffer_mut()
            .set_style(area, Style::default().bg(Surface::Ground.color()));
        let msg = Paragraph::new("Terminal too small").style(theme::ratatui_style(PRIMARY));
        f.render_widget(msg, area);
        return;
    }

    if let Some(preview) = app.preview_background {
        gallery(f, app, preview);
        return;
    }

    if app.browser.open {
        let can_ask = app.input.is_empty()
            && app
                .browser
                .reviewed_session()
                .is_some_and(|s| app.current_origin(s));
        app.browser.render(f, app.is_responding, can_ask);
        for &(r, matte) in app.browser.window_frames() {
            app.home.graphics.frame(r, matte);
        }
        app.browser.take_copy_map(&mut app.copy_map);
        return;
    }

    if app.workspace.open {
        f.buffer_mut().set_style(
            area,
            Style::default().bg(theme::ratatui_color(theme::BACKDROP)),
        );
        app.workspace.render(f, app.active_session_id.is_some());
        return;
    }
    if app.home.enabled {
        home::draw(f, app);
        if !app.home.too_small {
            if app.key_guide {
                chrome::guide(f, app, area);
            } else if app.show_help {
                render_help_overlay(f, app, area);
            }
            if app.show_session_overlay {
                render_session_overlay(f, app, area);
            }
        }
        app.copy_map.managed = true;
        return;
    }
    // Also paint blank rows and the last column of the chat viewport.
    f.buffer_mut()
        .set_style(area, Style::default().bg(Surface::Ground.color()));
    if app.rail.history.is_some() && (area.width < 28 || area.height < 10) {
        f.render_widget(
            Paragraph::new("History · Esc back").style(theme::ratatui_style(PRIMARY)),
            area,
        );
        return;
    }
    if app.native_chat && area.width >= 28 && area.height >= 10 {
        chrome::draw(f, app, area);
        app.copy_map.managed = true;
        return;
    }
    let input = Composer::new(
        &app.input,
        app.cursor_pos,
        area.width.saturating_sub(6) as usize,
    );
    let input_height = if area.height <= 10 && input.rows.len() == 1 {
        area.height.saturating_sub(8).clamp(1, 2)
    } else {
        (input.rows.len().min(6) as u16 + 2).min(area.height.saturating_sub(2))
    };
    // The activity rail only exists while a response is in flight, and only
    // where there is height to spare. A zero-length constraint renders
    // nothing, so an idle frame is laid out exactly as it was before.
    let rail_height = u16::from(activity_rail_is_visible(
        theme::mode(),
        app.is_responding,
        area.height,
    ));
    let chunks = Layout::vertical([
        Constraint::Length(1), // top status bar
        Constraint::Min(0),    // chat messages
        Constraint::Length(rail_height),
        Constraint::Length(input_height),
        Constraint::Length(1), // bottom hint bar
    ])
    .split(area);

    render_status_bar(f, app, chunks[0]);
    let interactive = !app.show_help
        && !app.show_session_overlay
        && app.input_mode == InputMode::Normal
        && !app.slash_popup_is_open()
        && !app.work_pending()
        && !app.has_pending_cast_confirmation();
    let messages = if interactive {
        app.browser.render_activity(
            f,
            chunks[1],
            app.workspace.timeline.session(),
            app.active_agent
                .and_then(|i| app.agents.get(i))
                .map(|a| a.harness.as_str()),
            &mut app.chat_hits,
        )
    } else {
        app.browser.blur_activity();
        chunks[1]
    };
    render_input(f, app, chunks[3], input);
    render_messages(f, app, messages);
    if rail_height > 0 {
        render_activity_rail(f, app, chunks[2], theme::mode());
    }

    render_hint_bar(f, app, chunks[4]);

    // Slash popup floats just above the input box so it never overlaps the
    // composer. Drawn before help/session overlays so those still take
    // precedence when both would be visible.
    if app.slash_popup_is_open() {
        render_slash_popup(f, app, chunks[3]);
    }

    if app.key_guide {
        chrome::guide(f, app, area);
    } else if app.show_help {
        app.chat_hits.clear();
        render_help_overlay(f, app, f.area());
    }

    if app.input_mode == InputMode::AgentSelect {
        render_agent_select(f, app, area);
    }

    if app.show_session_overlay {
        render_session_overlay(f, app, f.area());
    }
}

fn gallery(f: &mut Frame, app: &mut App, preview: Background) {
    let scene = preview.scene;
    let motion = preview.motion.label();
    let name = if preview.hide_art {
        "No art"
    } else {
        scene.title()
    };
    let palette = preview.palette.label();
    use super::scenes::Scene;
    let area = f.area();
    let width = area.width;
    let bottom = area.bottom() - 1;
    // On short panes use the title row for the scene name and reserve the
    // last row for controls. The background always reaches both side edges.
    let compact = area.height < 10;
    let art = Rect::new(
        area.x,
        area.y + 1,
        width,
        area.height - if compact { 2 } else { 3 },
    );
    let buf = f.buffer_mut();
    buf.set_style(area, Style::default().bg(Surface::Ground.color()));
    let ambient = &mut app.browser.ambient;
    ambient.preview(preview, buf, art);
    let status = if preview == ambient.background {
        "Current"
    } else {
        "Preview"
    };
    let number = if preview.hide_art {
        "No art".to_owned()
    } else {
        format!("{} / {}", scene.index() + 1, Scene::ALL.len())
    };
    let title = if compact {
        let both = format!("{name} · {motion} · {palette}");
        if both.width() <= width as usize {
            both
        } else if width >= 16 {
            format!("{name} {motion}")
        } else {
            name.to_owned()
        }
    } else if width >= 36 {
        format!("Background    {number}    {status}")
    } else if width >= 18 {
        format!("{number}  {status}")
    } else {
        number
    };
    welcome_line(buf, area, area.y, &title, theme::ratatui_style(TEXT_DIM));
    if !compact {
        let label = if width >= 46 {
            format!("‹  {name}  ›    ·    Motion  {motion}    ·    {palette}")
        } else if width >= 25 {
            format!("{name} · {motion} · {palette}")
        } else if width >= 16 {
            format!("{name} {motion}")
        } else {
            name.to_owned()
        };
        welcome_line(
            buf,
            area,
            bottom - 1,
            &label,
            theme::ratatui_style(PRIMARY).bold(),
        );
    }
    let hint = if app.scene_save_failed {
        "Save error".to_owned()
    } else if width >= 72 {
        let toggle = if preview.hide_art {
            "Show art"
        } else {
            "No art"
        };
        format!("←→ Art   ↑↓ Motion   N {toggle}   C Color   Enter Save   Esc Cancel")
    } else if width >= 48 {
        "←→ Art  ↑↓ Motion N Art C Color  Enter Save  Esc".to_owned()
    } else if width >= 32 {
        "←→ Art  ↑↓ FX  N Art  C  ↵  Esc".to_owned()
    } else if width >= 25 {
        "←→ ↑↓  N Art  C  ↵  Esc".to_owned()
    } else if width >= 16 {
        format!("N  C {palette}  Esc")
    } else {
        format!("{motion} Esc")
    };
    welcome_line(buf, area, bottom, &hint, theme::ratatui_style(TEXT));
}

fn render_status_bar(f: &mut Frame, app: &App, area: Rect) {
    let agent = if app.editing_with_agy() {
        "Antigravity · editing"
    } else if app.active_agent_harness() == "agy" {
        "Antigravity · read only"
    } else {
        app.active_agent_label()
    };
    let status = app.chat_status();
    let icon = if app.is_responding {
        SPINNER_FRAMES[app.spinner_frame]
    } else {
        "·"
    };
    let right = format!(" {icon} {status} ");
    let name = truncate_for_width(
        agent,
        (area.width as usize).saturating_sub(right.width() + 3),
    );
    let diagnostics = app.show_diagnostics.then(|| {
        format!(
            "daemon: {} · session: {} · stream: {}",
            app.daemon_status_label(),
            session_id_prefix(app.active_session_id().unwrap_or("none"), 8),
            app.streaming_mode().status_label()
        )
    });
    let project = std::path::Path::new(app.project_label())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(app.project_label());
    let mut spans = vec![
        Span::styled(
            format!("  {name}"),
            theme::ratatui_style(PRIMARY_STRONG).bold(),
        ),
        Span::styled(
            right,
            if status == "Connected" {
                theme::status_style(Status::Ready)
            } else {
                theme::ratatui_style(TEXT_DIM)
            },
        ),
    ];
    let room =
        (area.width as usize).saturating_sub(spans.iter().map(Span::width).sum::<usize>() + 2);
    if room >= 16 {
        let project = truncate_for_width(diagnostics.as_deref().unwrap_or(project), room - 8);
        let pad = room.saturating_sub(project.width() + 6);
        spans.push(Span::styled(
            format!("{}Coven  {project}", " ".repeat(pad)),
            theme::ratatui_style(TEXT_DIM),
        ));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Surface::Card.color())),
        area,
    );
}

/// Rows below which the activity rail is not worth its line.
const MIN_HEIGHT_FOR_ACTIVITY_RAIL: u16 = 12;

/// Cells in the travelling band of the indeterminate progress sweep.
const ACTIVITY_BAND_CELLS: usize = 8;

/// Milliseconds the sweep spends per cell. The chat tick is 120 ms, so this
/// advances the band a few cells per redraw: fast enough to read as motion,
/// slow enough not to strobe.
const SWEEP_MS_PER_CELL: usize = 40;

/// Whether the activity rail earns its row.
///
/// `NoColor` is a hard no, for the same reason as the launcher masthead: the
/// ramp is the entire signal. Without color every cell resolves to the same
/// `Reset` and the rail degrades into a solid wall of blocks that says less
/// than the spinner already in the status bar.
fn activity_rail_is_visible(mode: theme::TerminalMode, is_responding: bool, height: u16) -> bool {
    is_responding && mode != theme::TerminalMode::NoColor && height >= MIN_HEIGHT_FOR_ACTIVITY_RAIL
}

/// Leading edge of the sweep, in cells, for a turn that has run `elapsed`.
/// Wraps every `span_len` cells.
fn sweep_head(elapsed: std::time::Duration, span_len: usize) -> usize {
    if span_len == 0 {
        return 0;
    }
    (elapsed.as_millis() as usize / SWEEP_MS_PER_CELL) % span_len
}

/// How far `cell` sits behind the band's leading edge, or `None` when the
/// cell is outside the band entirely.
fn band_depth(cell: usize, head: usize, band: usize) -> Option<usize> {
    (cell + band)
        .checked_sub(head)
        .filter(|depth| *depth <= band)
}

/// A one-row rail shown only while a response is streaming: the harness, how
/// long the turn has been running, and an indeterminate sweep.
///
/// The sweep is deliberately indeterminate. Nothing in the stream reports a
/// total — token counts are filtered out of harness output upstream — so a
/// determinate bar would be inventing progress it cannot know. A travelling
/// band says "still alive" without claiming to know how far along it is.
///
/// It is driven by `spinner_frame`, which the existing 120 ms tick already
/// advances while responding, so this costs no new wakeups and stops dead
/// when the turn ends.
fn render_activity_rail(f: &mut Frame, app: &App, area: Rect, mode: theme::TerminalMode) {
    let tint = |c: theme::Rgb| theme::ratatui_color_with_mode(c, mode);
    let elapsed = app
        .responding_since
        .map(|since| format_elapsed(since.elapsed()))
        .unwrap_or_default();
    let label = if elapsed.is_empty() {
        format!(" {} ", app.active_agent_harness())
    } else {
        format!(" {} \u{00b7} {elapsed} ", app.active_agent_harness())
    };

    let mut spans = vec![Span::styled(
        label.clone(),
        Style::default().fg(tint(TEXT_DIM)),
    )];

    let track_width = (area.width as usize).saturating_sub(UnicodeWidthStr::width(label.as_str()));
    if track_width > 0 {
        let band = ACTIVITY_BAND_CELLS.min(track_width);
        // The band travels across the track and wraps. Position comes from
        // elapsed time, not `spinner_frame`: the spinner has only ten states,
        // which would quantize the sweep into ten jumps across the whole
        // track. Time is continuous, so the band advances evenly at whatever
        // rate the tick actually redraws.
        let span_len = track_width + band;
        let head = app
            .responding_since
            .map(|since| sweep_head(since.elapsed(), span_len))
            .unwrap_or(0);
        for cell in 0..track_width {
            let color = match band_depth(cell, head, band) {
                Some(depth) => {
                    let t = 1.0 - (depth as f32 / band as f32);
                    tint(theme::brand::PURPLE_1.lerp(theme::brand::PURPLE_3, t))
                }
                None => tint(theme::BORDER_SUBTLE),
            };
            spans.push(Span::styled(
                "─",
                Style::default().fg(color).bg(tint(SURFACE)),
            ));
        }
    }

    let rail = Paragraph::new(Line::from(spans)).style(Style::default().bg(tint(SURFACE)));
    f.render_widget(rail, area);
}

/// Render a turn duration the way a person reads a stopwatch: sub-minute in
/// tenths so short turns still visibly move, minutes and seconds past that.
fn format_elapsed(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{:.1}s", elapsed.as_secs_f32())
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

// A styled Line would recolor the entire row, including the background
// animation. Write only the centered cells belonging to the foreground.
fn welcome_line(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    y: u16,
    text: &str,
    style: Style,
) {
    let width = text.width();
    if width <= usize::from(area.width) {
        let x = area.x + (area.width - width as u16) / 2;
        buffer.set_stringn(x, y, text, width, style);
    }
}

fn visible_message(app: &App, msg: &super::app::ChatMessage) -> bool {
    if msg.startup_notice {
        return false;
    }
    // Routine transport messages stay in diagnostics and exports. Never
    // suppress errors, confirmation prompts or assistant text.
    if !app.show_diagnostics
        && matches!(msg.role, MessageRole::System)
        && (matches!(
            msg.content.as_str(),
            "Connected. Waiting for the reply." | "Session completed."
        ) || msg.content.starts_with("Cast outcome\n  launched  ")
            || (msg.content.starts_with("Starting ") && msg.content.ends_with("...")))
    {
        return false;
    }
    true
}

fn welcome(f: &mut Frame, app: &mut App, area: Rect, inner: Rect) {
    let width = inner.width as usize;
    let heading = match app.chat_status() {
        _ if app.agents.is_empty() => "No agent available",
        "Resume" => "Continue your conversation",
        "Offline" => "Connect to start chatting",
        _ if width < 23 => "Ask Coven",
        _ => "What are we working on?",
    };
    let detail = match app.chat_status() {
        _ if app.agents.is_empty() => "Run coven doctor to check setup.",
        "Offline" => "Run coven daemon start in a terminal.",
        "Resume" => "Send a follow-up or type /new to start fresh.",
        _ if app.active_agent_harness() == "agy" => {
            "Read only · /work <task> requests one edit turn."
        }
        _ if app.active_agent_harness() == "claude" => {
            "Replies stream here. Keep typing to follow up."
        }
        _ => "Ask about this project or describe a task.",
    };
    let heading = if heading.width() <= width {
        heading
    } else {
        "Ask Coven"
    };
    let show_detail = detail.width() <= width && inner.height >= 7;
    let labels = 1 + u16::from(show_detail);
    let space = inner.height - labels;
    let gap = u16::from(space >= 6 && !app.browser.ambient.background.hide_art);
    let padding = space.saturating_sub(9).min(2);
    let available = Rect::new(area.x, inner.y, area.width, space - gap - padding);
    let height = app.browser.ambient.background.art_height(available);
    // Center the artwork and caption as one unit in tall splits.
    let top = inner.y + (space - height - gap) / 2;
    let art = Rect::new(available.x, top, available.width, height);
    let center = art.bottom() + gap;
    let protected = [Rect::new(area.x, center - gap, area.width, labels + gap)];
    let idle = app.input.is_empty()
        && !app.show_help
        && !app.key_guide
        && !app.show_session_overlay
        && app.input_mode == InputMode::Normal
        && !app.work_pending()
        && !app.has_pending_cast_confirmation();
    app.browser
        .ambient
        .draw(f.buffer_mut(), area, art, &protected, idle);
    welcome_line(
        f.buffer_mut(),
        inner,
        center,
        heading,
        theme::ratatui_style(TEXT).bold(),
    );
    if show_detail {
        welcome_line(
            f.buffer_mut(),
            inner,
            center + 1,
            detail,
            theme::ratatui_style(TEXT_DIM),
        );
    }
    app.scroll_offset = 0;
    app.last_bottom = 0;
}

fn render_messages(f: &mut Frame, app: &mut App, area: Rect) {
    let inner = area.inner(Margin::new(if area.width >= 80 { 2 } else { 1 }, 0));
    let width = inner.width as usize;
    if width == 0 {
        return;
    }

    // Build rendered lines from messages
    let mut lines: Vec<Line<'_>> = Vec::new();

    for msg in &app.messages {
        if !visible_message(app, msg) {
            continue;
        }
        // Blank line between messages (except first)
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }

        // Sender header
        let (sender_style, prefix) = match msg.role {
            MessageRole::User => (theme::ratatui_style(USER_LABEL).bold(), "\u{25B6} You"),
            MessageRole::Agent => (theme::ratatui_style(AGENT_LABEL).bold(), ""),
            MessageRole::System => (theme::ratatui_style(PRIMARY).italic(), "\u{2731} "),
            // Tool-activity lines are body-only (no sender header) and dim.
            MessageRole::Tool => (theme::ratatui_style(TEXT_DIM), ""),
        };

        let sender_text = match msg.role {
            MessageRole::User => prefix.to_string(),
            MessageRole::Agent => format!("\u{2736} {}", msg.sender),
            MessageRole::System | MessageRole::Tool => format!("{prefix}{}", msg.content),
        };

        // Count wrapped system and tool rows before slicing the viewport.
        // A long attachment ID otherwise pushes the reply below the last page.
        if matches!(msg.role, MessageRole::Tool | MessageRole::System) {
            for (idx, content_line) in msg.content.lines().enumerate() {
                let prefix = if idx == 0 && matches!(msg.role, MessageRole::System) {
                    "✱ "
                } else {
                    "  "
                };
                for row in textwrap::wrap(&format!("{prefix}{content_line}"), width) {
                    lines.push(Line::styled(row.into_owned(), sender_style));
                }
            }
            continue;
        }

        lines.push(Line::from(Span::styled(sender_text, sender_style)));

        let wrap_width = if width > 4 { width - 2 } else { width };
        match msg.role {
            MessageRole::Agent => {
                let content = if !app.show_diagnostics && msg.sender.eq_ignore_ascii_case("codex") {
                    compact_codex_startup(&msg.content)
                } else {
                    std::borrow::Cow::Borrowed(msg.content.as_str())
                };
                append_agent_content_lines(&mut lines, &content, wrap_width);
            }
            _ => {
                let style = match msg.role {
                    MessageRole::User => theme::ratatui_style(TEXT),
                    _ => theme::ratatui_style(PRIMARY),
                };
                for content_line in msg.content.lines() {
                    if content_line.is_empty() {
                        lines.push(Line::from(""));
                        continue;
                    }
                    for wl in textwrap::wrap(content_line, wrap_width) {
                        lines.push(Line::from(Span::styled(format!("  {wl}"), style)));
                    }
                }
            }
        }
    }

    if app.is_responding && !app.partial_reply.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled(
            format!("✶ {}", app.active_agent_label()),
            theme::ratatui_style(AGENT_LABEL).bold(),
        ));
        append_agent_content_lines(
            &mut lines,
            &app.partial_reply,
            width.saturating_sub(2).max(1),
        );
    }
    if lines.is_empty() && inner.height >= 4 && app.input_mode == InputMode::Normal {
        welcome(f, app, area, inner);
        return;
    }
    let total_lines = lines.len();
    let visible_height = inner.height as usize;

    // Follow a streaming reply only while the previous viewport was at
    // the bottom. A reader who scrolled back keeps their place.
    let bottom = total_lines.saturating_sub(visible_height);
    if app.scroll_offset >= app.last_bottom || app.scroll_offset > bottom {
        app.scroll_offset = bottom;
    }
    app.last_bottom = bottom;

    let visible_lines: Vec<Line<'_>> = lines
        .into_iter()
        .skip(app.scroll_offset)
        .take(visible_height)
        .collect();

    let messages_widget = Paragraph::new(Text::from(visible_lines)).wrap(Wrap { trim: false });

    f.render_widget(messages_widget, inner);

    // Scrollbar
    if total_lines > visible_height {
        let mut scrollbar_state = ScrollbarState::new(total_lines.saturating_sub(visible_height))
            .position(app.scroll_offset);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("\u{2502}"))
                .thumb_symbol("─")
                .track_style(theme::ratatui_style(SCROLL_TRACK))
                .thumb_style(theme::ratatui_style(PRIMARY)),
            area,
            &mut scrollbar_state,
        );
    }
}

// Only fold a recognized leading block. Preserve the transcript for export,
// inspection and /diagnostics, including every unrecognized warning.
pub(super) fn compact_codex_startup(content: &str) -> std::borrow::Cow<'_, str> {
    let mut rest = content;
    let mut summary = String::new();
    // A reconnect can repeat the same startup diagnostic before the reply.
    while let Some((error, tail)) = rest.split_once('\n') {
        let Some((warning, after)) = tail.split_once('\n') else {
            break;
        };
        if !(error.contains(" ERROR rmcp::transport::worker:")
            && error.contains("AuthRequired(")
            && warning.contains(" WARN codex_mcp_startup: MCP server unavailable ")
            && warning.contains("authentication required"))
        {
            break;
        }
        if summary.is_empty() {
            summary.push_str("MCP sign-in required · /diagnostics for details\n");
        }
        rest = after;
    }
    let mut lines = rest.splitn(5, '\n');
    if lines.next().is_some_and(|line| {
        line.starts_with("WARNING: This thread is configured to ask a human for approval.")
            && line.ends_with("immediately rejects approval requests it receives.")
    }) && lines.next().is_some_and(|line| {
        line.trim_start()
            .starts_with("- To review requests yourself,")
    }) && lines.next().is_some_and(|line| {
        line.trim_start()
            .starts_with("- To change the thread's saved reviewer,")
    }) && lines.next().is_some_and(|line| {
        line.trim_start()
            .starts_with("- To disable approval prompts for this and future turns,")
    }) {
        summary
            .push_str("Codex rejects approval requests in this mode · /diagnostics for details\n");
        rest = lines.next().unwrap_or_default();
    }
    if summary.is_empty() {
        return std::borrow::Cow::Borrowed(content);
    }
    summary.push_str(rest);
    std::borrow::Cow::Owned(summary)
}

/// Render an agent message body with light markdown awareness so harness
/// output stays human-readable: code fences become a left-bar code block,
/// `# ` headings stand out, `- `/`* ` bullets keep their marker on the first
/// wrapped line and indent continuations under the text, and runs of blank
/// lines collapse to a single separator.
fn append_agent_content_lines<'a>(lines: &mut Vec<Line<'a>>, content: &str, wrap_width: usize) {
    agent_rows(lines, content, wrap_width, |_, _, _| {});
}

// Report source rows as they are laid out. Gutters, language chips, rules
// and streaming placeholders never become clipboard content.
fn agent_rows<'a>(
    lines: &mut Vec<Line<'a>>,
    content: &str,
    wrap_width: usize,
    record: impl FnMut(std::ops::Range<usize>, usize, bool),
) {
    agent_segment(
        lines,
        content,
        wrap_width,
        record,
        &mut MarkdownState::default(),
        true,
    );
}

// Resume only at a complete source line, preserving fence, syntax and blank
// line state. An unfinished final line can change meaning with the next byte.
#[derive(Clone, Copy, Default)]
struct MarkdownState {
    fenced: bool,
    language: Option<highlight::Lang>,
    tokenizer: highlight::TokenizerState,
    previous_content: bool,
}

fn agent_segment<'a>(
    lines: &mut Vec<Line<'a>>,
    content: &str,
    wrap_width: usize,
    mut record: impl FnMut(std::ops::Range<usize>, usize, bool),
    state: &mut MarkdownState,
    show_open_fence: bool,
) {
    let text_style = theme::ratatui_style(TEXT);
    let dim_style = theme::ratatui_style(TEXT_DIM);
    // Fenced code renders on a lifted surface rather than a bare gutter, so a
    // block reads as one slab instead of bleeding into the prose around it.
    let code_surface = theme::ratatui_color(SURFACE_STRONG);
    let code_text_style = text_style.bg(code_surface);
    let code_gutter_style = dim_style.bg(code_surface);

    let mut in_code_block = state.fenced;
    let mut code_lang = state.language;
    let mut code_state = state.tokenizer;
    let mut last_was_blank = !state.previous_content;

    for raw_line in content.lines() {
        let start = lines.len();
        let line = raw_line.trim_end_matches(['\r']);

        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if !in_code_block {
                // Opening fence — language tag is the first whitespace-delimited
                // word after the backticks (e.g. ```rust, ```ts {filename=…}).
                let tag = trimmed.trim_start_matches('`');
                let first = tag.split_whitespace().next();
                code_lang = first.and_then(highlight::tokenizer_for);
                // Fresh comment/string state per block — never let one block
                // bleed into the next.
                code_state = highlight::TokenizerState::default();
                // The chip shows the author's own tag, not the normalized
                // `Lang` — a ```ts block must not announce itself as JS, and
                // a block with no tokenizer (```toml) still deserves a label.
                if let Some(label) = first.and_then(code_block_label) {
                    lines.push(code_surface_line(
                        vec![
                            Span::styled("  \u{2502} ", code_gutter_style),
                            Span::styled(
                                label,
                                theme::ratatui_style(PRIMARY)
                                    .bg(code_surface)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ],
                        wrap_width,
                        code_surface,
                    ));
                }
            } else {
                code_lang = None;
            }
            in_code_block = !in_code_block;
            // Don't render the fence itself; it carried structure, not text.
            continue;
        }

        if in_code_block {
            let visible = truncate_for_width(line, wrap_width.saturating_sub(4));
            // Code blocks are verbatim — no inline-markdown parsing inside.
            // With a known language tag, hand the visible line to the syntax
            // tokenizer so keywords/strings/numbers/comments pick up brand
            // tints; without one, fall back to a single text-styled span.
            let mut spans = vec![Span::styled("  \u{2502} ", code_gutter_style)];
            if let Some(lang) = code_lang {
                // `highlight` builds each token style from its own semantic
                // token and knows nothing about surfaces, so the background
                // is patched on here — otherwise every keyword and string
                // would punch a transparent hole in the slab.
                spans.extend(
                    highlight::highlight_line(&visible, lang, code_text_style, &mut code_state)
                        .into_iter()
                        .map(|mut span| {
                            span.style = span.style.bg(code_surface);
                            span
                        }),
                );
            } else {
                spans.push(Span::styled(visible, code_text_style));
            }
            lines.push(code_surface_line(spans, wrap_width, code_surface));
            record(start..lines.len(), 4, true);
            last_was_blank = false;
            continue;
        }

        if line.trim().is_empty() {
            if !last_was_blank {
                lines.push(Line::from(""));
                last_was_blank = true;
            }
            continue;
        }
        last_was_blank = false;

        if let Some((level, heading)) = strip_heading_prefix(line) {
            let style = heading_style_for(level);
            let wrap_target = wrap_width.saturating_sub(2).max(1);
            for wl in textwrap::wrap(heading, wrap_target) {
                let mut spans = vec![Span::styled("  ", style)];
                spans.extend(parse_inline_markdown(&wl, style));
                lines.push(Line::from(spans));
            }
            record(start..lines.len(), 2, false);
            continue;
        }

        if is_horizontal_rule(line) {
            // Thematic break: render a full-width dim rule rather than the
            // literal `---`/`***`/`___` run, which otherwise reads as noise
            // or gets mistaken for an unclosed table divider.
            let rule_width = wrap_width.saturating_sub(2).max(1);
            lines.push(Line::from(Span::styled(
                format!("  {}", "\u{2500}".repeat(rule_width)),
                dim_style,
            )));
            continue;
        }

        if let Some(body) = strip_blockquote_prefix(line) {
            // Blockquotes get a dim left bar like code blocks, but their text
            // still flows through inline-markdown parsing and wrapping.
            let bar = "  \u{2502} ";
            let wrap_target = wrap_width.saturating_sub(bar.chars().count()).max(1);
            for wl in textwrap::wrap(body, wrap_target) {
                let mut spans = vec![Span::styled(bar, dim_style)];
                spans.extend(parse_inline_markdown(&wl, dim_style));
                lines.push(Line::from(spans));
            }
            record(start..lines.len(), 4, false);
            continue;
        }

        if let Some((indent, marker, body)) = strip_ordered_prefix(line) {
            // Ordered list: keep the `N.` marker on the first wrapped line and
            // indent continuations under the body, mirroring bullet handling
            // so `1.`/`2.`/`3.` output no longer degrades to plain wrapped text.
            let max_indent = wrap_width.saturating_sub(6) / 3;
            let pad = " ".repeat(indent.min(max_indent));
            let indent_first = format!("  {pad}{marker} ");
            let indent_cont = format!("  {pad}{} ", " ".repeat(marker.chars().count()));
            let wrap_target = wrap_width
                .saturating_sub(indent_first.chars().count())
                .max(1);
            let mut wrapped = textwrap::wrap(body, wrap_target).into_iter();
            if let Some(first) = wrapped.next() {
                let mut spans = vec![Span::styled(indent_first.clone(), text_style)];
                spans.extend(parse_inline_markdown(&first, text_style));
                lines.push(Line::from(spans));
            }
            for cont in wrapped {
                let mut spans = vec![Span::styled(indent_cont.clone(), text_style)];
                spans.extend(parse_inline_markdown(&cont, text_style));
                lines.push(Line::from(spans));
            }
            record(start..lines.len(), 2, false);
            continue;
        }

        if let Some((indent, marker, body)) = strip_bullet_prefix(line) {
            // Preserve the source indent so nested bullets stay visually
            // distinct, but clamp it so very deep nesting still leaves the
            // body at least two thirds of the row on narrow terminals.
            let max_indent = wrap_width.saturating_sub(6) / 3;
            let pad = " ".repeat(indent.min(max_indent));
            let indent_first = format!("  {pad}{marker}");
            let indent_cont = format!("  {pad}  ");
            let wrap_target = wrap_width
                .saturating_sub(indent_first.chars().count())
                .max(1);
            let mut wrapped = textwrap::wrap(body, wrap_target).into_iter();
            if let Some(first) = wrapped.next() {
                let mut spans = vec![Span::styled(indent_first.clone(), text_style)];
                spans.extend(parse_inline_markdown(&first, text_style));
                lines.push(Line::from(spans));
            }
            for cont in wrapped {
                let mut spans = vec![Span::styled(indent_cont.clone(), text_style)];
                spans.extend(parse_inline_markdown(&cont, text_style));
                lines.push(Line::from(spans));
            }
            record(start..lines.len(), indent_first.width(), false);
            continue;
        }

        if is_table_row(line) {
            // Tables only survive when cell alignment is preserved; wrapping
            // a row fragments the pipes and trashes the columns. Truncate
            // with `\u{2026}` so the row stays on one visual line — losing
            // the right edge is far easier to read than losing the columns.
            // Table cells render verbatim (no inline parsing) so `|`, `*`,
            // and `` ` `` inside cells stay literal.
            let body = line.trim_end();
            let visible_budget = wrap_width.saturating_sub(2).max(1);
            let visible = truncate_for_width(body, visible_budget);
            lines.push(Line::from(Span::styled(format!("  {visible}"), text_style)));
            record(start..lines.len(), 2, false);
            continue;
        }

        let wrap_target = wrap_width.saturating_sub(2).max(1);
        for wl in textwrap::wrap(line, wrap_target) {
            let mut spans = vec![Span::styled("  ", text_style)];
            spans.extend(parse_inline_markdown(&wl, text_style));
            lines.push(Line::from(spans));
        }
        record(start..lines.len(), 2, false);
    }

    *state = MarkdownState {
        fenced: in_code_block,
        language: code_lang,
        tokenizer: code_state,
        previous_content: !last_was_blank,
    };
    if show_open_fence && in_code_block {
        // A fence opened mid-stream and hasn't closed yet; leave a subtle
        // marker so the reader knows the code block is still flowing.
        lines.push(code_surface_line(
            vec![Span::styled("  \u{2502} \u{2026}", code_gutter_style)],
            wrap_width,
            code_surface,
        ));
    }
}

/// Pad a fenced-code row with surface-colored blanks out to `wrap_width` so
/// the block renders as one continuous slab. Without the pad, ratatui paints
/// the background only as far as the glyphs reach and the block's right edge
/// follows the ragged shape of the code.
fn code_surface_line<'a>(
    mut spans: Vec<Span<'a>>,
    wrap_width: usize,
    surface: ratatui::style::Color,
) -> Line<'a> {
    let used: usize = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    if used < wrap_width {
        spans.push(Span::styled(
            " ".repeat(wrap_width - used),
            Style::default().bg(surface),
        ));
    }
    Line::from(spans)
}

/// Normalize an author-supplied fence tag into a short ALL-CAPS chip label.
///
/// The tag arrives verbatim from model output, so it is untrusted: anything
/// outside a conservative identifier set is rejected rather than rendered,
/// and the result is length-capped so a long tag cannot eat the row.
fn code_block_label(tag: &str) -> Option<String> {
    const MAX_LABEL_CHARS: usize = 12;
    let accepted =
        |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '#' | '.' | '_');
    if tag.is_empty() || tag.chars().count() > MAX_LABEL_CHARS || !tag.chars().all(accepted) {
        return None;
    }
    Some(tag.to_ascii_uppercase())
}

/// Map a heading level (1..=4) to a distinct style so the visual hierarchy
/// reads cleanly even when the terminal can't render the brand purple
/// (NoColor / piped output). Modifier mix carries the hierarchy on its own:
/// H1 is bold + underlined, H2 is bold, H3 is bold + italic, H4 is italic.
fn heading_style_for(level: u8) -> Style {
    match level {
        1 => theme::ratatui_style(PRIMARY).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        2 => theme::ratatui_style(PRIMARY).add_modifier(Modifier::BOLD),
        3 => theme::ratatui_style(PRIMARY_STRONG).add_modifier(Modifier::BOLD | Modifier::ITALIC),
        _ => theme::ratatui_style(TEXT_DIM).add_modifier(Modifier::ITALIC),
    }
}

fn strip_heading_prefix(line: &str) -> Option<(u8, &str)> {
    for (prefix, level) in [("#### ", 4u8), ("### ", 3), ("## ", 2), ("# ", 1)] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some((level, rest));
        }
    }
    None
}

fn strip_bullet_prefix(line: &str) -> Option<(usize, &'static str, &str)> {
    let trimmed = line.trim_start();
    let indent = leading_whitespace_columns(line, line.len() - trimmed.len());
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return Some((indent, "\u{2022} ", rest));
    }
    if let Some(rest) = trimmed.strip_prefix("* ") {
        return Some((indent, "\u{2022} ", rest));
    }
    None
}

/// Ordered-list detection: a run of ASCII digits followed by `.` or `)` and a
/// space (e.g. `1. `, `12) `). Returns the source indent, the normalized
/// `N.` marker (owned via the caller reusing the slice), and the body. The
/// marker keeps the author's number so `3. ` stays `3.` rather than being
/// renumbered.
fn strip_ordered_prefix(line: &str) -> Option<(usize, String, &str)> {
    let trimmed = line.trim_start();
    let indent = leading_whitespace_columns(line, line.len() - trimmed.len());
    let digits_end = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 || digits_end > 9 {
        return None;
    }
    let after_digits = &trimmed[digits_end..];
    let sep = after_digits.as_bytes().first().copied();
    if sep != Some(b'.') && sep != Some(b')') {
        return None;
    }
    let rest = &after_digits[1..];
    let body = rest.strip_prefix(' ')?;
    let marker = format!("{}.", &trimmed[..digits_end]);
    Some((indent, marker, body))
}

/// Blockquote detection: a leading `> ` (after any indent). Returns the quoted
/// body with the marker stripped. A bare `>` with no following space is
/// treated as an empty quoted line.
fn strip_blockquote_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("> ") {
        return Some(rest);
    }
    if trimmed == ">" {
        return Some("");
    }
    None
}

/// Horizontal-rule detection: a line made only of three or more `-`, `*`, or
/// `_` characters (optionally space-separated), per commonmark thematic
/// breaks. Excludes table dividers, which start with `|`.
fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        match ch {
            '-' | '*' | '_' => {
                if let Some(m) = marker {
                    if m != ch {
                        return false;
                    }
                } else {
                    marker = Some(ch);
                }
                count += 1;
            }
            ' ' => {}
            _ => return false,
        }
    }
    count >= 3
}

fn leading_whitespace_columns(line: &str, byte_len: usize) -> usize {
    line[..byte_len]
        .chars()
        .map(|ch| match ch {
            '\t' => 4,
            ' ' => 1,
            _ => ch.width().unwrap_or(1),
        })
        .sum()
}

/// Lines beginning with `|` (after any leading indent) look like markdown
/// table rows. They have to render unwrapped so column boundaries survive;
/// wrapping at width turns the table into pipe-and-dash spaghetti.
fn is_table_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

/// Walk a single line of text and split it into styled spans so common
/// markdown inline markers — `` `code` ``, `**bold**`, `*italic*`, and
/// `[text](url)` links — render with the right modifier instead of leaving their literal
/// punctuation in the chat. The parser is intentionally lite: it never
/// nests across lines, ignores escapes, and only treats `*`/`**` as
/// emphasis when the marker is hugging a non-whitespace char (so
/// arithmetic like `2 * 3 * 4` and casual mentions of asterisks survive
/// as literal text). Inline `` ` `` always wins over `*` so a paragraph
/// like `` `*foo*` `` renders as inline code, not as code-then-italic.
pub(super) fn parse_inline_markdown<'a>(text: &str, default_style: Style) -> Vec<Span<'a>> {
    let mut spans: Vec<Span<'a>> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;

    while i < text.len() {
        let rest = &text[i..];

        if let Some(byte) = rest.as_bytes().first() {
            if *byte == b'`' {
                if let Some(end) = rest[1..].find('`') {
                    flush_inline_buf(&mut spans, &mut buf, default_style);
                    let body = rest[1..1 + end].to_string();
                    let code_style = theme::ratatui_style(TEXT_DIM).add_modifier(Modifier::ITALIC);
                    spans.push(Span::styled(body, code_style));
                    i += 1 + end + 1;
                    continue;
                }
            }

            if *byte == b'[' {
                // Inline link `[text](url)`: render the visible `text` in the
                // default style and append the URL dimmed in parentheses so
                // the destination stays visible but de-emphasized. Falls back
                // to literal text if the shape doesn't fully close.
                if let Some(close_text) = rest[1..].find(']') {
                    let after_text = &rest[1 + close_text + 1..];
                    if let Some(url_part) = after_text.strip_prefix('(') {
                        if let Some(close_url) = url_part.find(')') {
                            let label = &rest[1..1 + close_text];
                            let url = &url_part[..close_url];
                            if !label.is_empty() && !url.is_empty() {
                                flush_inline_buf(&mut spans, &mut buf, default_style);
                                let link_style = default_style.add_modifier(Modifier::UNDERLINED);
                                spans.push(Span::styled(label.to_string(), link_style));
                                let url_style = theme::ratatui_style(TEXT_DIM);
                                spans.push(Span::styled(format!(" ({url})"), url_style));
                                i += 1 + close_text + 1 + 1 + close_url + 1;
                                continue;
                            }
                        }
                    }
                }
            }

            if let Some(after) = rest.strip_prefix("**") {
                let opens_on_word = after
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace() && c != '*');
                if opens_on_word {
                    if let Some(end) = after.find("**") {
                        let body = &after[..end];
                        let closes_on_word =
                            body.chars().next_back().is_some_and(|c| !c.is_whitespace());
                        if closes_on_word {
                            flush_inline_buf(&mut spans, &mut buf, default_style);
                            let bold = default_style.add_modifier(Modifier::BOLD);
                            spans.push(Span::styled(body.to_string(), bold));
                            i += 2 + end + 2;
                            continue;
                        }
                    }
                }
            }

            if *byte == b'*' && !rest.starts_with("**") {
                let after = &rest[1..];
                let opens_on_word = after
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace() && c != '*');
                if opens_on_word {
                    // Find the next single `*` (not `**`) whose preceding char
                    // is non-whitespace — that's the closing marker per
                    // commonmark-ish emphasis rules.
                    let mut search_at = 0usize;
                    let mut found: Option<usize> = None;
                    while let Some(p) = after[search_at..].find('*') {
                        let abs = search_at + p;
                        let body = &after[..abs];
                        let last_ok = body.chars().next_back().is_some_and(|c| !c.is_whitespace());
                        let not_double = after.as_bytes().get(abs + 1) != Some(&b'*');
                        if last_ok && not_double {
                            found = Some(abs);
                            break;
                        }
                        search_at = abs + 1;
                    }
                    if let Some(end) = found {
                        flush_inline_buf(&mut spans, &mut buf, default_style);
                        let italic = default_style.add_modifier(Modifier::ITALIC);
                        spans.push(Span::styled(after[..end].to_string(), italic));
                        i += 1 + end + 1;
                        continue;
                    }
                }
            }
        }

        // Literal character — including any opener that didn't pair off.
        let ch = rest.chars().next().expect("rest is non-empty here");
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush_inline_buf(&mut spans, &mut buf, default_style);
    spans
}

fn flush_inline_buf<'a>(spans: &mut Vec<Span<'a>>, buf: &mut String, style: Style) {
    if !buf.is_empty() {
        spans.push(Span::styled(std::mem::take(buf), style));
    }
}

// Use the same cell breaks for drawing and moving the caret. The
// viewport follows the caret even when a long prompt wraps after resize.
struct Composer<'a> {
    rows: Vec<&'a str>,
    caret: (usize, usize),
}
impl<'a> Composer<'a> {
    fn new(input: &'a str, cursor: usize, width: usize) -> Self {
        let (mut start, mut col) = (0, 0);
        let mut rows = Vec::new();
        let mut caret = (0, 0);
        use unicode_segmentation::UnicodeSegmentation;
        for (i, ch) in input.grapheme_indices(true) {
            let w = ch.width();
            if col + w > width && w > 0 {
                rows.push(&input[start..i]);
                start = i;
                col = 0;
            }
            if (i..i + ch.len()).contains(&cursor) {
                caret = (rows.len(), col);
            }
            if ch == "\n" || ch == "\r\n" {
                rows.push(&input[start..i]);
                start = i + ch.len();
                col = 0;
            } else {
                col += w;
            }
        }
        if cursor == input.len() {
            caret = (rows.len(), col);
        }
        rows.push(&input[start..]);
        Self { rows, caret }
    }
}

fn render_input(f: &mut Frame, app: &App, area: Rect, input: Composer<'_>) {
    f.render_widget(
        Block::default().style(Style::default().bg(Surface::Card.color())),
        area,
    );
    let top = area.y + u16::from(area.height >= 3);
    let n = area.height.saturating_sub(2).max(1) as usize;
    let first = (input.caret.0 + 1).saturating_sub(n);
    f.render_widget(
        Line::styled("  ›", theme::ratatui_style(PRIMARY).bold()),
        Rect::new(area.x, top, 3, 1),
    );
    if app.input.is_empty() {
        let hint = if app.work_pending() || app.has_pending_cast_confirmation() {
            "Type your decision"
        } else if app.is_responding {
            "Draft your next message"
        } else if app
            .messages
            .iter()
            .any(|m| matches!(m.role, MessageRole::User))
        {
            "Ask a follow-up"
        } else {
            "Type a message"
        };
        f.render_widget(
            Line::styled(hint, theme::ratatui_style(DIM)),
            Rect::new(area.x + 4, top, area.width - 5, 1),
        );
    } else {
        for (i, row) in input.rows.iter().skip(first).take(n).enumerate() {
            f.render_widget(
                Line::styled(*row, theme::ratatui_style(TEXT)),
                Rect::new(area.x + 4, top + i as u16, area.width - 5, 1),
            );
        }
    }
    if !app.show_help
        && !app.show_session_overlay
        && app.input_mode == InputMode::Normal
        && !app.browser.activity_focused()
    {
        f.set_cursor_position((
            area.x + 4 + input.caret.1 as u16,
            top + (input.caret.0 - first) as u16,
        ));
    }
}

pub(super) fn shortcut(text: &str) -> Line<'_> {
    let (key, label) = text.split_once(' ').unwrap_or((text, ""));
    Line::from(vec![
        Span::styled(key, theme::ratatui_style(HINT_KEY).bold()),
        Span::styled(format!(" {label}"), theme::ratatui_style(HINT_LABEL)),
    ])
}

fn render_hint_bar(f: &mut Frame, app: &mut App, area: Rect) {
    if !app.show_help
        && !app.show_session_overlay
        && !app.slash_popup_is_open()
        && app.input_mode == InputMode::Normal
    {
        if app.browser.activity_focused() {
            f.render_widget(
                Line::styled(
                    "  ↑↓ Select   Enter Inspect   Esc Chat",
                    theme::ratatui_style(TEXT),
                ),
                area,
            );
            return;
        }
        let idle = app.can_pick_agent();
        let compact = area.width < 39;
        let mut x = area.x + if compact { 1 } else { 2 };
        let mut button = |text: &str, action: Option<ChatAction>| {
            let width = text.width() as u16;
            if x + width > area.right() {
                return;
            }
            let r = Rect::new(x, area.y, width, 1);
            if let Some(action) = action {
                app.chat_hits.push((r, action));
            }
            f.render_widget(shortcut(text), r);
            x += width + if compact { 1 } else { 3 };
        };
        if app.is_responding && app.input.is_empty() {
            button("Esc Stop", Some(ChatAction::Stop));
            button(
                "F3 Sessions",
                Some(ChatAction::Key(crossterm::event::KeyCode::F(3))),
            );
            return;
        }
        if idle {
            if app.input.is_empty() {
                if app.agents.len() > 1 {
                    button("Tab Agent", Some(ChatAction::Agents));
                }
            } else {
                button("Enter Send", None);
            }
            button(
                if compact { "F2 Repo" } else { "F2 GitHub" },
                Some(ChatAction::Browse),
            );
            button(
                "F3 Sessions",
                Some(ChatAction::Key(crossterm::event::KeyCode::F(3))),
            );
            if app.input.is_empty() {
                button("F4 Art", Some(ChatAction::Background));
            }
            return;
        }
    }
    let hints = hint_bar_spans(app);
    let hint_line = Paragraph::new(Line::from(hints)).style(
        Style::default()
            .bg(Surface::Ground.color())
            .fg(theme::ratatui_color(HINT_LABEL)),
    );
    f.render_widget(hint_line, area);
}

/// State-driven hint bar. The composer's bottom row changes based on what
/// the user can usefully press right now — the slash popup, agent picker,
/// session/help overlay, a pending Cast confirmation, or a live session
/// each get their own hint set so first-time users discover the surface
/// area faster than a single static example would let them.
fn hint_bar_spans<'a>(app: &App) -> Vec<Span<'a>> {
    fn key(label: &str) -> Span<'static> {
        Span::styled(label.to_string(), theme::ratatui_style(HINT_KEY).bold())
    }
    fn label(text: &str) -> Span<'static> {
        Span::styled(text.to_string(), theme::ratatui_style(HINT_LABEL))
    }
    fn separator() -> Span<'static> {
        Span::styled("  ", theme::ratatui_style(HINT_LABEL))
    }

    if app.input_mode == InputMode::AgentSelect {
        return Vec::new();
    }

    if app.show_session_overlay {
        return vec![
            label(" "),
            key("r"),
            label(" refresh"),
            separator(),
            key("Esc"),
            label(" close"),
        ];
    }

    if app.show_help {
        return vec![label(" "), key("Esc"), label(" close help")];
    }

    if app.slash_popup_is_open() {
        return vec![
            label(" "),
            key("Tab"),
            label(" complete"),
            separator(),
            key("\u{2191}\u{2193}"),
            label(" pick"),
            separator(),
            key("Enter"),
            label(" run"),
            separator(),
            key("Esc"),
            label(" close"),
        ];
    }

    if let Some(session_id) = app.pending_sacrifice_target() {
        return vec![
            label(" "),
            key("sacrifice"),
            label(" / "),
            key("reject"),
            label(" pending sacrifice of session "),
            key(&session_id_prefix(session_id, 12)),
        ];
    }

    if app.work_pending() {
        return vec![label(" Review one turn · "), key("Esc"), label(" cancel")];
    }
    if app.drafting_follow_up() {
        return vec![
            label(" Follow-up · "),
            key("Enter"),
            label(" send · "),
            key("Esc"),
            label(" discard"),
        ];
    }
    if app.has_pending_cast_confirmation() {
        return vec![
            label(" "),
            key("accept"),
            label(" / "),
            key("reject"),
            label(" pending Cast confirmation"),
        ];
    }

    if app.is_responding {
        return vec![label("  Draft held · Send after reply")];
    }
    vec![
        label("  "),
        key("Enter"),
        label(" Send input"),
        separator(),
        key("Esc"),
        label(" Stop"),
    ]
}

fn render_help_overlay(f: &mut Frame, app: &mut App, area: Rect) {
    let mut help_items = vec![
        (
            "Basics",
            vec![
                ("/help, /h", "Toggle this help overlay"),
                ("Shift+Tab", "Browse session activity when visible"),
                ("/clear, /cls", "Clear chat history"),
                ("/exit, /quit, /q", "Exit Coven chat"),
                ("/export", "Save conversation to ~/.coven/exports/"),
                ("/browser, F2", "Open the terminal browser"),
                ("/background, F4", "Choose artwork and motion"),
                ("/browser review", "Inspect this session and its changes"),
                ("/palette", "Toggle this command palette"),
            ],
        ),
        (
            "Agents",
            vec![
                ("/agent", "Open agent picker"),
                ("/agent <name>", "Switch to named agent"),
            ],
        ),
        (
            "System",
            vec![
                ("/doctor", "Show setup checks inline"),
                ("/daemon", "Show daemon status inline"),
            ],
        ),
        (
            "Sessions",
            vec![
                if app.native_chat {
                    ("/sessions, F3", "Browse sessions, chats and profiles")
                } else {
                    ("/sessions", "Browse daemon sessions")
                },
                (
                    "/workspace, Ctrl+G",
                    "Inspect reply footnotes · Esc returns",
                ),
                ("/attach <id>", "Attach to daemon session"),
                ("/run <harness> <prompt>", "Launch via daemon"),
                ("/kill [id]", "Ask daemon to kill a live session"),
            ],
        ),
        (
            "Output",
            vec![
                ("/stream", "Toggle live agent streaming (persisted)"),
                ("/stream on|off", "Force live or batched output"),
                ("/stream status", "Show current streaming mode"),
            ],
        ),
        (
            "Keys",
            vec![
                ("Tab", "Complete the highlighted slash suggestion"),
                ("Up / Down", "Browse history or the slash popup"),
                ("Esc", "Cancel popup, input, or running session"),
                ("Ctrl+C", "Clear draft; else cancel, twice to exit"),
                ("Ctrl+L", "Clear the visible transcript"),
                ("Ctrl+D", "Exit Coven chat"),
            ],
        ),
    ];

    let mut lines: Vec<Line<'_>> = Vec::new();
    lines.push(Line::from(""));

    if app.home.enabled {
        help_items.insert(
            0,
            (
                "Coven Home",
                vec![
                    (
                        "Tab / Shift+Tab",
                        "Focus chat controls, then arrows and Enter",
                    ),
                    ("F5 then 1–4", "Familiar, file, harness or dictation"),
                    ("Alt+F / Alt+H", "Visual profile / harness"),
                    ("Alt+M / Alt+D", "Change signal / dictate a draft"),
                    ("Alt+A / Alt+P", "Stage project path / preview"),
                    ("F6 / F8", "Rail / settings"),
                    ("F10", "Set up or review familiar Orders"),
                    ("Space / o", "Toggle project / show one"),
                    ("Alt+N", "Start a new conversation with confirmation"),
                ],
            ),
        );
    }
    for (section, commands) in &help_items {
        lines.push(Line::from(Span::styled(
            format!("  {section}"),
            theme::ratatui_style(PRIMARY_STRONG).bold(),
        )));
        for (cmd, desc) in commands {
            lines.push(Line::from(vec![
                Span::styled(format!("    {cmd:<22}"), theme::ratatui_style(PRIMARY)),
                Span::styled(*desc, theme::ratatui_style(TEXT)),
            ]));
        }
        lines.push(Line::from(""));
    }

    // Size the overlay to its content so the whole list — including the Keys
    // section that used to clip — shows on a tall terminal. 72 cols keeps the
    // widest "cmd  description" row on one line (no wrap), so the logical line
    // count matches display rows and the scroll math stays exact.
    let overlay_width = 72u16.min(area.width.saturating_sub(4)).max(1);
    let content_len = lines.len() as u16;
    let max_overlay_height = area.height.saturating_sub(2).max(3);
    let overlay_height = (content_len + 2).min(max_overlay_height);
    let x = (area.width.saturating_sub(overlay_width)) / 2;
    let y = (area.height.saturating_sub(overlay_height)) / 2;
    let popup_area = Rect::new(x, y, overlay_width, overlay_height);

    // When the terminal is too short for the full list, let Up/Down/PageUp/
    // PageDown scroll it. Clamp the offset to the last page so over-scroll
    // can't push the content entirely out of view.
    let inner_height = overlay_height.saturating_sub(2);
    let max_scroll = content_len.saturating_sub(inner_height);
    app.help_scroll = app.help_scroll.min(max_scroll);

    f.render_widget(Clear, popup_area);

    let help_block = Block::default()
        .title(Span::styled(
            " \u{2731} Coven Commands ",
            theme::ratatui_style(PRIMARY).bold(),
        ))
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_style(theme::ratatui_style(PRIMARY))
        .style(Style::default().bg(theme::ratatui_color(SURFACE)));

    let help_widget = Paragraph::new(Text::from(lines))
        .block(help_block)
        .wrap(Wrap { trim: false })
        .scroll((app.help_scroll, 0));

    f.render_widget(help_widget, popup_area);
}

fn render_agent_select(f: &mut Frame, app: &mut App, area: Rect) {
    let popup = area.inner(Margin::new(
        area.width.saturating_sub(44) / 2,
        area.height.saturating_sub(app.agents.len() as u16 + 4) / 2,
    ));
    f.render_widget(Clear, popup);
    f.render_widget(
        Block::default().style(Style::default().bg(theme::ratatui_color(SURFACE))),
        popup,
    );
    app.chat_hits.clear();
    let room = popup.height.saturating_sub(3) as usize;
    let start = (app.agent_select_index + 1).saturating_sub(room);
    let row = |i| Rect::new(popup.x, popup.y + i, popup.width, 1);
    f.render_widget(
        Line::styled(
            "  Choose an agent",
            theme::ratatui_style(PRIMARY_STRONG).bold(),
        ),
        row(0),
    );
    for (n, (idx, agent)) in app
        .agents
        .iter()
        .enumerate()
        .skip(start)
        .take(room)
        .enumerate()
    {
        let r = row(2 + n as u16);
        let selected = idx == app.agent_select_index;
        let mode = if !agent.available {
            "unavailable"
        } else if agent.harness == "agy" {
            "live · read only"
        } else if agent.harness == "claude" {
            "live session"
        } else if agent.supports_chat_resume {
            "resumes each turn"
        } else {
            "single turn"
        };
        let style = if selected {
            theme::ratatui_style(TEXT)
                .bold()
                .bg(theme::ratatui_color(SURFACE_STRONG))
        } else {
            theme::ratatui_style(TEXT_DIM)
        };
        let mark = if selected { "›" } else { " " };
        f.render_widget(
            Line::styled(
                format!(
                    " {mark} {}  ·  {mode}",
                    if agent.harness == "agy" {
                        if r.width < 38 {
                            "agy"
                        } else {
                            "Antigravity"
                        }
                    } else {
                        &agent.label
                    }
                ),
                style,
            ),
            r,
        );
        if agent.available {
            app.chat_hits.push((r, ChatAction::Choose(idx)));
        }
    }
    f.render_widget(
        Line::styled(
            "  ↑↓ Move   Enter Select   Esc Back",
            theme::ratatui_style(DIM),
        ),
        row(popup.height - 1),
    );
}

fn render_session_overlay(f: &mut Frame, app: &App, area: Rect) {
    let overlay_width = 80u16.min(area.width.saturating_sub(4));
    let overlay_height = 18u16.min(area.height.saturating_sub(4));
    let x = (area.width.saturating_sub(overlay_width)) / 2;
    let y = (area.height.saturating_sub(overlay_height)) / 2;
    let popup_area = Rect::new(x, y, overlay_width, overlay_height);

    f.render_widget(Clear, popup_area);

    let mut lines: Vec<Line<'_>> = vec![
        Line::from(Span::styled(
            "  Sessions",
            theme::ratatui_style(PRIMARY_STRONG).bold(),
        )),
        Line::from(Span::styled(
            "  /attach <id> to follow, /kill <id> to stop, r refresh, Esc close",
            theme::ratatui_style(DIM),
        )),
        Line::from(""),
    ];

    if app.sessions.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No active sessions returned by the daemon.",
            theme::ratatui_style(DIM),
        )));
    } else {
        // Compute the composite key of the chat's active session (same
        // shape as `collapse_sessions_by_conversation` uses) so the
        // active-marker matches the same grouping a colliding
        // conversation_id across projects/harnesses can't trip.
        let active_key: Option<(&str, &str, &str)> = app.active_session_id().and_then(|active| {
            app.sessions
                .iter()
                .find(|session| session.id == active)
                .and_then(|session| {
                    session.conversation_id.as_deref().map(|conv| {
                        (
                            session.project_root.as_str(),
                            session.harness.as_str(),
                            conv,
                        )
                    })
                })
        });
        for &(representative_index, turn_count) in app.session_overlay_entries.iter().take(10) {
            let rep = &app.sessions[representative_index];
            // A row is "active" if the chat's active_session_id belongs
            // to it: either via shared composite `(project_root,
            // harness, conversation_id)` key (group) or matching the
            // singleton's own id.
            let is_active = match rep.conversation_id.as_deref() {
                Some(conv) => {
                    active_key == Some((rep.project_root.as_str(), rep.harness.as_str(), conv))
                }
                None => app.active_session_id() == Some(rep.id.as_str()),
            };
            let marker = if is_active { ">" } else { " " };
            // Badge is a fixed 4-char field (" 2t ", "12t ", "99+t",
            // "    ") so the columns to the right stay aligned even
            // when a single conversation accumulates a lot of turns.
            let turn_badge = match turn_count {
                0 | 1 => "    ".to_string(),
                2..=99 => format!("{turn_count:>2}t "),
                _ => "99+t".to_string(),
            };
            lines.push(Line::from(vec![
                Span::styled(format!(" {marker} "), theme::ratatui_style(PRIMARY)),
                Span::styled(
                    format!("{:<8}", rep.status),
                    theme::status_style(Status::Ready),
                ),
                Span::styled(format!(" {:<7} ", rep.harness), theme::ratatui_style(DIM)),
                Span::styled(turn_badge, theme::ratatui_style(DIM)),
                Span::styled(
                    session_id_prefix(&rep.id, 12),
                    theme::ratatui_style(PRIMARY),
                ),
                Span::styled("  ", theme::ratatui_style(DIM)),
                Span::styled(
                    truncate_for_width(&rep.title, popup_area.width.saturating_sub(40) as usize),
                    theme::ratatui_style(TEXT),
                ),
            ]));
        }
    }

    let block = Block::default()
        .title(Span::styled(
            " daemon session overlay ",
            theme::ratatui_style(PRIMARY).bold(),
        ))
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_style(theme::ratatui_style(PRIMARY))
        .style(Style::default().bg(theme::ratatui_color(SURFACE_STRONG)));

    let overlay = Paragraph::new(Text::from(lines))
        .block(block)
        .wrap(Wrap { trim: false });
    f.render_widget(overlay, popup_area);
}

/// One row in the `/sessions` overlay. Either a singleton session (legacy
/// one-off `coven run`-style launches) or a group of N chat turns that all
/// share the same conversation_id — collapsed into a single representative
/// row so the overlay isn't flooded after a long chat.
#[cfg(test)]
enum SessionOverlayEntry<'a> {
    Group {
        rep: &'a crate::store::SessionRecord,
        turn_count: usize,
    },
    Singleton {
        session: &'a crate::store::SessionRecord,
    },
}

/// Collapse sessions that share a conversation into a single entry per
/// conversation, keyed on the FIRST session encountered (callers pass
/// daemon-listed sessions in `created_at DESC` order, so the first per
/// conversation is the most recent turn). Sessions without a
/// `conversation_id` pass through as singletons.
///
/// The grouping key is the composite `(project_root, harness,
/// conversation_id)` rather than `conversation_id` alone. The chat
/// generates UUIDs which won't realistically collide across projects
/// or harnesses, but `conversation_id` is a caller-supplied opaque
/// string — a buggy or malicious client could send the same value
/// from two different projects (or two different harnesses in the
/// same chat) and otherwise watch the overlay merge unrelated rows
/// into a single entry. Composite key makes that misuse harmless.
///
/// Test-only reference implementation of the grouping rules. Production uses
/// the cached index form below, rebuilt when `App::sessions` changes.
#[cfg(test)]
fn collapse_sessions_by_conversation(
    sessions: &[crate::store::SessionRecord],
) -> Vec<SessionOverlayEntry<'_>> {
    use std::collections::{HashMap, HashSet};
    type GroupKey<'a> = (&'a str, &'a str, &'a str);
    fn key_of(session: &crate::store::SessionRecord) -> Option<GroupKey<'_>> {
        session.conversation_id.as_deref().map(|conv| {
            (
                session.project_root.as_str(),
                session.harness.as_str(),
                conv,
            )
        })
    }
    let mut counts: HashMap<GroupKey<'_>, usize> = HashMap::new();
    for session in sessions {
        if let Some(key) = key_of(session) {
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    let mut seen: HashSet<GroupKey<'_>> = HashSet::new();
    let mut entries: Vec<SessionOverlayEntry<'_>> = Vec::new();
    for session in sessions {
        match key_of(session) {
            Some(key) => {
                if seen.insert(key) {
                    entries.push(SessionOverlayEntry::Group {
                        rep: session,
                        turn_count: counts.get(&key).copied().unwrap_or(1),
                    });
                }
            }
            None => entries.push(SessionOverlayEntry::Singleton { session }),
        }
    }
    entries
}

pub(super) fn collapse_session_overlay_indices(
    sessions: &[crate::store::SessionRecord],
) -> Vec<(usize, usize)> {
    use std::collections::{HashMap, HashSet};
    type GroupKey<'a> = (&'a str, &'a str, &'a str);
    fn key_of(session: &crate::store::SessionRecord) -> Option<GroupKey<'_>> {
        session.conversation_id.as_deref().map(|conversation_id| {
            (
                session.project_root.as_str(),
                session.harness.as_str(),
                conversation_id,
            )
        })
    }
    let mut counts: HashMap<GroupKey<'_>, usize> = HashMap::new();
    for session in sessions {
        if let Some(key) = key_of(session) {
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        match key_of(session) {
            Some(key) if seen.insert(key) => entries.push((index, counts[&key])),
            Some(_) => {}
            None => entries.push((index, 1)),
        }
    }
    entries
}

/// Floating slash-command autocomplete. Anchored just above the input area so
/// it acts like a dropdown attached to the composer. Drawn after the input is
/// painted (so the popup never overlaps the cursor) and before the help and
/// session overlays so those can still steal focus visually.
fn render_slash_popup(f: &mut Frame, app: &App, input_area: Rect) {
    let suggestions = app.slash_suggestions();
    if suggestions.is_empty() {
        return;
    }

    // Show up to 8 rows; chrome adds the border (2) so the visible row count
    // is the popup height minus 2.
    let visible_rows = suggestions.len().min(5) as u16;
    let popup_height = visible_rows.saturating_add(2);
    // Width the popup to the longest name + summary combo, clamped to the
    // input width so it never juts past the composer.
    let preferred_width = suggestions
        .iter()
        .map(|cmd| cmd.name.len() + cmd.summary.len() + 6)
        .max()
        .unwrap_or(30) as u16;
    let popup_width = preferred_width.max(28).min(input_area.width).min(60);

    // Anchor under the top of the input box, growing upward.
    let popup_x = input_area.x;
    let popup_y = input_area.y.saturating_sub(popup_height);
    // If there isn't enough room above (very short terminals), bail out — the
    // user can still complete with Tab; we just skip drawing rather than
    // overlaying the transcript.
    if popup_y == input_area.y || popup_height == 0 {
        return;
    }
    let popup_area = Rect::new(popup_x, popup_y, popup_width, popup_height);

    f.render_widget(Clear, popup_area);

    let selected = app.slash_suggestion_index.min(suggestions.len() - 1);
    let items: Vec<ListItem> = suggestions
        .iter()
        .enumerate()
        .map(|(idx, cmd)| {
            let is_selected = idx == selected;
            let row_style = if is_selected {
                theme::ratatui_style(PRIMARY_STRONG)
                    .bg(theme::ratatui_color(SURFACE_STRONG))
                    .bold()
            } else {
                theme::ratatui_style(PRIMARY)
            };
            let summary_style = if is_selected {
                theme::ratatui_style(TEXT).bg(theme::ratatui_color(SURFACE_STRONG))
            } else {
                theme::ratatui_style(TEXT_DIM)
            };
            let marker = if is_selected { "▸ " } else { "  " };
            ListItem::new(Line::from(vec![
                Span::styled(marker, row_style),
                Span::styled(format!("{:<10}", cmd.name), row_style),
                Span::styled("  ", summary_style),
                Span::styled(cmd.summary, summary_style),
            ]))
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::ratatui_style(PRIMARY))
        .title(Span::styled(
            " commands ",
            theme::ratatui_style(PRIMARY).bold(),
        ))
        .style(Style::default().bg(theme::ratatui_color(SURFACE)));

    let list = List::new(items).block(block);
    f.render_widget(list, popup_area);
}

/// Render a session id as a short but still-attachable prefix. Unlike
/// [`truncate_for_width`], this never appends an ellipsis: what's shown is a
/// literal id prefix the user can type into `/attach`, which resolves unique
/// prefixes the same way the CLI session-ref rituals do (#297). Session ids are
/// ASCII UUIDs, so a `max_chars` character budget equals the display width.
fn session_id_prefix(id: &str, max_chars: usize) -> String {
    if id.chars().count() <= max_chars {
        id.to_string()
    } else {
        id.chars().take(max_chars).collect()
    }
}

fn truncate_for_width(value: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(value) <= max_width {
        return value.to_string();
    }
    if max_width == 1 {
        return "\u{2026}".to_string();
    }
    let mut output = String::new();
    let mut output_width = 0usize;
    let content_budget = max_width - 1;
    for ch in value.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if output_width + ch_width > content_budget {
            break;
        }
        output_width += ch_width;
        output.push(ch);
    }
    output.push('…');
    output
}

#[cfg(test)]
pub(crate) fn render_chat_frame_plain_for_test(width: u16, height: u16) -> String {
    use ratatui::{backend::TestBackend, Terminal};

    use super::{app::AgentInfo, client::DaemonChatClient};

    let agents = vec![AgentInfo {
        id: "codex".to_string(),
        label: "codex".to_string(),
        harness: "codex".to_string(),
        available: true,
        supports_chat_resume: true,
    }];
    let mut app = App::new_with_state(
        agents,
        Some(0),
        Box::new(DaemonChatClient::with_coven_home(std::env::temp_dir())),
        Some(std::env::temp_dir()),
    );
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| render_ui(frame, &mut app))
        .expect("render chat frame");

    buffer_to_plain_text(terminal.backend().buffer())
}

#[cfg(test)]
pub(super) fn buffer_to_plain_text(buffer: &ratatui::buffer::Buffer) -> String {
    let width = buffer.area.width as usize;
    buffer
        .content()
        .chunks(width)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_style_stays_inside_the_mark_on_odd_and_even_rows() {
        use ratatui::{buffer::Buffer, style::Color};
        for width in [23, 24] {
            let area = Rect::new(2, 1, width, 1);
            let mut buffer = Buffer::empty(area);
            for cell in &mut buffer.content {
                cell.set_char('·').set_fg(Color::DarkGray);
            }
            let before = buffer.clone();
            welcome_line(
                &mut buffer,
                area,
                1,
                "▄██▄",
                Style::default().fg(Color::Magenta).bold(),
            );
            let start = area.x + (width - 4) / 2;
            for x in area.left()..area.right() {
                if (start..start + 4).contains(&x) {
                    assert_eq!(buffer[(x, 1)].fg, Color::Magenta);
                } else {
                    assert_eq!(buffer[(x, 1)], before[(x, 1)]);
                }
            }
        }
    }

    #[test]
    fn compact_codex_startup_preserves_reply_and_unrecognized_lines() {
        let pair = "time ERROR rmcp::transport::worker: AuthRequired(x)\ntime WARN codex_mcp_startup: MCP server unavailable reason=authentication required\n";
        let warning = "WARNING: This thread is configured to ask a human for approval. Codex immediately rejects approval requests it receives.\n- To review requests yourself, use the TUI.\n- To change the thread's saved reviewer, see help.\n- To disable approval prompts for this and future turns, see help.\n";
        let both = format!("{pair}{pair}{warning}Answer");
        let summary = compact_codex_startup(&both);
        assert!(summary.contains("rejects approval requests"));
        assert!(summary.ends_with("Answer"));
        assert!(!summary.contains("saved reviewer"));
        let raw = format!("{pair}Other warning\nAnswer\n{pair}");
        let compact = compact_codex_startup(&raw);
        assert!(compact.starts_with("MCP sign-in required"));
        assert!(compact.ends_with(&format!("Other warning\nAnswer\n{pair}")));
        assert_eq!(
            compact_codex_startup("unrelated warning"),
            "unrelated warning"
        );
        assert_eq!(
            compact_codex_startup("time ERROR rmcp::transport::worker: AuthRequired(x)\n"),
            "time ERROR rmcp::transport::worker: AuthRequired(x)\n"
        );
    }

    fn pending_cast_footer(input: &str) -> String {
        use ratatui::{backend::TestBackend, Terminal};

        let agents = vec![crate::tui::chat::app::AgentInfo {
            id: "codex".to_string(),
            label: "codex".to_string(),
            harness: "codex".to_string(),
            available: true,
            supports_chat_resume: true,
        }];
        let mut app = App::new_with_state(
            agents,
            Some(0),
            Box::new(crate::tui::chat::client::DaemonChatClient::with_coven_home(
                std::env::temp_dir(),
            )),
            None,
        );
        app.input = input.to_string();
        app.cursor_pos = app.input.len();
        app.handle_input();

        let mut terminal = Terminal::new(TestBackend::new(100, 20)).expect("test terminal");
        terminal
            .draw(|frame| render_ui(frame, &mut app))
            .expect("render pending Cast footer");
        buffer_to_plain_text(terminal.backend().buffer())
    }

    #[test]
    fn pending_cast_sacrifice_footer_names_exact_gate_and_short_target() {
        let frame = pending_cast_footer("/sacrifice 12345678-90ab-cdef-1234-567890abcdef");

        assert!(
            frame.contains("sacrifice / reject pending sacrifice of session 12345678-90a"),
            "{frame}"
        );
    }

    #[test]
    fn pending_cast_generic_footer_preserves_accept_reject_copy() {
        let frame = pending_cast_footer("publish the package");

        assert!(
            frame.contains("accept / reject pending Cast confirmation"),
            "{frame}"
        );
        assert!(!frame.contains("sacrifice / reject"), "{frame}");
    }

    #[test]
    fn chat_first_frame_opens_on_transcript_composer_and_status() {
        let frame = render_chat_frame_plain_for_test(80, 20);

        assert!(frame.contains("codex"));
        assert!(frame.contains("Type a message"));
        assert!(
            !frame.contains("Tab Agent"),
            "a single agent needs no picker"
        );
        assert!(frame.contains("F2 GitHub"));
        assert!(frame.contains("F3 Sessions"));
        assert!(!frame.contains("session:"));
        assert!(!frame.contains("Ctrl+K"));
        assert!(!frame.contains("stream:"));
    }

    fn responding_app(elapsed_ms: u64) -> App {
        use super::super::{app::AgentInfo, client::DaemonChatClient};
        let agents = vec![AgentInfo {
            id: "claude".to_string(),
            label: "claude".to_string(),
            harness: "claude".to_string(),
            available: true,
            supports_chat_resume: true,
        }];
        let mut app = App::new_with_state(
            agents,
            Some(0),
            Box::new(DaemonChatClient::with_coven_home(std::env::temp_dir())),
            Some(std::env::temp_dir()),
        );
        app.is_responding = true;
        app.responding_since =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(elapsed_ms));
        app
    }

    #[test]
    fn resize_repaints_chat_gallery_and_picker_like_a_fresh_frame() {
        use super::super::scenes::Scene;
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = responding_app(0);
        app.is_responding = false;
        app.messages.clear();
        app.browser.ambient.background.scene = Scene::Psyche;
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for screen in 0..3 {
            app.preview_background = (screen == 1).then_some(Background {
                scene: Scene::Grimoire,
                motion: crate::tui::chat::ambient::Motion::Silk,
                ..Default::default()
            });
            app.browser.open = screen == 2;
            for (width, height) in [
                (80, 24),
                (185, 62),
                (32, 12),
                (44, 14),
                (12, 6),
                (10, 5),
                (80, 24),
                (240, 86),
                (41, 76),
                (116, 9),
                (86, 45),
            ] {
                term.backend_mut().resize(width, height);
                term.draw(|f| render_ui(f, &mut app)).unwrap();
                let mut fresh = Terminal::new(TestBackend::new(width, height)).unwrap();
                fresh.draw(|f| render_ui(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                assert_eq!(
                    buf,
                    fresh.backend().buffer(),
                    "screen {screen}, {width}x{height}"
                );
                if theme::mode() != theme::TerminalMode::NoColor {
                    assert!(buf
                        .content
                        .iter()
                        .all(|c| c.bg != ratatui::style::Color::Reset));
                    if width >= 32 && height >= 12 {
                        assert!(
                            buf.content.iter().any(|c| c
                                .symbol()
                                .chars()
                                .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))),
                            "no art on screen {screen}, {width}x{height}"
                        );
                    }
                }
                let text = buffer_to_plain_text(buf);
                if screen == 1 {
                    assert!(text.contains("Grimoire"));
                    assert!(text.contains("Silk"), "{width}x{height}");
                    assert!(text.contains("Esc"));
                } else if screen == 2 && width >= 32 && height >= 12 {
                    assert!(text.contains("OpenCoven projects"));
                }
            }
        }
    }

    #[test]
    fn activity_rail_paints_a_ramped_band_and_names_the_turn() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = responding_app(12_400);
        let backend = TestBackend::new(64, 1);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|f| {
                let area = f.area();
                render_activity_rail(f, &app, area, theme::TerminalMode::TrueColor);
            })
            .expect("draw");
        let buf = terminal.backend().buffer();

        let row: String = (0..64u16).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(
            row.contains("claude"),
            "the rail names the harness: {row:?}"
        );
        assert!(row.contains("12.4s"), "the rail shows elapsed: {row:?}");

        let track =
            theme::ratatui_color_with_mode(theme::BORDER_SUBTLE, theme::TerminalMode::TrueColor);
        let band: Vec<_> = (0..64u16)
            .filter(|x| buf[(*x, 0)].symbol() == "─" && buf[(*x, 0)].fg != track)
            .collect();
        assert!(!band.is_empty(), "a lit band is painted");
        assert!(
            band.len() <= ACTIVITY_BAND_CELLS + 1,
            "the band stays its configured width: {}",
            band.len()
        );

        // The ramp must actually ramp — a flat band is just a block.
        let colors: std::collections::HashSet<_> = band
            .iter()
            .map(|x| format!("{:?}", buf[(*x, 0)].fg))
            .collect();
        assert!(colors.len() > 1, "the band is ramped, not flat: {colors:?}");

        // Idle turns spend no row at all.
        app.is_responding = false;
        assert!(!activity_rail_is_visible(
            theme::TerminalMode::TrueColor,
            app.is_responding,
            40
        ));
    }

    #[test]
    fn sweep_band_travels_and_wraps() {
        use std::time::Duration;
        const TRACK: usize = 48;
        const BAND: usize = ACTIVITY_BAND_CELLS;
        let span = TRACK + BAND;

        let lit = |ms: u64| -> Vec<usize> {
            let head = sweep_head(Duration::from_millis(ms), span);
            (0..TRACK)
                .filter(|c| band_depth(*c, head, BAND).is_some())
                .collect()
        };

        // The band never exceeds its width, at any point in the cycle.
        for step in 0..span {
            let ms = (step * SWEEP_MS_PER_CELL) as u64;
            assert!(
                lit(ms).len() <= BAND + 1,
                "band overflows at step {step}: {:?}",
                lit(ms)
            );
        }

        // It advances one cell per SWEEP_MS_PER_CELL.
        let a = lit(20 * SWEEP_MS_PER_CELL as u64);
        let b = lit(24 * SWEEP_MS_PER_CELL as u64);
        assert_ne!(a, b, "the band moves as the turn runs");
        assert_eq!(
            b.first().copied().unwrap_or(0),
            a.first().copied().unwrap_or(0) + 4,
            "four cells of travel in four cell-times"
        );

        // And it wraps rather than running off the end forever.
        let wrapped = sweep_head(
            Duration::from_millis((span * SWEEP_MS_PER_CELL) as u64),
            span,
        );
        assert_eq!(wrapped, 0, "the sweep returns to the start of the cycle");
    }

    #[test]
    fn activity_rail_requires_color_responding_and_room() {
        use theme::TerminalMode::{NoColor, TrueColor};
        assert!(activity_rail_is_visible(
            TrueColor,
            true,
            MIN_HEIGHT_FOR_ACTIVITY_RAIL
        ));
        assert!(
            !activity_rail_is_visible(NoColor, true, 40),
            "without color the ramp carries nothing and the rail is a solid wall"
        );
        assert!(
            !activity_rail_is_visible(TrueColor, false, 40),
            "an idle turn spends no row"
        );
        assert!(
            !activity_rail_is_visible(TrueColor, true, MIN_HEIGHT_FOR_ACTIVITY_RAIL - 1),
            "a short terminal keeps its rows for the transcript"
        );
    }

    #[test]
    fn elapsed_reads_like_a_stopwatch() {
        use std::time::Duration;
        assert_eq!(format_elapsed(Duration::from_millis(400)), "0.4s");
        assert_eq!(format_elapsed(Duration::from_millis(12_400)), "12.4s");
        assert_eq!(format_elapsed(Duration::from_secs(59)), "59.0s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1m00s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m05s");
    }

    #[test]
    fn agent_lines_render_fenced_code_blocks_with_bar_prefix() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "Run this:\n```\ncargo test\n```\nDone.";
        append_agent_content_lines(&mut lines, content, 40);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        let joined = rendered.join("|");

        assert!(joined.contains("  Run this:"));
        assert!(rendered
            .iter()
            .any(|line| line.contains("\u{2502} cargo test")));
        assert!(!joined.contains("```"));
        assert!(joined.contains("  Done."));
    }

    /// Helper: pull a code line out of rendered output. A code-block row
    /// starts with the bar-prefix span "  │ "; the needle is matched against
    /// the row's joined text, since highlighting splits it across spans.
    fn find_code_line<'a>(lines: &'a [Line<'a>], needle: &str) -> Option<&'a Line<'a>> {
        lines.iter().find(|line| {
            let row: String = line
                .spans
                .iter()
                .skip(1)
                .map(|s| s.content.as_ref())
                .collect();
            line.spans.first().map(|s| s.content.as_ref()) == Some("  \u{2502} ")
                && row.contains(needle)
        })
    }

    /// Helper: the code text spans of a rendered code row — everything after
    /// the `  │ ` gutter and before the surface pad that squares off the
    /// right edge. Span *count* here is the tokenizer signal: one span means
    /// the line was emitted verbatim, many means it was highlighted.
    fn code_content_spans<'a>(line: &'a Line<'a>) -> Vec<&'a Span<'a>> {
        let mut spans: Vec<&Span<'_>> = line.spans.iter().skip(1).collect();
        if spans
            .last()
            .is_some_and(|s| !s.content.is_empty() && s.content.chars().all(|c| c == ' '))
        {
            spans.pop();
        }
        spans
    }

    #[test]
    fn agent_lines_highlight_rust_code_block_keyword_and_string() {
        // A ```rust fence should produce many spans per line — the keyword
        // `let`, the string literal, and surrounding punctuation each land
        // in their own span instead of one verbatim text run.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "Pre.\n```rust\nlet x = \"hi\";\n```\nPost.";
        append_agent_content_lines(&mut lines, content, 60);

        let code_line = find_code_line(&lines, "let").expect("code line emitted");
        assert!(
            code_line.spans.len() >= 4,
            "expected tokenized spans, got {:#?}",
            code_line.spans
        );
        let let_span = code_line
            .spans
            .iter()
            .find(|s| s.content == "let")
            .expect("`let` span present");
        assert!(
            let_span.style.add_modifier.contains(Modifier::BOLD),
            "keyword span should carry BOLD modifier"
        );
        assert!(
            code_line.spans.iter().any(|s| s.content == "\"hi\""),
            "string literal should be its own span"
        );
    }

    #[test]
    fn agent_lines_highlight_typescript_via_ts_alias() {
        // Confirm the `ts` alias resolves to the JS tokenizer and that
        // template literals survive as a single string span.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "```ts\nconst greet = `hi ${name}`;\n```";
        append_agent_content_lines(&mut lines, content, 60);

        let code_line = find_code_line(&lines, "const").expect("code line emitted");
        let const_span = code_line
            .spans
            .iter()
            .find(|s| s.content == "const")
            .expect("`const` span present");
        assert!(const_span.style.add_modifier.contains(Modifier::BOLD));
        assert!(
            code_line.spans.iter().any(|s| s.content == "`hi ${name}`"),
            "template literal should be one string span; got {:#?}",
            code_line.spans
        );
    }

    #[test]
    fn agent_lines_skip_highlighting_for_unknown_or_missing_language() {
        // No language tag → fall back to the legacy single-span code line.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "```\nlet x = 1;\n```";
        append_agent_content_lines(&mut lines, content, 60);
        let code_line = find_code_line(&lines, "let").expect("code line emitted");
        assert_eq!(
            code_content_spans(code_line).len(),
            1,
            "plain code block should be verbatim text in a single span"
        );

        // Unknown language → same fallback.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "```cobol\nDISPLAY 'hi'.\n```";
        append_agent_content_lines(&mut lines, content, 60);
        let code_line = find_code_line(&lines, "DISPLAY").expect("code line emitted");
        assert_eq!(code_content_spans(code_line).len(), 1);
    }

    #[test]
    fn agent_lines_render_code_block_on_a_padded_surface_with_language_chip() {
        let wrap_width = 40usize;
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "```rust\nlet a = 1;\n```", wrap_width);

        let surface = theme::ratatui_color(SURFACE_STRONG);

        // The chip announces the author's tag on its own row above the code.
        let chip = lines
            .iter()
            .find(|line| line.spans.iter().any(|s| s.content == "RUST"))
            .expect("language chip row emitted");
        assert!(
            chip.spans
                .iter()
                .find(|s| s.content == "RUST")
                .is_some_and(|s| s.style.add_modifier.contains(Modifier::BOLD)),
            "chip label carries weight"
        );

        // Every row of the block is filled to the wrap width, so the slab has
        // a square right edge instead of following the code's ragged shape.
        for line in [chip, find_code_line(&lines, "let a").expect("code row")] {
            let width: usize = line
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            assert_eq!(width, wrap_width, "row padded to the wrap width");
            assert!(
                line.spans.iter().all(|s| s.style.bg == Some(surface)),
                "every span on a code row sits on the code surface"
            );
        }
    }

    #[test]
    fn agent_lines_omit_language_chip_when_the_fence_is_untagged() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "```\nplain\n```", 40);
        assert!(
            find_code_line(&lines, "plain").is_some(),
            "code still renders"
        );
        assert_eq!(
            lines.len(),
            1,
            "an untagged fence gets no chip row: {lines:#?}"
        );
    }

    #[test]
    fn agent_lines_reject_untrusted_or_oversized_fence_tags_as_chips() {
        // The fence tag is model output. A tag carrying punctuation or an
        // absurd length must not reach the chip.
        for tag in ["\u{1b}[31mred", "a".repeat(64).as_str(), "c++/cli"] {
            let mut lines: Vec<Line<'_>> = Vec::new();
            append_agent_content_lines(&mut lines, &format!("```{tag}\nbody\n```"), 40);
            assert_eq!(lines.len(), 1, "tag {tag:?} must not produce a chip row");
        }
    }

    #[test]
    fn agent_lines_reset_language_after_close_fence() {
        // A rust fence followed by an unlabeled fence must not carry the
        // rust tokenizer into the second block.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "```rust\nlet a = 1;\n```\n\n```\nlet b = 2;\n```";
        append_agent_content_lines(&mut lines, content, 60);

        let rust = find_code_line(&lines, "let a").expect("rust code row emitted");
        let plain = find_code_line(&lines, "let b").expect("unlabeled code row emitted");
        assert!(
            code_content_spans(rust).len() > 1,
            "rust row should be tokenized"
        );
        assert_eq!(
            code_content_spans(plain).len(),
            1,
            "second (unlabeled) row should not"
        );
    }

    #[test]
    fn agent_lines_promote_markdown_headings_and_bullets() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "# Title\n\n- first\n- second item that wraps onto another line";
        append_agent_content_lines(&mut lines, content, 30);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();

        assert!(rendered.iter().any(|line| line.contains("  Title")));
        assert!(rendered.iter().any(|line| line.contains("\u{2022} first")));
        assert!(rendered.iter().any(|line| line.contains("\u{2022} second")));
        // Wrapped continuation must be indented under the bullet body.
        let bullet_idx = rendered
            .iter()
            .position(|line| line.contains("\u{2022} second"))
            .expect("bullet line present");
        let continuation = &rendered[bullet_idx + 1];
        assert!(continuation.starts_with("    "));
    }

    #[test]
    fn agent_lines_collapse_runs_of_blank_lines_to_a_single_separator() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "First paragraph.\n\n\n\nSecond paragraph.";
        append_agent_content_lines(&mut lines, content, 40);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        let blanks_between = rendered
            .windows(2)
            .filter(|pair| pair[0].trim().is_empty() && pair[1].trim().is_empty())
            .count();
        assert_eq!(blanks_between, 0);
        assert!(rendered
            .iter()
            .any(|line| line.contains("First paragraph.")));
        assert!(rendered
            .iter()
            .any(|line| line.contains("Second paragraph.")));
    }

    #[test]
    fn agent_lines_preserve_bullet_nesting_indent_and_never_leak_raw_markers() {
        // Six levels of indent, 2 spaces per level. Previously the renderer
        // capped at indent > 4, which flattened the first three levels onto
        // one row and dropped levels 4+ through to plain-text rendering that
        // leaked the raw `- ` markers. After the fix, every level gets its
        // own visual indent and every bullet renders with the `•` marker.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "\
- L0 root
  - L1 child
    - L2 grandchild
      - L3 deep
        - L4 deeper
          - L5 deepest";
        append_agent_content_lines(&mut lines, content, 80);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();

        let expected_pairs = [
            (0usize, "L0 root"),
            (2, "L1 child"),
            (4, "L2 grandchild"),
            (6, "L3 deep"),
            (8, "L4 deeper"),
            (10, "L5 deepest"),
        ];
        for (indent, body) in expected_pairs {
            let pad = " ".repeat(indent);
            let needle = format!("  {pad}\u{2022} {body}");
            assert!(
                rendered.iter().any(|line| line == &needle),
                "missing nested bullet at indent {indent} for {body:?}; got:\n{rendered:#?}"
            );
        }

        // Raw markdown markers must never leak into the rendered output —
        // every list item should have been converted to a `•` bullet.
        for line in &rendered {
            assert!(
                !line.trim_start().starts_with("- "),
                "raw `- ` marker leaked: {line:?}"
            );
            assert!(
                !line.trim_start().starts_with("* "),
                "raw `* ` marker leaked: {line:?}"
            );
        }
    }

    #[test]
    fn agent_lines_preserve_table_row_alignment_at_wide_widths() {
        // When the table fits inside the wrap budget, every row should land
        // on its own line unwrapped so column boundaries stay intact.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "\
| Mode    | Status chip   | Best for                    |
|---------|---------------|-----------------------------|
| live    | stream: live  | watching long-running plans |
| batched | stream: off   | short queries and demos     |";
        append_agent_content_lines(&mut lines, content, 80);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();

        assert_eq!(rendered.len(), 4, "every table row should render unwrapped");
        for row in &rendered {
            assert!(
                row.matches('|').count() == 4,
                "row lost a pipe (should have 4): {row:?}"
            );
        }
    }

    #[test]
    fn agent_lines_truncate_table_rows_with_ellipsis_at_narrow_widths() {
        // When the source row is wider than the wrap budget, truncate with
        // an ellipsis so the row stays on one line and the column header
        // remains readable. Losing the right edge beats losing the columns.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let row = "| A | B | C | D | E | F | G | H |";
        append_agent_content_lines(&mut lines, row, 16);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();

        assert_eq!(rendered.len(), 1, "table row must not wrap");
        let only = &rendered[0];
        assert!(
            only.starts_with("  | A | B"),
            "left edge preserved: {only:?}"
        );
        assert!(only.ends_with('\u{2026}'), "ellipsis applied: {only:?}");
    }

    fn make_session(
        id: &str,
        conversation: Option<&str>,
        title: &str,
    ) -> crate::store::SessionRecord {
        make_session_in("/tmp/project", "claude", id, conversation, title)
    }

    fn make_session_in(
        project_root: &str,
        harness: &str,
        id: &str,
        conversation: Option<&str>,
        title: &str,
    ) -> crate::store::SessionRecord {
        crate::store::SessionRecord {
            id: id.to_string(),
            project_root: project_root.to_string(),
            harness: harness.to_string(),
            title: title.to_string(),
            status: "completed".to_string(),
            exit_code: Some(0),
            archived_at: None,
            created_at: "2026-05-24T00:00:00Z".to_string(),
            updated_at: "2026-05-24T00:00:00Z".to_string(),
            conversation_id: conversation.map(ToOwned::to_owned),
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        }
    }

    #[test]
    fn collapse_sessions_returns_empty_for_empty_input() {
        let entries = collapse_sessions_by_conversation(&[]);
        assert!(entries.is_empty());
    }

    #[test]
    fn cached_overlay_entries_bound_ten_thousand_session_history() {
        let sessions = (0..10_000)
            .map(|index| {
                make_session(
                    &format!("turn-{index}"),
                    Some(&format!("conversation-{}", index % 100)),
                    "chat turn",
                )
            })
            .collect::<Vec<_>>();

        let entries = collapse_session_overlay_indices(&sessions);
        assert_eq!(entries.len(), 100);
        assert!(entries.iter().all(|&(_, turns)| turns == 100));
    }

    #[test]
    fn collapse_sessions_groups_consecutive_same_conversation_into_one_entry() {
        let sessions = vec![
            make_session("turn-3", Some("conv-a"), "third"),
            make_session("turn-2", Some("conv-a"), "second"),
            make_session("turn-1", Some("conv-a"), "first"),
        ];
        let entries = collapse_sessions_by_conversation(&sessions);
        assert_eq!(collapse_session_overlay_indices(&sessions), vec![(0, 3)]);
        assert_eq!(entries.len(), 1);
        match &entries[0] {
            SessionOverlayEntry::Group { rep, turn_count } => {
                assert_eq!(rep.id, "turn-3", "rep must be the first (most recent) turn");
                assert_eq!(*turn_count, 3);
            }
            SessionOverlayEntry::Singleton { .. } => panic!("expected a Group"),
        }
    }

    #[test]
    fn collapse_sessions_passes_through_sessions_with_no_conversation_id_as_singletons() {
        let sessions = vec![
            make_session("solo-2", None, "free-running task 2"),
            make_session("solo-1", None, "free-running task 1"),
        ];
        let entries = collapse_sessions_by_conversation(&sessions);
        assert_eq!(
            collapse_session_overlay_indices(&sessions),
            vec![(0, 1), (1, 1)]
        );
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            assert!(matches!(entry, SessionOverlayEntry::Singleton { .. }));
        }
    }

    #[test]
    fn turn_badge_format_keeps_a_fixed_four_char_width_at_every_count() {
        // Reproduce render_session_overlay's badge logic in isolation so
        // we can assert the column doesn't grow once a conversation
        // exceeds 99 turns.
        let badge = |turn_count: usize| -> String {
            match turn_count {
                0 | 1 => "    ".to_string(),
                2..=99 => format!("{turn_count:>2}t "),
                _ => "99+t".to_string(),
            }
        };
        for n in [0_usize, 1, 2, 9, 10, 42, 99, 100, 250, 9999] {
            let rendered = badge(n);
            assert_eq!(
                rendered.chars().count(),
                4,
                "badge for turn_count={n} must be 4 chars wide, got {rendered:?}"
            );
        }
        assert_eq!(badge(100), "99+t");
        assert_eq!(badge(7), " 7t ");
    }

    #[test]
    fn collapse_sessions_keys_on_composite_project_and_harness_not_just_conversation_id() {
        // Same conversation_id used by sessions in two different projects
        // (a pathological / buggy-client scenario). The collapse must
        // NOT merge them — otherwise a malicious or sloppy client could
        // make an unrelated project's chat history appear inside the
        // current project's overlay.
        let sessions = vec![
            make_session_in(
                "/proj/A",
                "claude",
                "a-1",
                Some("shared-id"),
                "A chat reply",
            ),
            make_session_in(
                "/proj/B",
                "claude",
                "b-1",
                Some("shared-id"),
                "B chat reply",
            ),
        ];
        let entries = collapse_sessions_by_conversation(&sessions);
        assert_eq!(
            entries.len(),
            2,
            "same conversation_id under different project_root must NOT merge: got {entries:?}",
            entries = entries
                .iter()
                .map(|e| match e {
                    SessionOverlayEntry::Group { rep, turn_count } =>
                        format!("Group({}, {})", rep.id, turn_count),
                    SessionOverlayEntry::Singleton { session } =>
                        format!("Singleton({})", session.id),
                })
                .collect::<Vec<_>>()
        );
        for entry in &entries {
            match entry {
                SessionOverlayEntry::Group { turn_count, .. } => assert_eq!(*turn_count, 1),
                SessionOverlayEntry::Singleton { .. } => {}
            }
        }
    }

    #[test]
    fn collapse_sessions_keys_on_harness_not_just_conversation_id() {
        // Same project, same conversation_id, different harness — should
        // also stay separate (defends against a client that reuses
        // ledger ids across harnesses).
        let sessions = vec![
            make_session_in(
                "/proj/X",
                "claude",
                "c-1",
                Some("shared-id"),
                "claude reply",
            ),
            make_session_in("/proj/X", "codex", "k-1", Some("shared-id"), "codex reply"),
        ];
        let entries = collapse_sessions_by_conversation(&sessions);
        assert_eq!(
            entries.len(),
            2,
            "same conversation_id under different harness must NOT merge"
        );
    }

    #[test]
    fn collapse_sessions_handles_interleaved_groups_and_singletons() {
        // Imagine: a fresh codex run between two chat turns of the same
        // conversation. Daemon returns DESC by created_at so chat turn 2
        // is first, codex run second, chat turn 1 third.
        let sessions = vec![
            make_session("turn-2", Some("conv-a"), "chat reply 2"),
            make_session("solo", None, "ad-hoc codex run"),
            make_session("turn-1", Some("conv-a"), "chat reply 1"),
        ];
        let entries = collapse_sessions_by_conversation(&sessions);
        assert_eq!(entries.len(), 2);
        match &entries[0] {
            SessionOverlayEntry::Group { rep, turn_count } => {
                assert_eq!(rep.id, "turn-2");
                assert_eq!(*turn_count, 2);
            }
            other => panic!(
                "expected first entry to be Group, got {:?}",
                overlay_kind(other)
            ),
        }
        match &entries[1] {
            SessionOverlayEntry::Singleton { session } => {
                assert_eq!(session.id, "solo");
            }
            other => panic!(
                "expected second entry to be Singleton, got {:?}",
                overlay_kind(other)
            ),
        }
    }

    fn overlay_kind(entry: &SessionOverlayEntry<'_>) -> &'static str {
        match entry {
            SessionOverlayEntry::Group { .. } => "Group",
            SessionOverlayEntry::Singleton { .. } => "Singleton",
        }
    }

    #[test]
    fn truncate_for_width_never_exceeds_requested_budget() {
        assert_eq!(truncate_for_width("abcdef", 0), "");
        assert_eq!(truncate_for_width("abcdef", 1), "\u{2026}");
        assert_eq!(truncate_for_width("abcdef", 2), "a\u{2026}");
        assert_eq!(truncate_for_width("abcdef", 4), "abc\u{2026}");

        let wide = truncate_for_width("表表abc", 4);
        assert!(UnicodeWidthStr::width(wide.as_str()) <= 4);
        assert!(wide.ends_with('\u{2026}'));
    }

    #[test]
    fn session_id_prefix_returns_clean_attachable_prefix() {
        let id = "abcd1234-0000-0000-0000-000000000000";
        let shown = session_id_prefix(id, 12);

        assert_eq!(shown, "abcd1234-000");
        // No ellipsis: the shown text is a literal, typeable prefix of the id
        // (unlike `truncate_for_width`, which appends '…').
        assert!(!shown.contains('\u{2026}'));
        assert!(id.starts_with(&shown));
        // Short ids pass through untouched.
        assert_eq!(session_id_prefix("short", 12), "short");
    }

    /// Render the chat with the help overlay open at a given size / scroll and
    /// return the flattened buffer text.
    fn help_overlay_plain(width: u16, height: u16, scroll: u16) -> String {
        use ratatui::{backend::TestBackend, Terminal};

        let agents = vec![crate::tui::chat::app::AgentInfo {
            id: "codex".to_string(),
            label: "codex".to_string(),
            harness: "codex".to_string(),
            available: true,
            supports_chat_resume: true,
        }];
        let mut app = App::new_with_state(
            agents,
            Some(0),
            Box::new(crate::tui::chat::client::DaemonChatClient::with_coven_home(
                std::env::temp_dir(),
            )),
            Some(std::env::temp_dir()),
        );
        app.show_help = true;
        app.help_scroll = scroll;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| render_ui(frame, &mut app))
            .expect("render help overlay");
        buffer_to_plain_text(terminal.backend().buffer())
    }

    #[test]
    fn help_overlay_shows_every_key_binding_on_a_tall_terminal() {
        // A tall terminal sizes the overlay to its content, so nothing in the
        // Keys section clips — the previous hard-coded height cut it off.
        let frame = help_overlay_plain(80, 44, 0);

        assert!(frame.contains("Basics"));
        assert!(frame.contains("Keys"));
        assert!(
            frame.contains("Ctrl+D"),
            "the last Keys binding must be visible: {frame}"
        );
        assert!(frame.contains("Complete the highlighted slash suggestion"));
    }

    #[test]
    fn help_overlay_scroll_reveals_bindings_clipped_on_a_short_terminal() {
        // Too short for the full list: the Keys section clips at the top.
        let top = help_overlay_plain(80, 16, 0);
        assert!(
            !top.contains("Ctrl+D"),
            "Keys section should be below the fold at scroll 0: {top}"
        );

        // Over-scrolling is clamped to the last page, which brings the tail —
        // including the final Ctrl+D binding — into view.
        let bottom = help_overlay_plain(80, 16, u16::MAX);
        assert!(
            bottom.contains("Ctrl+D"),
            "scrolling should reveal the clipped bindings: {bottom}"
        );
    }

    #[test]
    fn agent_lines_truncate_code_blocks_by_display_width() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "```\n表表abc\n```", 6);

        let code_line = find_code_line(&lines, "").expect("code line emitted");
        let visible: String = code_line
            .spans
            .iter()
            .skip(1)
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            UnicodeWidthStr::width(visible.as_str()) <= 2,
            "visible code text should fit the post-prefix budget: {visible:?}"
        );
    }

    #[test]
    fn agent_lines_treat_tab_bullet_indent_as_columns() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "\t- nested", 40);

        let rendered: String = lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            rendered.starts_with("      \u{2022} nested"),
            "tab indent should expand to four columns after the message margin: {rendered:?}"
        );
    }

    #[test]
    fn agent_lines_render_table_separator_row_without_wrapping() {
        // The `|---|---|...` separator row is what makes a markdown table
        // visually a table; if it wraps the table reads as garbage.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "| Col A | Col B |\n|-------|-------|\n| value | other |";
        append_agent_content_lines(&mut lines, content, 80);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        assert_eq!(rendered.len(), 3);
        assert!(rendered[1].contains("|-------|-------|"));
    }

    #[test]
    fn heading_styles_form_a_distinct_visual_hierarchy() {
        // H1 must be visually loudest, H4 the quietest. We don't pin the
        // exact tokens here — that would be brittle — but we do require the
        // styles for each level to be pairwise different so the hierarchy
        // is actually readable in the chat.
        let styles = [
            heading_style_for(1),
            heading_style_for(2),
            heading_style_for(3),
            heading_style_for(4),
        ];
        for (i, lhs) in styles.iter().enumerate() {
            for (j, rhs) in styles.iter().enumerate() {
                if i != j {
                    assert_ne!(
                        lhs,
                        rhs,
                        "heading level {} and {} share the same style",
                        i + 1,
                        j + 1
                    );
                }
            }
        }
        // H1 must be bold + underlined so it reads as the top of the page.
        assert!(styles[0].add_modifier.contains(Modifier::BOLD));
        assert!(styles[0].add_modifier.contains(Modifier::UNDERLINED));
        // H4 is italic body text — no bold, no underline.
        assert!(!styles[3].add_modifier.contains(Modifier::BOLD));
        assert!(!styles[3].add_modifier.contains(Modifier::UNDERLINED));
        assert!(styles[3].add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn strip_heading_prefix_reports_level() {
        assert_eq!(strip_heading_prefix("# Title"), Some((1u8, "Title")));
        assert_eq!(strip_heading_prefix("## Title"), Some((2, "Title")));
        assert_eq!(strip_heading_prefix("### Title"), Some((3, "Title")));
        assert_eq!(strip_heading_prefix("#### Title"), Some((4, "Title")));
        assert_eq!(strip_heading_prefix("##### Title"), None);
        assert_eq!(strip_heading_prefix("#no space"), None);
        assert_eq!(strip_heading_prefix("paragraph"), None);
    }

    #[test]
    fn inline_markdown_splits_code_bold_and_italic_into_styled_spans() {
        let default_style = theme::ratatui_style(TEXT);
        let spans = parse_inline_markdown("use `cargo` to **build** the *project*", default_style);

        let texts: Vec<String> = spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(
            texts,
            vec![
                "use ".to_string(),
                "cargo".to_string(),
                " to ".to_string(),
                "build".to_string(),
                " the ".to_string(),
                "project".to_string(),
            ]
        );

        // Style hops must follow the markers: plain, code, plain, bold,
        // plain, italic — with the markers themselves stripped.
        assert_eq!(spans[0].style, default_style);
        assert!(spans[1].style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(spans[2].style, default_style);
        assert!(spans[3].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[4].style, default_style);
        assert!(spans[5].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn inline_markdown_leaves_unclosed_markers_as_literal_text() {
        let default_style = theme::ratatui_style(TEXT);
        let spans = parse_inline_markdown("an *unclosed italic line", default_style);
        let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(joined, "an *unclosed italic line");
        // Every span should be plain — no modifiers were applied.
        for span in &spans {
            assert!(!span.style.add_modifier.contains(Modifier::ITALIC));
            assert!(!span.style.add_modifier.contains(Modifier::BOLD));
        }
    }

    #[test]
    fn inline_markdown_does_not_match_arithmetic_or_whitespace_padded_stars() {
        // `2 * 3 * 4` and `* a *` should both stay literal because the
        // markers are surrounded by whitespace — emphasis requires the
        // opener to hug a word char and the closer to be preceded by one.
        let default_style = theme::ratatui_style(TEXT);
        for input in ["2 * 3 * 4", "leading: * a *", "trailing space *body *"] {
            let spans = parse_inline_markdown(input, default_style);
            let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
            assert_eq!(joined, input, "literal text mangled for {input:?}");
            for span in &spans {
                assert!(
                    !span.style.add_modifier.contains(Modifier::ITALIC),
                    "false italic match for {input:?}: {:?}",
                    span.content
                );
            }
        }
    }

    #[test]
    fn inline_markdown_preserves_stars_inside_inline_code() {
        // Stars inside an inline-code span should stay literal rather than
        // becoming italic markers.
        let default_style = theme::ratatui_style(TEXT);
        let spans = parse_inline_markdown("see `*foo*` for the literal stars", default_style);
        let texts: Vec<String> = spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(
            texts,
            vec![
                "see ".to_string(),
                "*foo*".to_string(),
                " for the literal stars".to_string(),
            ]
        );
        // The middle span is inline code, not italic.
        assert!(spans[1].style.add_modifier.contains(Modifier::ITALIC)); // code styled italic
                                                                         // The outer text remains plain — no italic spilling out of the code span.
        assert!(!spans[0].style.add_modifier.contains(Modifier::ITALIC));
        assert!(!spans[2].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn agent_lines_skip_inline_markdown_inside_code_blocks_and_tables() {
        // Inside fenced code: backticks and stars must stay literal so the
        // user sees the actual code they pasted.
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "```\nlet x = `1` * **two**;\n```", 80);
        let code_line = &lines[0];
        let body: String = code_line
            .spans
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert!(
            body.contains('`'),
            "backticks must survive inside code: {body:?}"
        );
        assert!(
            body.contains("**"),
            "stars must survive inside code: {body:?}"
        );

        // Inside a table row: same deal — cells render verbatim.
        let mut lines2: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines2, "| `code` | *italic* |", 80);
        let row: String = lines2[0]
            .spans
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert!(
            row.contains('`'),
            "backticks survive in table cells: {row:?}"
        );
        assert!(row.contains('*'), "stars survive in table cells: {row:?}");
    }

    #[test]
    fn agent_lines_apply_inline_markdown_inside_headings_and_bullets() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(
            &mut lines,
            "## A **bold** heading\n\n- a bullet with `code`",
            80,
        );

        // Heading line carries multiple spans now — including a bold body.
        let heading_line = lines
            .iter()
            .find(|line| line.spans.iter().any(|span| span.content.contains("bold")));
        let heading_line = heading_line.expect("heading line present");
        let bold_span = heading_line
            .spans
            .iter()
            .find(|span| span.content == "bold")
            .expect("bold span present in heading");
        assert!(bold_span.style.add_modifier.contains(Modifier::BOLD));

        // Bullet line carries an inline-code span.
        let bullet_line = lines.iter().find(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("\u{2022}"))
        });
        let bullet_line = bullet_line.expect("bullet line present");
        let code_span = bullet_line
            .spans
            .iter()
            .find(|span| span.content == "code")
            .expect("inline code span present in bullet body");
        assert!(code_span.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn agent_lines_clamp_runaway_bullet_indent_on_narrow_terminals() {
        // At wrap_width=20 the clamp should prevent first-line indent from
        // ever consuming more than ~two thirds of the row, so the body still
        // has room. wrap_width=20 → max_indent = (20-6)/3 = 4.
        let mut lines: Vec<Line<'_>> = Vec::new();
        let content = "                  - very deeply indented bullet";
        append_agent_content_lines(&mut lines, content, 20);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();

        // First-line indent should be "  " + 4 pad spaces + "• " = 8 chars.
        let first_line = rendered.first().expect("at least one line emitted");
        assert!(
            first_line.starts_with("      \u{2022} "),
            "deep indent did not clamp; line was {first_line:?}"
        );
        // No raw `- ` left behind.
        assert!(!first_line.contains("- "));
    }

    #[test]
    fn agent_lines_emit_unterminated_code_block_marker_during_streaming() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        // Mid-stream chunk: fence opened but closing fence hasn't arrived yet.
        append_agent_content_lines(&mut lines, "```\ncargo run", 40);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        assert!(rendered
            .iter()
            .any(|line| line.contains("\u{2502} cargo run")));
        // Last rendered line should hint that more code is still flowing.
        assert!(rendered
            .last()
            .map(|line| line.contains('\u{2026}'))
            .unwrap_or(false));
    }

    #[test]
    fn composer_tracks_long_lines_newlines_and_wide_characters() {
        let input = "abc雨d\nx\n";
        let view = Composer::new(input, input.len(), 4);
        assert_eq!(view.rows, ["abc", "雨d", "x", ""]);
        assert_eq!(view.caret, (3, 0));
        assert_eq!(Composer::new(input, 3, 4).caret, (1, 0));
        assert_eq!(Composer::new("雨d", 3, 4).caret, (0, 2));
    }

    fn flatten_lines(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.to_string()).collect())
            .collect()
    }

    #[test]
    fn agent_lines_render_ordered_list_markers() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "1. first\n2. second\n10) tenth", 40);
        let rendered = flatten_lines(&lines);
        assert!(rendered.iter().any(|l| l.contains("1. first")));
        assert!(rendered.iter().any(|l| l.contains("2. second")));
        // `)` separator is accepted and normalized to `N.`
        assert!(rendered.iter().any(|l| l.contains("10. tenth")));
    }

    #[test]
    fn agent_lines_ordered_marker_kept_and_body_wraps_under_it() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "1. alpha beta gamma delta epsilon zeta", 20);
        let rendered = flatten_lines(&lines);
        // First row carries the marker; a continuation row exists without it.
        assert!(rendered[0].contains("1."));
        assert!(rendered.len() >= 2, "body should wrap, got {rendered:#?}");
        assert!(!rendered[1].contains("1."));
    }

    #[test]
    fn agent_lines_non_ordered_numbers_stay_plain() {
        // `1.5` and `3.14` must not be mistaken for list markers.
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "3.14 is pi", 40);
        let rendered = flatten_lines(&lines);
        assert!(rendered.iter().any(|l| l.contains("3.14 is pi")));
    }

    #[test]
    fn agent_lines_render_blockquote_with_bar() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "> quoted wisdom", 40);
        let rendered = flatten_lines(&lines);
        assert!(rendered
            .iter()
            .any(|l| l.contains("\u{2502}") && l.contains("quoted wisdom")));
        // The `> ` marker itself is consumed, not rendered literally.
        assert!(!rendered.iter().any(|l| l.contains("> quoted")));
    }

    #[test]
    fn agent_lines_render_horizontal_rule() {
        let mut lines: Vec<Line<'_>> = Vec::new();
        append_agent_content_lines(&mut lines, "above\n---\nbelow", 20);
        let rendered = flatten_lines(&lines);
        assert!(rendered
            .iter()
            .any(|l| l.contains("\u{2500}\u{2500}\u{2500}")));
        assert!(!rendered.iter().any(|l| l.trim() == "---"));
    }

    #[test]
    fn horizontal_rule_detects_variants_but_not_tables() {
        assert!(is_horizontal_rule("---"));
        assert!(is_horizontal_rule("***"));
        assert!(is_horizontal_rule("___"));
        assert!(is_horizontal_rule("- - -"));
        assert!(!is_horizontal_rule("--"));
        assert!(!is_horizontal_rule("-*-"));
        assert!(!is_horizontal_rule("| a | b |"));
        assert!(!is_horizontal_rule("text"));
    }

    #[test]
    fn inline_markdown_parses_link_label_and_url() {
        let style = theme::ratatui_style(TEXT);
        let spans = parse_inline_markdown("see [docs](https://x.io) now", style);
        let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert!(joined.contains("docs"));
        assert!(joined.contains("(https://x.io)"));
        // The raw `[docs](...)` bracket syntax should not survive.
        assert!(!joined.contains("[docs]"));
        // The label span carries the UNDERLINED modifier.
        assert!(spans
            .iter()
            .any(|s| s.content == "docs" && s.style.add_modifier.contains(Modifier::UNDERLINED)));
    }

    #[test]
    fn inline_markdown_leaves_incomplete_link_literal() {
        let style = theme::ratatui_style(TEXT);
        let spans = parse_inline_markdown("a [broken](oops here", style);
        let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(joined, "a [broken](oops here");
    }
}
