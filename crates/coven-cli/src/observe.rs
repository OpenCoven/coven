// observe.rs — read-path CLI commands with Cave/daemon API parity.
//
// Every command here renders through the in-process API router
// (`api::handle_request`), so `--json` output carries exactly the body the
// daemon socket serves for the same route (pretty-printed) and the human
// tables are a rendering of that same body — one source of truth for shapes.
//
// These are offline reads: the audited routes re-read `~/.coven` files or
// the SQLite store per request and hold no daemon state, so going through
// the router in-process cannot disagree with a running daemon.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::{api, coven_home_dir, daemon, theme};

/// Column cap for free-text table cells (descriptions, requests, reasons).
const TEXT_CELL_LIMIT: usize = 48;

/// Which read-only view to render. Mirrors the top-level CLI observability
/// commands one-to-one; the Cast shell and the chat UI reuse these views so
/// every surface renders the same data the same way.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ObserveView {
    Status,
    Familiars,
    Skills,
    Memory,
    Research,
    Calls,
    HubStatus,
}

impl ObserveView {
    /// The CLI command this view mirrors, shown on plan/outcome cards so
    /// users learn the scriptable spelling.
    pub(crate) fn command(self) -> &'static str {
        match self {
            ObserveView::Status => "coven status",
            ObserveView::Familiars => "coven familiars",
            ObserveView::Skills => "coven skills",
            ObserveView::Memory => "coven memory",
            ObserveView::Research => "coven research",
            ObserveView::Calls => "coven calls",
            ObserveView::HubStatus => "coven hub status",
        }
    }

    pub(crate) fn headline(self) -> &'static str {
        match self {
            ObserveView::Status => "Show the coven status overview",
            ObserveView::Familiars => "List the familiar roster",
            ObserveView::Skills => "List installed skills",
            ObserveView::Memory => "List familiar memory files",
            ObserveView::Research => "Show the research loop log",
            ObserveView::Calls => "Show the Coven Calls ledger",
            ObserveView::HubStatus => "Show hub control-plane status",
        }
    }
}

/// Render a view's human text against an explicit Coven home, **plain**:
/// the returned string carries no ANSI escapes whatsoever.
///
/// This is deliberately the escape-free half of a two-entry-point split.
/// `tui::chat::app` pushes this text into the ratatui transcript, and
/// ratatui renders the bytes it is handed without interpreting ANSI — an
/// escape in here reaches the user as literal `[38;2;154;142;205m` garbage.
/// Stdout callers want the styled twin, [`view_text_styled`]. Do not
/// collapse the two by emitting escapes here and stripping them at the chat
/// call site: the plain payload has to stay plain at the source.
pub(crate) fn view_text(coven_home: &Path, view: ObserveView) -> Result<String> {
    view_text_with(coven_home, view, theme::Palette::plain())
}

/// [`view_text`] for a raw-stdout consumer: identical layout, brand-tinted
/// for the terminal's detected color mode. Under `NO_COLOR`,
/// `--color=never`, or a pipe the mode resolves to `NoColor`, every escape
/// wrapper renders empty, and the bytes match [`view_text`] exactly.
pub(crate) fn view_text_styled(coven_home: &Path, view: ObserveView) -> Result<String> {
    view_text_with(coven_home, view, theme::palette())
}

/// The single render path behind both entry points. For every view in
/// [`ObserveView`] the CLI command, the Cast shell, and the chat UI all land
/// here, so the surfaces cannot drift. (CLI-only leaves like
/// `hub nodes/jobs/routing` and the `calls <id>` detail live outside the
/// view enum and render directly.)
fn view_text_with(coven_home: &Path, view: ObserveView, p: theme::Palette) -> Result<String> {
    Ok(match view {
        ObserveView::Status => {
            let daemon_state = daemon::background_server_status(coven_home)?;
            let live = match &daemon_state {
                Some(daemon::DaemonStatusState::Running(status)) => Some(status.clone()),
                _ => None,
            };
            let health = api_get_with_daemon(coven_home, "/api/v1/health", live)?;
            let overview = api_get(coven_home, "/api/v1/overview")?;
            render_status(p, daemon_state.as_ref(), &health, &overview)
        }
        ObserveView::Familiars => render_familiars(p, &api_get(coven_home, "/api/v1/familiars")?),
        ObserveView::Skills => render_skills(p, &api_get(coven_home, "/api/v1/skills")?),
        ObserveView::Memory => render_memory(p, &api_get(coven_home, "/api/v1/memory")?),
        ObserveView::Research => render_research(p, &api_get(coven_home, "/api/v1/research")?),
        ObserveView::Calls => render_calls(p, &api_get(coven_home, "/api/v1/coven-calls")?),
        ObserveView::HubStatus => render_hub_status(p, &api_get(coven_home, "/api/v1/hub/status")?),
    })
}

// ── API access ───────────────────────────────────────────────────────────────

fn api_get(coven_home: &Path, path: &str) -> Result<Value> {
    api_get_with_daemon(coven_home, path, None)
}

fn api_get_with_daemon(
    coven_home: &Path,
    path: &str,
    daemon_status: Option<daemon::DaemonStatus>,
) -> Result<Value> {
    let response = api::handle_request("GET", path, coven_home, daemon_status)?;
    let body: Value = serde_json::from_str(&response.body)
        .with_context(|| format!("failed to parse API response for {path}"))?;
    if response.status >= 400 {
        let code = body
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        let message = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("Request failed.");
        bail!("{message} ({code})");
    }
    Ok(body)
}

fn print_json(body: &Value) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(body).context("failed to serialize response as JSON")?
    );
    Ok(())
}

// ── Table rendering ──────────────────────────────────────────────────────────

/// Render fixed-width columns with two-space gutters. Widths fit the widest
/// cell so full ids always survive; pass pre-truncated cells for free text.
fn render_table(p: theme::Palette, headers: &[&str], rows: &[Vec<String>]) -> String {
    render_table_tinted(p, headers, rows, |_, _| None)
}

/// [`render_table`] with a per-cell brand tint: `tint(column, plain_cell)`
/// names the token to paint that cell with, or `None` to leave it at the
/// terminal's default foreground.
///
/// `headers` and `rows` are **plain** text and must stay that way. Column
/// widths are measured here with `chars().count()`, and ANSI escapes are
/// chars: a pre-decorated cell would inflate its own measured width and
/// shear every column after it. The escape pair is wrapped around each cell
/// *after* the measurement, and the gutter padding is written outside that
/// pair, so a styled table and its `NoColor` twin put every column stop at
/// the same visible position.
fn render_table_tinted(
    p: theme::Palette,
    headers: &[&str],
    rows: &[Vec<String>],
    tint: impl Fn(usize, &str) -> Option<theme::Rgb>,
) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(width) = widths.get_mut(i) {
                *width = (*width).max(cell.chars().count());
            }
        }
    }
    let mut out = String::new();
    let render_row =
        |cells: &[String], tint: &dyn Fn(usize, &str) -> Option<theme::Rgb>| -> String {
            let mut line = String::new();
            let last = cells.len().saturating_sub(1);
            for (i, cell) in cells.iter().enumerate() {
                match tint(i, cell) {
                    // The pair always closes, so an escape smuggled in through a
                    // daemon-supplied cell cannot outlive that cell.
                    Some(rgb) => line.push_str(&format!("{}{cell}{}", p.tint(rgb), p.reset)),
                    None => line.push_str(cell),
                }
                if i != last {
                    // No trailing padding on the final column.
                    let pad = widths[i].saturating_sub(cell.chars().count());
                    line.extend(std::iter::repeat_n(' ', pad + 2));
                }
            }
            line.trim_end().to_string()
        };
    // The header row is our own text, top to bottom, so it takes the brand's
    // primary tint as one escape pair around the finished line.
    let headers: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    let header_line = render_row(&headers, &|_, _| None);
    out.push_str(&format!("{}{header_line}{}", p.primary, p.reset));
    out.push('\n');
    for row in rows {
        out.push_str(&render_row(row, &tint));
        out.push('\n');
    }
    out
}

/// Brand tint for a lifecycle word the daemon reports. The vocabulary is
/// closed on purpose: a value outside it renders at the terminal default
/// rather than guessing, so an unexpected string can never claim the
/// "healthy" token.
fn status_tint(value: &str) -> Option<theme::Rgb> {
    let status = match value {
        "active" | "available" | "completed" | "online" | "true" => theme::Status::Ready,
        "assigned" | "running" | "working" => theme::Status::Working,
        "false" | "held" | "stale" => theme::Status::Warning,
        "error" | "failed" => theme::Status::Error,
        "cancelled" | "idle" | "offline" | "queued" => theme::Status::Idle,
        _ => return None,
    };
    Some(theme::status_token(status))
}

/// A [`render_table_tinted`] tint that paints exactly one column — the one
/// holding a lifecycle word — and leaves every other cell at the default.
fn tint_status_column(column: usize) -> impl Fn(usize, &str) -> Option<theme::Rgb> {
    move |index, cell| (index == column).then(|| status_tint(cell)).flatten()
}

/// A status word rendered for a detail line — tinted when [`status_tint`]
/// recognizes it, verbatim otherwise.
fn status_value(p: theme::Palette, value: &str) -> String {
    match status_tint(value) {
        Some(rgb) => format!("{}{value}{}", p.tint(rgb), p.reset),
        None => value.to_string(),
    }
}

/// The `  label` prefix of a `  label   value` detail line, carrying the
/// brand's field-label tint. Callers keep their literal gutter spacing, so
/// the plain and styled renders land every value in the same column.
fn field(p: theme::Palette, label: &str) -> String {
    format!("  {}{label}{}", p.field_label, p.reset)
}

/// A view's title line. Only the static phrase is tinted; any id spliced in
/// after it stays at the terminal default, because it is not our text.
fn title(p: theme::Palette, text: &str) -> String {
    format!("{}{text}{}", p.primary_strong, p.reset)
}

fn str_cell(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "—".to_string(),
        Some(other) => other.to_string(),
    }
}

// ── coven status ─────────────────────────────────────────────────────────────

pub(crate) fn run_status(json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    if json {
        let daemon_state = daemon::background_server_status(&coven_home)?;
        let live = match &daemon_state {
            Some(daemon::DaemonStatusState::Running(status)) => Some(status.clone()),
            _ => None,
        };
        let health = api_get_with_daemon(&coven_home, "/api/v1/health", live)?;
        let overview = api_get(&coven_home, "/api/v1/overview")?;
        // CLI-level composition of the two stable API bodies; see
        // docs/reference/cli-observe.md.
        return print_json(&serde_json::json!({
            "health": health,
            "overview": overview,
        }));
    }
    print!("{}", view_text_styled(&coven_home, ObserveView::Status)?);
    Ok(())
}

/// The daemon build identity to show on the status card, or `unknown`.
///
/// Defensive, and separate from the build-stamp fix in `api_health`: a daemon
/// built before that fix still answers `/api/v1/health` with the `0.0.0`
/// manifest placeholder, which reads as a real release while naming no build.
/// Treat it — and an absent, non-string, or blank field — as "the daemon did
/// not report a version" so the card never prints a meaningless `0.0.0`.
fn status_version(health: &Value) -> &str {
    let reported = health
        .get("covenVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if reported.is_empty() || reported == "0.0.0" {
        "unknown"
    } else {
        reported
    }
}

fn render_status(
    p: theme::Palette,
    daemon_state: Option<&daemon::DaemonStatusState>,
    health: &Value,
    overview: &Value,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("{}\n\n", title(p, "Coven status")));

    // The daemon state is a closed enum here, so it picks its brand status
    // semantic directly rather than round-tripping through a printed word.
    let (daemon_line, daemon_status) = match daemon_state {
        Some(daemon::DaemonStatusState::Running(status)) => (
            format!("running (pid {}, socket {})", status.pid, status.socket),
            theme::Status::Ready,
        ),
        Some(daemon::DaemonStatusState::Stale(status)) => (
            format!(
                "stale (pid {} is gone) — run `coven daemon restart`",
                status.pid
            ),
            theme::Status::Warning,
        ),
        None => (
            "not running — start it with `coven daemon start`".to_string(),
            theme::Status::Idle,
        ),
    };
    out.push_str(&format!(
        "{}     {}{daemon_line}{}\n",
        field(p, "daemon"),
        p.status(daemon_status),
        p.reset
    ));
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "version"),
        status_version(health)
    ));

    let count = |key: &str| overview.get(key).and_then(Value::as_u64).unwrap_or(0);
    out.push_str(&format!(
        "{}   {} open\n",
        field(p, "sessions"),
        count("open_sessions")
    ));
    let total_familiars = count("total_familiars");
    if total_familiars == 0 {
        out.push_str(&format!(
            "{}  none — add [[familiar]] entries to ~/.coven/familiars.toml\n",
            field(p, "familiars")
        ));
    } else {
        out.push_str(&format!(
            "{}  {} active / {} total\n",
            field(p, "familiars"),
            count("active_familiars"),
            total_familiars
        ));
    }
    out.push_str(&format!(
        "{}     {} installed\n",
        field(p, "skills"),
        count("skills_count")
    ));
    let research_iterations = count("research_iterations");
    if research_iterations > 0 {
        out.push_str(&format!(
            "{}   {} iterations (last Δ {})\n",
            field(p, "research"),
            research_iterations,
            overview
                .get("last_research_delta")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ));
    }
    if let Some(hub) = health.get("hub") {
        let nodes_total = hub.get("nodesTotal").and_then(Value::as_u64).unwrap_or(0);
        if nodes_total > 0 {
            out.push_str(&format!(
                "{}        {}/{} nodes available (details: coven hub status)\n",
                field(p, "hub"),
                hub.get("nodesAvailable")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                nodes_total
            ));
        }
    }

    out.push_str("\nNext: coven sessions · coven familiars · coven run <harness> \"<task>\"\n");
    out
}

// ── coven familiars / skills / memory / research ─────────────────────────────

pub(crate) fn run_familiars(id: Option<&str>, json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    match id {
        Some(id) => {
            let body = api_get(&coven_home, &format!("/api/v1/familiars/{id}/ward"))?;
            if json {
                return print_json(&body);
            }
            print!("{}", render_familiar_ward(theme::palette(), &body));
        }
        None => {
            if json {
                return print_json(&api_get(&coven_home, "/api/v1/familiars")?);
            }
            print!("{}", view_text_styled(&coven_home, ObserveView::Familiars)?);
        }
    }
    Ok(())
}

/// Human name for a Ward tier number (mirrors `ward::Tier`).
fn tier_label(tier: u64) -> &'static str {
    match tier {
        0 => "protected",
        1 => "reviewed",
        2 => "logged",
        3 => "free",
        _ => "unknown",
    }
}

fn render_familiar_ward(p: theme::Palette, body: &Value) -> String {
    let familiar = body
        .get("familiarId")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let ward = body.get("ward").cloned().unwrap_or(Value::Null);
    let mut out = String::new();
    out.push_str(&format!(
        "{} {familiar} {}\n\n",
        title(p, "Familiar"),
        title(p, "— Ward surface")
    ));
    out.push_str(&format!(
        "{}  {}\n",
        field(p, "workspace"),
        body.get("workspace").and_then(Value::as_str).unwrap_or("?")
    ));
    out.push_str(&format!(
        "{}  {}\n",
        field(p, "principal"),
        str_cell(&ward, "principalKeyFingerprint")
    ));
    if let Some(tier) = ward.get("defaultTier").and_then(Value::as_u64) {
        out.push_str(&format!(
            "{}  tier {tier} ({})\n",
            field(p, "unmatched"),
            tier_label(tier)
        ));
    }
    let surface = ward
        .get("surface")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Hand-laid header rather than `render_table`, so it takes the same
    // primary tint by hand.
    let surface_header = format!("{:<6} {:<10} path", "tier", "");
    out.push_str(&format!("\n  {}{surface_header}{}\n", p.primary, p.reset));
    for entry in &surface {
        let tier = entry
            .get("tier")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        out.push_str(&format!(
            "  {:<6} {:<10} {}\n",
            tier,
            tier_label(tier),
            entry.get("path").and_then(Value::as_str).unwrap_or("?")
        ));
    }
    let protected = ward
        .get("protectedSurface")
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    out.push_str(&format!("\n  protected: {protected}\n"));
    out
}

/// Column index of the roster's STATUS cell, the one cell here that carries
/// a lifecycle word.
const FAMILIARS_STATUS_COLUMN: usize = 3;

fn render_familiars(p: theme::Palette, body: &Value) -> String {
    let familiars = body.as_array().cloned().unwrap_or_default();
    if familiars.is_empty() {
        return "No familiars configured.\n\
                Create one with `coven familiar create <name>`, or add [[familiar]] entries to ~/.coven/familiars.toml.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = familiars
        .iter()
        .map(|f| {
            vec![
                str_cell(f, "id"),
                str_cell(f, "display_name"),
                str_cell(f, "role"),
                str_cell(f, "status"),
                str_cell(f, "memory_freshness"),
                theme::fit_chars(&str_cell(f, "description"), TEXT_CELL_LIMIT),
            ]
        })
        .collect();
    let mut out = render_table_tinted(
        p,
        &["ID", "NAME", "ROLE", "STATUS", "MEMORY", "DESCRIPTION"],
        &rows,
        tint_status_column(FAMILIARS_STATUS_COLUMN),
    );
    out.push_str(&format!(
        "\n{} familiar(s) · roster file: ~/.coven/familiars.toml\n",
        familiars.len()
    ));
    out
}

pub(crate) fn run_skills(json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    if json {
        return print_json(&api_get(&coven_home, "/api/v1/skills")?);
    }
    print!("{}", view_text_styled(&coven_home, ObserveView::Skills)?);
    Ok(())
}

fn render_skills(p: theme::Palette, body: &Value) -> String {
    let skills = body.as_array().cloned().unwrap_or_default();
    if skills.is_empty() {
        return "No skills installed.\n\
                Skills live under ~/.coven/skills/<id>/metadata.json.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = skills
        .iter()
        .map(|s| {
            vec![
                str_cell(s, "id"),
                str_cell(s, "version"),
                str_cell(s, "category"),
                str_cell(s, "owner"),
                theme::fit_chars(&str_cell(s, "description"), TEXT_CELL_LIMIT),
            ]
        })
        .collect();
    let mut out = render_table(
        p,
        &["ID", "VERSION", "CATEGORY", "OWNER", "DESCRIPTION"],
        &rows,
    );
    out.push_str(&format!("\n{} skill(s)\n", skills.len()));
    out
}

pub(crate) fn run_memory(json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    if json {
        return print_json(&api_get(&coven_home, "/api/v1/memory")?);
    }
    print!("{}", view_text_styled(&coven_home, ObserveView::Memory)?);
    Ok(())
}

fn render_memory(p: theme::Palette, body: &Value) -> String {
    let files = body.as_array().cloned().unwrap_or_default();
    if files.is_empty() {
        return "No memory files.\n\
                Familiars keep durable notes under ~/.coven/memory/<familiar>/.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = files
        .iter()
        .map(|m| {
            vec![
                str_cell(m, "familiar_id"),
                str_cell(m, "title"),
                str_cell(m, "updated_at"),
                theme::fit_chars(&str_cell(m, "excerpt"), TEXT_CELL_LIMIT),
            ]
        })
        .collect();
    let mut out = render_table(p, &["FAMILIAR", "TITLE", "UPDATED", "EXCERPT"], &rows);
    out.push_str(&format!("\n{} memory file(s)\n", files.len()));
    out
}

pub(crate) fn run_research(json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    if json {
        return print_json(&api_get(&coven_home, "/api/v1/research")?);
    }
    print!("{}", view_text_styled(&coven_home, ObserveView::Research)?);
    Ok(())
}

fn render_research(p: theme::Palette, body: &Value) -> String {
    let rows_json = body.as_array().cloned().unwrap_or_default();
    if rows_json.is_empty() {
        return "No research log.\n\
                Rows come from ~/.coven/research/results.tsv.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = rows_json
        .iter()
        .map(|r| {
            vec![
                r.get("iteration")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                theme::fit_chars(&str_cell(r, "topic"), TEXT_CELL_LIMIT),
                str_cell(r, "score"),
                str_cell(r, "delta"),
                str_cell(r, "decision"),
                str_cell(r, "source"),
            ]
        })
        .collect();
    let mut out = render_table(
        p,
        &["ITER", "TOPIC", "SCORE", "DELTA", "DECISION", "SOURCE"],
        &rows,
    );
    out.push_str(&format!("\n{} research iteration(s)\n", rows_json.len()));
    out
}

// ── coven ward pending ───────────────────────────────────────────────────────

pub(crate) fn run_ward_pending(id: Option<&str>, json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    match id {
        Some(id) => {
            let body = api_get(&coven_home, &format!("/api/v1/threads/proposals/{id}"))?;
            if json {
                return print_json(&body);
            }
            print!("{}", render_ward_proposal(&body["proposal"]));
        }
        None => {
            let body = api_get(&coven_home, "/api/v1/threads/proposals")?;
            if json {
                return print_json(&body);
            }
            print!("{}", render_ward_pending(&body));
        }
    }
    Ok(())
}

fn render_ward_pending(body: &Value) -> String {
    let proposals = body
        .get("proposals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if proposals.is_empty() {
        return concat!(
            "No pending Ward proposals.\n",
            "Held Tier-0/Tier-1 writes stage here for the principal's decision.\n"
        )
        .to_string();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:<38} {:<12} {:<10} {:<10} {:<22} targets\n",
        "proposal", "familiar", "review", "probes", "staged"
    ));
    for proposal in &proposals {
        if let Some(degraded) = proposal.get("degraded") {
            out.push_str(&format!(
                "{:<38} (degraded: {})\n",
                str_cell(degraded, "file"),
                str_cell(degraded, "reason"),
            ));
            continue;
        }
        out.push_str(&format!(
            "{:<38} {:<12} {:<10} {:<10} {:<22} {}\n",
            str_cell(proposal, "proposalId"),
            str_cell(proposal, "familiarId"),
            str_cell(proposal, "reviewKind"),
            proposal
                .get("probeSummary")
                .map(|summary| str_cell(summary, "status"))
                .unwrap_or_else(|| "unscored".to_string()),
            str_cell(proposal, "stagedAt"),
            proposal
                .get("targets")
                .and_then(Value::as_array)
                .map(|targets| targets
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default(),
        ));
    }
    out.push_str(
        "\nDecide: coven ward approve <id> [--note \"rationale\"] · \
         coven ward reject <id> [--note \"reason\"]\n",
    );
    if body.get("hasMore").and_then(Value::as_bool) == Some(true) {
        out.push_str(
            "\nMore pending proposals remain. Use the API `nextCursor` with \
             `GET /api/v1/threads/proposals?cursor=...` to fetch the next bounded page.\n",
        );
    }
    out
}

fn render_ward_proposal(proposal: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Ward proposal {}\n\n",
        str_cell(proposal, "proposalId")
    ));
    out.push_str(&format!(
        "  familiar   {}\n",
        str_cell(proposal, "familiarId")
    ));
    out.push_str(&format!(
        "  review     {}\n",
        str_cell(proposal, "reviewKind")
    ));
    out.push_str(&format!("  writer     {}\n", str_cell(proposal, "writer")));
    out.push_str(&format!(
        "  staged     {}\n",
        str_cell(proposal, "stagedAt")
    ));
    out.push_str("  targets\n");
    if let Some(targets) = proposal.get("targets").and_then(Value::as_array) {
        for target in targets.iter().filter_map(Value::as_str) {
            out.push_str(&format!("    {target}\n"));
        }
    }
    out.push_str(&format!(
        "  probe set  {}\n",
        proposal
            .get("probeSummary")
            .map(|summary| str_cell(summary, "status"))
            .unwrap_or_else(|| "unscored".to_string())
    ));
    if let Some(reason) = proposal
        .get("probeEvidenceDegraded")
        .and_then(|degraded| degraded.get("reason"))
        .and_then(Value::as_str)
    {
        out.push_str(&format!("  probe evidence degraded: {reason}\n"));
    }
    out.push_str("  probes\n");
    let probes = proposal
        .get("probes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if probes.is_empty() {
        out.push_str("    unscored (no staged probe evidence)\n");
    }
    for report in &probes {
        out.push_str(&format!(
            "    {} [{}]\n",
            str_cell(report, "surface"),
            str_cell(report, "status")
        ));
        out.push_str(&format!(
            "      baseline {}\n",
            report
                .get("baselineSha256")
                .and_then(Value::as_str)
                .unwrap_or("(absent)")
        ));
        out.push_str(&format!(
            "      proposed {}\n",
            str_cell(report, "proposedSha256")
        ));
        if let Some(error) = report.get("error").and_then(Value::as_str) {
            out.push_str(&format!("      error    {error}\n"));
        }
        for result in report
            .get("results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            out.push_str(&format!(
                "      {} [{}] — {}\n",
                str_cell(result, "id"),
                str_cell(result, "status"),
                str_cell(result, "summary")
            ));
            if let Some(detail) = result.get("detail").filter(|detail| !detail.is_null()) {
                out.push_str(&format!("        {}\n", detail));
            }
        }
    }
    out
}

// ── coven ward audit ─────────────────────────────────────────────────────────

pub(crate) fn run_ward_audit(
    familiar_id: &str,
    limit: Option<u32>,
    event: Option<&str>,
    json: bool,
) -> Result<()> {
    let coven_home = coven_home_dir()?;
    let path = ward_audit_path(familiar_id, limit, event)?;
    let body = api_get(&coven_home, &path)?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_ward_audit(&body));
    Ok(())
}

fn ward_audit_path(familiar_id: &str, limit: Option<u32>, event: Option<&str>) -> Result<String> {
    if familiar_id.is_empty()
        || familiar_id.bytes().any(|byte| {
            byte.is_ascii_whitespace()
                || byte.is_ascii_control()
                || matches!(byte, b'/' | b'\\' | b'?' | b'#' | b'%')
        })
    {
        bail!(
            "familiar id must be a non-empty URL path segment without delimiters, whitespace, or control characters"
        );
    }
    let mut path = format!("/api/v1/familiars/{familiar_id}/audit");
    let mut params = Vec::new();
    if let Some(limit) = limit {
        params.push(format!("limit={limit}"));
    }
    if let Some(event) = event {
        crate::api::validate_ward_audit_event_tag(event)
            .with_context(|| "--event must be a known lowercase ASCII ward_audit event tag")?;
        params.push(format!("event={event}"));
    }
    if !params.is_empty() {
        path.push('?');
        path.push_str(&params.join("&"));
    }
    Ok(path)
}

fn render_ward_audit(body: &Value) -> String {
    let records = body
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if records.is_empty() {
        return concat!(
            "No matching ward_audit rows.\n",
            "Applied Tier-2 writes, gate verdicts, and proposal events land here\n",
            "(append-only, RFC-0001 §5.6).\n"
        )
        .to_string();
    }
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|record| {
            let surfaces = record
                .get("filesTouched")
                .and_then(Value::as_array)
                .map(|files| {
                    files
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            vec![
                record
                    .get("id")
                    .and_then(Value::as_i64)
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                str_cell(record, "eventType"),
                str_cell(record, "tier"),
                str_cell(record, "decision"),
                theme::fit_chars(&surfaces, TEXT_CELL_LIMIT),
                str_cell(record, "decidedAt"),
            ]
        })
        .collect();
    // Deliberately plain: the Ward surfaces are outside this change's scope
    // (their sibling views hand-lay their own columns), so they keep the
    // byte-for-byte output they have today until they are styled as a set.
    let mut out = render_table(
        theme::Palette::plain(),
        &["ID", "EVENT", "TIER", "DECISION", "SURFACES", "DECIDED"],
        &rows,
    );
    out.push_str(&format!("\n{} audit row(s), newest first\n", records.len()));
    out
}

// ── coven calls ──────────────────────────────────────────────────────────────

pub(crate) fn run_calls(
    id: Option<&str>,
    session: Option<&str>,
    familiar: Option<&str>,
    json: bool,
) -> Result<()> {
    let coven_home = coven_home_dir()?;
    match id {
        Some(id) => {
            let body = api_get(&coven_home, &format!("/api/v1/coven-calls/{id}"))?;
            if json {
                return print_json(&body);
            }
            print!("{}", render_call_detail(theme::palette(), &body));
        }
        None => {
            let body = api_get(&coven_home, &calls_list_path(session, familiar))?;
            if json {
                return print_json(&body);
            }
            let render = if session.is_some() || familiar.is_some() {
                render_filtered_calls
            } else {
                render_calls
            };
            print!("{}", render(theme::palette(), &body));
        }
    }
    Ok(())
}

/// The list route, narrowed by the filters that were given.
fn calls_list_path(session: Option<&str>, familiar: Option<&str>) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in [("sessionId", session), ("familiarId", familiar)] {
        if let Some(value) = value {
            query.append_pair(key, value);
        }
    }
    match query.finish() {
        query if query.is_empty() => "/api/v1/coven-calls".to_string(),
        query => format!("/api/v1/coven-calls?{query}"),
    }
}

/// Column index of the delegation ledger's STATUS cell.
const CALLS_STATUS_COLUMN: usize = 2;

fn render_calls(p: theme::Palette, body: &Value) -> String {
    let calls = body
        .get("calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if calls.is_empty() {
        return "No delegation calls recorded.\n\
                Calls appear here when one familiar delegates work to another through Cast.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = calls
        .iter()
        .map(|c| {
            vec![
                str_cell(c, "id"),
                format!(
                    "{} → {}",
                    str_cell(c, "callerFamiliarId"),
                    str_cell(c, "calleeFamiliarId")
                ),
                str_cell(c, "status"),
                str_cell(c, "createdAt"),
                theme::fit_chars(&str_cell(c, "request"), TEXT_CELL_LIMIT),
            ]
        })
        .collect();
    let mut out = render_table_tinted(
        p,
        &["ID", "CALL", "STATUS", "CREATED", "REQUEST"],
        &rows,
        tint_status_column(CALLS_STATUS_COLUMN),
    );
    out.push_str(&format!(
        "\n{} call(s) · detail: coven calls <id>\n",
        calls.len()
    ));
    out
}

/// [`render_calls`] for a narrowed list, where an empty result says nothing
/// about whether any call was ever recorded.
fn render_filtered_calls(p: theme::Palette, body: &Value) -> String {
    let none = body
        .get("calls")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if none {
        return "No delegation calls match.\n".to_string();
    }
    render_calls(p, body)
}

fn render_call_detail(p: theme::Palette, body: &Value) -> String {
    let call = body.get("call").cloned().unwrap_or(Value::Null);
    let mut out = String::new();
    out.push_str(&format!(
        "{} {}\n\n",
        title(p, "Coven call"),
        str_cell(&call, "id")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "caller"),
        str_cell(&call, "callerFamiliarId")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "callee"),
        str_cell(&call, "calleeFamiliarId")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "status"),
        status_value(p, &str_cell(&call, "status"))
    ));
    if call.get("statusSource").and_then(Value::as_str) == Some("session") {
        // The API derived this status from the callee session on this read.
        out.push_str(&format!(
            "{}       from the callee session; the ledger still says running\n",
            field(p, "note")
        ));
    }
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "created"),
        str_cell(&call, "createdAt")
    ));
    if call.get("endedAt").and_then(Value::as_str).is_some() {
        out.push_str(&format!(
            "{}      {}\n",
            field(p, "ended"),
            str_cell(&call, "endedAt")
        ));
    }
    if let Some(session) = call.get("sessionId").and_then(Value::as_str) {
        out.push_str(&format!(
            "{}    {session} (coven sessions show {session})\n",
            field(p, "session")
        ));
    }
    out.push_str(&format!(
        "\n{}\n    {}\n",
        field(p, "request"),
        str_cell(&call, "request")
    ));
    if let Some(artifact) = call.get("artifact").and_then(Value::as_str) {
        let cut = if call.get("artifactTruncated").and_then(Value::as_bool) == Some(true) {
            " (cut at 16 KiB)"
        } else {
            ""
        };
        out.push_str(&format!(
            "\n{}{cut}\n    {artifact}\n",
            field(p, "artifact")
        ));
    }
    out
}

// ── coven hub ────────────────────────────────────────────────────────────────

pub(crate) fn run_hub_status(json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    if json {
        return print_json(&api_get(&coven_home, "/api/v1/hub/status")?);
    }
    print!("{}", view_text_styled(&coven_home, ObserveView::HubStatus)?);
    Ok(())
}

/// Column index of the hub overview node table's AVAILABLE cell.
const HUB_STATUS_AVAILABLE_COLUMN: usize = 1;

fn render_hub_status(p: theme::Palette, body: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!("{}\n\n", title(p, "Hub status")));
    out.push_str(&format!(
        "{}       {}\n",
        field(p, "role"),
        str_cell(body, "role")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "hub id"),
        str_cell(body, "hubId")
    ));
    let total = body.get("nodesTotal").and_then(Value::as_u64).unwrap_or(0);
    let available = body
        .get("nodesAvailable")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    out.push_str(&format!(
        "{}      {available}/{total} available\n",
        field(p, "nodes")
    ));
    if let Some(queue) = body.get("globalQueue") {
        let n = |key: &str| queue.get(key).and_then(Value::as_u64).unwrap_or(0);
        out.push_str(&format!(
            "{}      {} queued · {} assigned · {} held ({} total)\n",
            field(p, "queue"),
            n("queued"),
            n("assigned"),
            n("held"),
            n("total")
        ));
    }
    if total == 0 {
        out.push_str(
            "\nNo executor nodes registered — this daemon is running single-host.\n\
             See docs/HUB-OPERATIONS.md to register nodes.\n",
        );
        return out;
    }
    let nodes = body
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rows: Vec<Vec<String>> = nodes
        .iter()
        .map(|n| {
            vec![
                str_cell(n, "nodeId"),
                str_cell(n, "available"),
                str_cell(n, "queuePressure"),
                str_cell(n, "lastHealthAt"),
            ]
        })
        .collect();
    out.push('\n');
    out.push_str(&render_table_tinted(
        p,
        &["NODE", "AVAILABLE", "PRESSURE", "LAST HEALTH"],
        &rows,
        tint_status_column(HUB_STATUS_AVAILABLE_COLUMN),
    ));
    out
}

pub(crate) fn run_hub_nodes(id: Option<&str>, json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    match id {
        Some(id) => {
            let body = api_get(&coven_home, &format!("/api/v1/hub/nodes/{id}"))?;
            if json {
                return print_json(&body);
            }
            print!("{}", render_hub_node_detail(theme::palette(), &body));
        }
        None => {
            let body = api_get(&coven_home, "/api/v1/hub/nodes")?;
            if json {
                return print_json(&body);
            }
            print!("{}", render_hub_nodes(theme::palette(), &body));
        }
    }
    Ok(())
}

/// Column index of the node table's AVAILABLE cell.
const HUB_NODES_AVAILABLE_COLUMN: usize = 3;

fn render_hub_nodes(p: theme::Palette, body: &Value) -> String {
    let nodes = body
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if nodes.is_empty() {
        return "No executor nodes registered.\n\
                Register nodes over the hub API — see docs/HUB-OPERATIONS.md.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = nodes
        .iter()
        .map(|n| {
            let capabilities = n
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|caps| {
                    caps.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_else(|| "—".to_string());
            vec![
                str_cell(n, "nodeId"),
                str_cell(n, "role"),
                str_cell(n, "transport"),
                str_cell(n, "available"),
                str_cell(n, "queuePressure"),
                capabilities,
                str_cell(n, "updatedAt"),
            ]
        })
        .collect();
    let mut out = render_table_tinted(
        p,
        &[
            "NODE",
            "ROLE",
            "TRANSPORT",
            "AVAILABLE",
            "PRESSURE",
            "CAPABILITIES",
            "UPDATED",
        ],
        &rows,
        tint_status_column(HUB_NODES_AVAILABLE_COLUMN),
    );
    out.push_str(&format!(
        "\n{} node(s) · detail: coven hub nodes <id>\n",
        nodes.len()
    ));
    out
}

/// Joined string list from a JSON array field, or an em dash when absent.
fn list_cell(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|joined| !joined.is_empty())
        .unwrap_or_else(|| "—".to_string())
}

fn render_hub_node_detail(p: theme::Palette, node: &Value) -> String {
    let node_id = str_cell(node, "nodeId");
    let mut out = String::new();
    out.push_str(&format!("{} {node_id}\n\n", title(p, "Hub node")));
    out.push_str(&format!(
        "{}          {}\n",
        field(p, "role"),
        str_cell(node, "role")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "transport"),
        str_cell(node, "transport")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "available"),
        status_value(p, &str_cell(node, "available"))
    ));
    out.push_str(&format!(
        "{}      {}\n",
        field(p, "pressure"),
        str_cell(node, "queuePressure")
    ));
    out.push_str(&format!(
        "{}  {}\n",
        field(p, "capabilities"),
        list_cell(node, "capabilities")
    ));
    out.push_str(&format!(
        "{}   {}\n",
        field(p, "last health"),
        str_cell(node, "lastHealthAt")
    ));
    if node.get("lastError").and_then(Value::as_str).is_some() {
        out.push_str(&format!(
            "{}    {}\n",
            field(p, "last error"),
            str_cell(node, "lastError")
        ));
    }
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "registered"),
        str_cell(node, "registeredAt")
    ));
    out.push_str(&format!(
        "{}       {}\n",
        field(p, "updated"),
        str_cell(node, "updatedAt")
    ));
    out.push_str(&format!(
        "\n  jobs: coven hub jobs --state assigned · full record: coven hub nodes {node_id} --json\n"
    ));
    out
}

pub(crate) fn run_hub_jobs(id: Option<&str>, state: Option<&str>, json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    if let Some(id) = id {
        let body = api_get(&coven_home, &format!("/api/v1/hub/jobs/{id}"))?;
        if json {
            return print_json(&body);
        }
        print!("{}", render_hub_job_detail(theme::palette(), &body));
        return Ok(());
    }
    let path = match state {
        Some(state) => format!("/api/v1/hub/jobs?state={state}"),
        None => "/api/v1/hub/jobs".to_string(),
    };
    let body = api_get(&coven_home, &path)?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_hub_jobs(theme::palette(), &body));
    Ok(())
}

/// Column index of the job table's STATE cell.
const HUB_JOBS_STATE_COLUMN: usize = 1;

fn render_hub_jobs(p: theme::Palette, body: &Value) -> String {
    let jobs = body
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if jobs.is_empty() {
        return "No hub jobs found.\n\
                Jobs are enqueued over the hub API — see docs/HUB-OPERATIONS.md.\n"
            .to_string();
    }
    let rows: Vec<Vec<String>> = jobs
        .iter()
        .map(|j| {
            vec![
                str_cell(j, "jobId"),
                str_cell(j, "state"),
                str_cell(j, "priority"),
                str_cell(j, "assignedNodeId"),
                str_cell(j, "loopId"),
                str_cell(j, "updatedAt"),
            ]
        })
        .collect();
    let mut out = render_table_tinted(
        p,
        &["JOB", "STATE", "PRIORITY", "NODE", "LOOP", "UPDATED"],
        &rows,
        tint_status_column(HUB_JOBS_STATE_COLUMN),
    );
    out.push_str(&format!(
        "\n{} job(s) · detail: coven hub jobs <id> · filter with --state <queued|assigned|held|completed|failed|cancelled>\n",
        jobs.len()
    ));
    out
}

/// Character budget for free-text/JSON previews in detail views. Wider than
/// [`TEXT_CELL_LIMIT`] because detail lines own the whole row; `--json` is the
/// escape hatch for the full record.
const DETAIL_TEXT_LIMIT: usize = 160;

fn render_hub_job_detail(p: theme::Palette, job: &Value) -> String {
    let job_id = str_cell(job, "jobId");
    let mut out = String::new();
    out.push_str(&format!("{} {job_id}\n\n", title(p, "Hub job")));
    out.push_str(&format!(
        "{}      {}\n",
        field(p, "state"),
        status_value(p, &str_cell(job, "state"))
    ));
    out.push_str(&format!(
        "{}   {}\n",
        field(p, "priority"),
        str_cell(job, "priority")
    ));
    out.push_str(&format!(
        "{}   {}\n",
        field(p, "requires"),
        list_cell(job, "requiredCapabilities")
    ));
    out.push_str(&format!(
        "{}       {}\n",
        field(p, "node"),
        str_cell(job, "assignedNodeId")
    ));
    out.push_str(&format!(
        "{}       {}\n",
        field(p, "loop"),
        str_cell(job, "loopId")
    ));
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "created"),
        str_cell(job, "createdAt")
    ));
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "updated"),
        str_cell(job, "updatedAt")
    ));
    if let Some(route) = job.get("route").filter(|route| !route.is_null()) {
        out.push_str(&format!("\n{}\n", field(p, "route")));
        out.push_str(&format!(
            "  {}       {}\n",
            field(p, "node"),
            str_cell(route, "nodeId")
        ));
        out.push_str(&format!(
            "  {}   {}\n",
            field(p, "decision"),
            str_cell(route, "decisionId")
        ));
        out.push_str(&format!(
            "  {}     {}\n",
            field(p, "reason"),
            theme::fit_chars(&str_cell(route, "reason"), DETAIL_TEXT_LIMIT)
        ));
    }
    if let Some(payload) = job.get("payload").filter(|payload| !payload.is_null()) {
        out.push_str(&format!(
            "\n{}\n    {}\n",
            field(p, "payload"),
            theme::fit_chars(&payload.to_string(), DETAIL_TEXT_LIMIT)
        ));
    }
    out.push_str(&format!(
        "\n  dispatch record: coven hub dispatch {job_id} · full record: coven hub jobs {job_id} --json\n"
    ));
    out
}

pub(crate) fn run_hub_dispatch(job_id: &str, json: bool) -> Result<()> {
    let body = api_get(
        &coven_home_dir()?,
        &format!("/api/v1/hub/dispatches/{job_id}"),
    )?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_hub_dispatch(theme::palette(), &body));
    Ok(())
}

fn render_hub_dispatch(p: theme::Palette, body: &Value) -> String {
    let job_id = str_cell(body, "jobId");
    let mut out = String::new();
    out.push_str(&format!("{} {job_id}\n\n", title(p, "Executor dispatch")));
    out.push_str(&format!(
        "{}       {}\n",
        field(p, "node"),
        str_cell(body, "nodeId")
    ));
    out.push_str(&format!(
        "{}     {}\n",
        field(p, "status"),
        status_value(p, &str_cell(body, "status"))
    ));
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "created"),
        str_cell(body, "createdAt")
    ));
    out.push_str(&format!(
        "{}    {}\n",
        field(p, "updated"),
        str_cell(body, "updatedAt")
    ));
    if let Some(job) = body.get("job").filter(|job| !job.is_null()) {
        out.push_str(&format!(
            "\n{}\n    {}\n",
            field(p, "job spec"),
            theme::fit_chars(&job.to_string(), DETAIL_TEXT_LIMIT)
        ));
    }
    match body.get("envelope").filter(|envelope| !envelope.is_null()) {
        Some(envelope) => out.push_str(&format!(
            "\n{}\n    {}\n",
            field(p, "result envelope"),
            theme::fit_chars(&envelope.to_string(), DETAIL_TEXT_LIMIT)
        )),
        None => out.push_str(&format!(
            "\n{}\n    — (no result reported yet)\n",
            field(p, "result envelope")
        )),
    }
    out.push_str(&format!(
        "\n  full record: coven hub dispatch {job_id} --json\n"
    ));
    out
}

pub(crate) fn run_hub_routing(json: bool) -> Result<()> {
    let body = api_get(&coven_home_dir()?, "/api/v1/hub/routing")?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_hub_routing(theme::palette(), &body));
    Ok(())
}

fn render_hub_routing(p: theme::Palette, body: &Value) -> String {
    let routes = body
        .get("routes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if routes.is_empty() {
        return "No routing decisions recorded.\n".to_string();
    }
    let rows: Vec<Vec<String>> = routes
        .iter()
        .map(|r| {
            vec![
                str_cell(r, "jobId"),
                str_cell(r, "nodeId"),
                str_cell(r, "decisionId"),
                theme::fit_chars(&str_cell(r, "reason"), TEXT_CELL_LIMIT),
                str_cell(r, "updatedAt"),
            ]
        })
        .collect();
    let mut out = render_table(p, &["JOB", "NODE", "DECISION", "REASON", "UPDATED"], &rows);
    out.push_str(&format!("\n{} route(s)\n", routes.len()));
    out
}

// ── coven scheduler decision/loop ────────────────────────────────────────────

pub(crate) fn run_scheduler_decision(decision_id: &str, json: bool) -> Result<()> {
    let body = api_get(
        &coven_home_dir()?,
        &format!("/api/v1/scheduler/decisions/{decision_id}"),
    )?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_scheduler_decision(&body));
    Ok(())
}

/// Render a `{ role, nodeId? }` scheduler target as `nodeId (role)`.
fn target_cell(body: &Value) -> String {
    let target = body.get("target").cloned().unwrap_or(Value::Null);
    let role = str_cell(&target, "role");
    match target.get("nodeId").and_then(Value::as_str) {
        Some(node_id) => format!("{node_id} ({role})"),
        None => role,
    }
}

fn render_scheduler_decision(body: &Value) -> String {
    let id = str_cell(body, "decisionId");
    let mut out = String::new();
    out.push_str(&format!("Scheduler decision {id}\n\n"));
    out.push_str(&format!("  job      {}\n", str_cell(body, "jobId")));
    out.push_str(&format!("  target   {}\n", target_cell(body)));
    out.push_str(&format!(
        "  reason   {}\n",
        theme::fit_chars(&str_cell(body, "reason"), DETAIL_TEXT_LIMIT)
    ));
    out.push_str(&format!("  created  {}\n", str_cell(body, "createdAt")));
    if let Some(inputs) = body.get("inputs").filter(|inputs| !inputs.is_null()) {
        out.push_str(&format!(
            "\n  inputs\n    {}\n",
            theme::fit_chars(&inputs.to_string(), DETAIL_TEXT_LIMIT)
        ));
    }
    out.push_str(&format!(
        "\n  full record: coven scheduler decision {id} --json\n"
    ));
    out
}

pub(crate) fn run_scheduler_loop(loop_id: &str, json: bool) -> Result<()> {
    let body = api_get(
        &coven_home_dir()?,
        &format!("/api/v1/scheduler/loops/{loop_id}"),
    )?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_scheduler_loop(&body));
    Ok(())
}

fn render_scheduler_loop(body: &Value) -> String {
    let id = str_cell(body, "loopId");
    let mut out = String::new();
    out.push_str(&format!("Scheduler loop {id}\n\n"));
    out.push_str(&format!("  state     {}\n", str_cell(body, "state")));
    out.push_str(&format!("  job       {}\n", str_cell(body, "jobId")));
    out.push_str(&format!("  decision  {}\n", str_cell(body, "decisionId")));
    out.push_str(&format!("  target    {}\n", target_cell(body)));
    out.push_str(&format!(
        "  reason    {}\n",
        theme::fit_chars(&str_cell(body, "reason"), DETAIL_TEXT_LIMIT)
    ));
    if let Some(subqueue) = body
        .get("preservedSubqueue")
        .filter(|subqueue| !subqueue.is_null())
    {
        let job_ids = subqueue
            .get("jobIds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let jobs = job_ids
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "  preserved {} job(s) on {}{}\n",
            job_ids.len(),
            str_cell(subqueue, "nodeId"),
            if jobs.is_empty() {
                String::new()
            } else {
                format!(": {}", theme::fit_chars(&jobs, TEXT_CELL_LIMIT))
            }
        ));
    }
    out.push_str(&format!("  created   {}\n", str_cell(body, "createdAt")));
    out.push_str(&format!("  updated   {}\n", str_cell(body, "updatedAt")));
    out.push_str(&format!(
        "\n  full record: coven scheduler loop {id} --json\n"
    ));
    out
}

// ── coven travel state ───────────────────────────────────────────────────────

pub(crate) fn run_travel_state(
    client_id: &str,
    profile_id: Option<&str>,
    json: bool,
) -> Result<()> {
    let mut path = format!("/api/v1/travel/state?clientId={client_id}");
    if let Some(profile_id) = profile_id {
        path.push_str(&format!("&profileId={profile_id}"));
    }
    let body = api_get(&coven_home_dir()?, &path)?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_travel_state(client_id, &body));
    Ok(())
}

fn render_travel_state(client_id: &str, body: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!("Travel state for client {client_id}\n\n"));
    out.push_str(&format!("  state      {}\n", str_cell(body, "state")));
    out.push_str(&format!("  profile    {}\n", str_cell(body, "profileId")));
    out.push_str(&format!(
        "  freshness  {}\n",
        str_cell(body, "profileFreshness")
    ));
    if let Some(pending) = body.get("pendingDeltaBytes").and_then(Value::as_u64) {
        out.push_str(&format!("  pending    {pending} delta byte(s)\n"));
    }
    let hub = match body.get("hubReachable").and_then(Value::as_bool) {
        Some(true) => "reachable",
        Some(false) => "unreachable",
        None => "—",
    };
    out.push_str(&format!("  hub        {hub}\n"));
    let execution = match body.get("travelExecutionAllowed").and_then(Value::as_bool) {
        Some(true) => "allowed",
        Some(false) => "blocked (profile expired)",
        None => "—",
    };
    out.push_str(&format!("  execution  {execution}\n"));
    if let Some(error) = body.get("lastSyncError").and_then(Value::as_str) {
        out.push_str(&format!("  sync error {error}\n"));
    }
    out.push_str(&format!(
        "\n  full record: coven travel state --client {client_id} --json\n"
    ));
    out
}

// ── coven sessions show/events/log ───────────────────────────────────────────

pub(crate) fn run_session_show(reference: &str, json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    let session_id = resolve_full_session_id(reference)?;
    let body = api_get(&coven_home, &format!("/api/v1/sessions/{session_id}"))?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_session_detail(&body));
    Ok(())
}

fn render_session_detail(body: &Value) -> String {
    let mut out = String::new();
    let id = str_cell(body, "id");
    out.push_str(&format!("Session {id}\n\n"));
    out.push_str(&format!("  title       {}\n", str_cell(body, "title")));
    out.push_str(&format!("  status      {}\n", str_cell(body, "status")));
    out.push_str(&format!("  harness     {}\n", str_cell(body, "harness")));
    out.push_str(&format!(
        "  project     {}\n",
        str_cell(body, "project_root")
    ));
    if let Some(familiar) = body.get("familiar_id").and_then(Value::as_str) {
        out.push_str(&format!("  familiar    {familiar}\n"));
    }
    if let Some(labels) = body.get("labels").and_then(Value::as_array) {
        if !labels.is_empty() {
            let joined = labels
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("  labels      {joined}\n"));
        }
    }
    out.push_str(&format!("  visibility  {}\n", str_cell(body, "visibility")));
    out.push_str(&format!("  created     {}\n", str_cell(body, "created_at")));
    out.push_str(&format!("  updated     {}\n", str_cell(body, "updated_at")));
    if let Some(exit_code) = body.get("exit_code").and_then(Value::as_i64) {
        out.push_str(&format!("  exit code   {exit_code}\n"));
    }
    if let Some(archived) = body.get("archived_at").and_then(Value::as_str) {
        out.push_str(&format!("  archived    {archived}\n"));
    }
    out.push_str(&format!(
        "\nNext: coven attach {id} · coven sessions events {id} · coven sessions log {id}\n"
    ));
    out
}

pub(crate) fn run_session_events(
    reference: &str,
    after_seq: Option<u64>,
    limit: Option<u64>,
    json: bool,
) -> Result<()> {
    let coven_home = coven_home_dir()?;
    let session_id = resolve_full_session_id(reference)?;
    let mut query = Vec::new();
    if let Some(after_seq) = after_seq {
        query.push(format!("afterSeq={after_seq}"));
    }
    if let Some(limit) = limit {
        query.push(format!("limit={limit}"));
    }
    let path = if query.is_empty() {
        format!("/api/v1/sessions/{session_id}/events")
    } else {
        format!("/api/v1/sessions/{session_id}/events?{}", query.join("&"))
    };
    let body = api_get(&coven_home, &path)?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_session_events(&body));
    Ok(())
}

fn render_session_events(body: &Value) -> String {
    let events = body
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if events.is_empty() {
        return "No events recorded for this session yet.\n".to_string();
    }
    let rows: Vec<Vec<String>> = events
        .iter()
        .map(|e| {
            let payload = e
                .get("payload_json")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .replace(['\n', '\r'], " ");
            vec![
                e.get("seq")
                    .and_then(Value::as_i64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                str_cell(e, "created_at"),
                str_cell(e, "kind"),
                theme::fit_chars(payload.trim(), 64),
            ]
        })
        .collect();
    // Deliberately plain: the `sessions` views are outside this change's
    // scope and keep the byte-for-byte output they have today.
    let mut out = render_table(
        theme::Palette::plain(),
        &["SEQ", "CREATED", "KIND", "PAYLOAD"],
        &rows,
    );
    let mut footer = format!("\n{} event(s)", events.len());
    if body.get("hasMore").and_then(Value::as_bool) == Some(true) {
        if let Some(cursor) = body.pointer("/nextCursor/afterSeq").and_then(Value::as_i64) {
            footer.push_str(&format!(" · more: --after-seq {cursor}"));
        }
    }
    footer.push('\n');
    out.push_str(&footer);
    out
}

pub(crate) fn run_session_log(reference: &str, json: bool) -> Result<()> {
    let coven_home = coven_home_dir()?;
    let session_id = resolve_full_session_id(reference)?;
    let body = api_get(&coven_home, &format!("/api/v1/sessions/{session_id}/log"))?;
    if json {
        return print_json(&body);
    }
    print!("{}", render_session_log(&body));
    Ok(())
}

fn render_session_log(body: &Value) -> String {
    let lines = body.as_array().cloned().unwrap_or_default();
    if lines.is_empty() {
        return "No log lines recorded for this session yet.\n".to_string();
    }
    let mut out = String::new();
    for line in &lines {
        out.push_str(&format!(
            "{} [{}] {}\n",
            str_cell(line, "ts"),
            str_cell(line, "level"),
            str_cell(line, "message")
        ));
    }
    out
}

/// Resolve a full or unique-prefix session reference to a full session id,
/// reusing the lifecycle commands' resolver so hints stay consistent.
fn resolve_full_session_id(reference: &str) -> Result<String> {
    let store_path = crate::coven_store_path()?;
    let conn = crate::store::open_store(&store_path)?;
    let session = crate::resolve_session_ref(&conn, reference)?;
    Ok(session.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every renderer test drives the escape-free palette, so these
    /// assertions describe the exact bytes a pipe or `NO_COLOR` terminal
    /// sees. The styled counterparts have their own tests below.
    fn plain() -> theme::Palette {
        theme::Palette::plain()
    }

    #[test]
    fn ward_pending_renderer_surfaces_probe_summary() {
        let body = json!({
            "proposals": [{
                "proposalId": "proposal-1",
                "familiarId": "sage",
                "reviewKind": "coherence",
                "stagedAt": "2026-07-27T00:00:00Z",
                "targets": ["reviewed/SKILL.md"],
                "probeSummary": {
                    "status": "failed",
                    "passed": 2,
                    "failed": 1,
                    "unscored": 0,
                    "targets": 1
                }
            }]
        });

        let rendered = render_ward_pending(&body);

        assert!(rendered.contains("probes"), "{rendered}");
        assert!(rendered.contains("failed"), "{rendered}");
        assert!(rendered.contains("coven ward approve <id>"), "{rendered}");
        assert!(rendered.contains("coven ward reject <id>"), "{rendered}");
        assert!(
            rendered.contains("approve <id> [--note \"rationale\"]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("reject <id> [--note \"reason\"]"),
            "{rendered}"
        );
    }

    #[test]
    fn ward_pending_renderer_surfaces_bounded_page_continuation() {
        let body = json!({
            "proposals": [{
                "proposalId": "proposal-1",
                "familiarId": "sage",
                "reviewKind": "coherence",
                "stagedAt": "2026-07-27T00:00:00Z",
                "targets": ["reviewed/SKILL.md"]
            }],
            "hasMore": true,
            "nextCursor": "opaque"
        });

        let rendered = render_ward_pending(&body);

        assert!(
            rendered.contains("More pending proposals remain"),
            "{rendered}"
        );
        assert!(rendered.contains("nextCursor"), "{rendered}");
    }

    #[test]
    fn ward_proposal_renderer_surfaces_full_probe_evidence() {
        let proposal = json!({
            "proposalId": "proposal-1",
            "familiarId": "sage",
            "reviewKind": "coherence",
            "writer": "client:unsigned",
            "stagedAt": "2026-07-27T00:00:00Z",
            "targets": ["reviewed/SKILL.md"],
            "probeSummary": {
                "status": "passed",
                "passed": 1,
                "failed": 0,
                "unscored": 0,
                "targets": 1
            },
            "probes": [{
                "surface": "reviewed/SKILL.md",
                "baselineSha256": null,
                "proposedSha256": "abc123",
                "status": "passed",
                "results": [{
                    "id": "size-delta",
                    "configuredSurface": "reviewed/**",
                    "status": "passed",
                    "summary": "Size delta calculated.",
                    "detail": {"beforeBytes": 0, "afterBytes": 12}
                }]
            }]
        });

        let rendered = render_ward_proposal(&proposal);

        assert!(
            rendered.contains("reviewed/SKILL.md [passed]"),
            "{rendered}"
        );
        assert!(rendered.contains("size-delta [passed]"), "{rendered}");
        assert!(rendered.contains("beforeBytes"), "{rendered}");
    }

    #[test]
    fn ward_proposal_renderer_surfaces_degraded_probe_evidence() {
        let proposal = json!({
            "proposalId": "proposal-1",
            "probeSummary": {
                "status": "unscored",
                "passed": 0,
                "failed": 0,
                "unscored": 1,
                "targets": 1
            },
            "probeEvidenceDegraded": {
                "reason": "proposal-probes-inconsistent"
            },
            "probes": []
        });

        let rendered = render_ward_proposal(&proposal);

        assert!(
            rendered.contains("probe evidence degraded: proposal-probes-inconsistent"),
            "{rendered}"
        );
    }

    #[test]
    fn ward_audit_path_rejects_ambiguous_event_query_values() {
        for event in [
            "apply_audit&limit=1",
            "apply_audit=1",
            "apply audit",
            "äpply",
            "unknown_tag",
        ] {
            let error = ward_audit_path("sage", Some(10), Some(event))
                .expect_err("unsafe event query value must be rejected");
            assert!(error.to_string().contains("--event"), "{event}: {error:#}");
        }
    }

    #[test]
    fn ward_audit_path_rejects_ambiguous_familiar_path_segments() {
        for familiar_id in [
            "",
            "sa/ge",
            "sage?limit=1",
            "sage#fragment",
            "sage%2Faudit",
            "sage name",
        ] {
            let error = ward_audit_path(familiar_id, None, None)
                .expect_err("unsafe familiar path segment must be rejected");
            assert!(
                error.to_string().contains("familiar id"),
                "{familiar_id}: {error:#}"
            );
        }
    }

    #[test]
    fn render_ward_audit_empty_output_is_filter_safe() {
        let output = render_ward_audit(&json!({ "records": [] }));

        assert!(output.starts_with("No matching ward_audit rows.\n"));
    }

    #[test]
    fn render_table_pads_columns_and_trims_trailing_space() {
        let out = render_table(
            plain(),
            &["ID", "NAME"],
            &[
                vec!["a".to_string(), "Alpha".to_string()],
                vec!["longer-id".to_string(), "B".to_string()],
            ],
        );
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "ID         NAME");
        assert_eq!(lines[1], "a          Alpha");
        assert_eq!(lines[2], "longer-id  B");
    }

    #[test]
    fn render_status_shows_counts_and_daemon_state() {
        let health = json!({
            "covenVersion": "1.2.3",
            "hub": { "nodesTotal": 2, "nodesAvailable": 1 }
        });
        let overview = json!({
            "open_sessions": 3,
            "active_familiars": 1,
            "total_familiars": 2,
            "skills_count": 4,
            "research_iterations": 5,
            "last_research_delta": 2
        });
        let out = render_status(plain(), None, &health, &overview);
        assert!(out.contains("daemon     not running — start it with `coven daemon start`"));
        assert!(out.contains("version    1.2.3"));
        assert!(out.contains("sessions   3 open"));
        assert!(out.contains("familiars  1 active / 2 total"));
        assert!(out.contains("skills     4 installed"));
        assert!(out.contains("research   5 iterations (last Δ 2)"));
        assert!(out.contains("hub        1/2 nodes available"));
        assert!(out.contains("Next: coven sessions"));
    }

    /// Regression for the `coven status` version line reading `0.0.0`.
    ///
    /// A daemon predating the build-stamp fix answers health with the `0.0.0`
    /// manifest placeholder. The card must say the version is unknown rather
    /// than present the placeholder as a release.
    #[test]
    fn render_status_reports_placeholder_version_as_unknown() {
        let overview = json!({ "open_sessions": 0, "total_familiars": 0, "skills_count": 0 });

        for health in [
            json!({ "covenVersion": "0.0.0" }),
            json!({ "covenVersion": "  0.0.0  " }),
            json!({ "covenVersion": "" }),
            json!({ "covenVersion": null }),
            json!({}),
        ] {
            let out = render_status(plain(), None, &health, &overview);
            assert!(
                out.contains("version    unknown"),
                "expected an unknown version line for {health}, got:\n{out}"
            );
            assert!(
                !out.contains("0.0.0"),
                "placeholder version leaked for {health}, got:\n{out}"
            );
        }
    }

    /// A real build identity is passed through verbatim, including the
    /// `git describe` distance/commit/dirty suffix a source build carries.
    #[test]
    fn render_status_passes_through_real_versions() {
        let overview = json!({ "open_sessions": 0, "total_familiars": 0, "skills_count": 0 });

        for version in ["0.4.2", "0.4.2-14-g3eb633b2-dirty", "unknown"] {
            let health = json!({ "covenVersion": version });
            let out = render_status(plain(), None, &health, &overview);
            assert!(
                out.contains(&format!("version    {version}")),
                "expected `{version}` on the status card, got:\n{out}"
            );
        }
    }

    #[test]
    fn render_status_teaches_first_run_users() {
        let health = json!({ "covenVersion": "1.2.3" });
        let overview = json!({
            "open_sessions": 0,
            "active_familiars": 0,
            "total_familiars": 0,
            "skills_count": 0,
            "research_iterations": 0,
            "last_research_delta": 0
        });
        let out = render_status(plain(), None, &health, &overview);
        assert!(out.contains("familiars  none — add [[familiar]] entries"));
        // Zero-iteration research and zero-node hub stay quiet.
        assert!(!out.contains("research"));
        assert!(!out.contains("hub "));
    }

    #[test]
    fn render_familiars_lists_roster_and_hints_file() {
        let body = json!([
            {
                "id": "charm",
                "display_name": "Charm",
                "role": "steward",
                "status": "offline",
                "memory_freshness": "2d ago",
                "description": "keeps the hearth"
            }
        ]);
        let out = render_familiars(plain(), &body);
        assert!(out.contains("ID"));
        assert!(out.contains("charm"));
        assert!(out.contains("steward"));
        assert!(out.contains("1 familiar(s)"));
        assert!(out.contains("~/.coven/familiars.toml"));
    }

    #[test]
    fn render_familiars_empty_state_teaches_setup() {
        let out = render_familiars(plain(), &json!([]));
        assert!(out.contains("No familiars configured."));
        assert!(out.contains("coven familiar create <name>"));
        assert!(out.contains("familiars.toml"));
    }

    #[test]
    fn render_skills_lists_inventory() {
        let body = json!([
            {
                "id": "eval-loop",
                "version": "1.0.0",
                "category": "general",
                "owner": "coven",
                "description": "run the eval loop"
            }
        ]);
        let out = render_skills(plain(), &body);
        assert!(out.contains("eval-loop"));
        assert!(out.contains("1 skill(s)"));
    }

    #[test]
    fn render_memory_and_research_have_empty_hints() {
        assert!(render_memory(plain(), &json!([])).contains("~/.coven/memory/"));
        assert!(render_research(plain(), &json!([])).contains("results.tsv"));
    }

    #[test]
    fn render_calls_lists_delegations_with_arrow() {
        let body = json!({
            "ok": true,
            "calls": [{
                "id": "call-1",
                "callerFamiliarId": "nova",
                "calleeFamiliarId": "sage",
                "status": "running",
                "createdAt": "2026-01-01T00:00:00Z",
                "request": "summarize the release notes"
            }]
        });
        let out = render_calls(plain(), &body);
        assert!(out.contains("nova → sage"));
        assert!(out.contains("running"));
        assert!(out.contains("coven calls <id>"));
    }

    #[test]
    fn render_familiar_ward_shows_tiers_and_protected_surface() {
        let body = json!({
            "ok": true,
            "familiarId": "sage",
            "workspace": "/var/tmp/coven-test/familiars/sage",
            "ward": {
                "principalKeyFingerprint": "SHA256:principal-key",
                "defaultTier": 2,
                "surface": [
                    { "path": "SOUL.md", "tier": 0 },
                    { "path": "memory/", "tier": 2 },
                    { "path": "scratch/", "tier": 3 }
                ],
                "protectedSurface": ["SOUL.md"]
            }
        });
        let text = render_familiar_ward(plain(), &body);

        assert!(text.contains("Familiar sage — Ward surface"));
        assert!(text.contains("/var/tmp/coven-test/familiars/sage"));
        assert!(text.contains("SHA256:principal-key"));
        assert!(text.contains("tier 2 (logged)"));
        assert!(text.contains("protected"));
        assert!(text.contains("SOUL.md"));
        assert!(text.contains("free"));
        assert!(text.contains("scratch/"));
        assert!(text.contains("protected: SOUL.md"));
    }

    #[test]
    fn render_call_detail_links_session_inspection() {
        let body = json!({
            "ok": true,
            "call": {
                "id": "call-1",
                "callerFamiliarId": "nova",
                "calleeFamiliarId": "sage",
                "status": "completed",
                "createdAt": "2026-01-01T00:00:00Z",
                "endedAt": "2026-01-01T01:00:00Z",
                "sessionId": "sess-9",
                "request": "summarize",
                "artifact": "done"
            }
        });
        let out = render_call_detail(plain(), &body);
        assert!(out.contains("caller     nova"));
        assert!(out.contains("ended      2026-01-01T01:00:00Z"));
        assert!(out.contains("coven sessions show sess-9"));
        assert!(out.contains("artifact"));
    }

    #[test]
    fn render_hub_status_single_host_explains_itself() {
        let body = json!({
            "role": "hub",
            "hubId": "hub_1",
            "nodesTotal": 0,
            "nodesAvailable": 0,
            "globalQueue": { "queued": 0, "assigned": 0, "held": 0, "total": 0 },
            "nodes": []
        });
        let out = render_hub_status(plain(), &body);
        assert!(out.contains("single-host"));
        assert!(out.contains("docs/HUB-OPERATIONS.md"));
    }

    #[test]
    fn render_hub_status_lists_nodes_when_registered() {
        let body = json!({
            "role": "hub",
            "hubId": "hub_1",
            "nodesTotal": 1,
            "nodesAvailable": 1,
            "globalQueue": { "queued": 2, "assigned": 1, "held": 0, "total": 3 },
            "nodes": [{
                "nodeId": "node_a",
                "available": true,
                "queuePressure": 0,
                "lastHealthAt": "2026-01-01T00:00:00Z"
            }]
        });
        let out = render_hub_status(plain(), &body);
        assert!(out.contains("nodes      1/1 available"));
        assert!(out.contains("2 queued · 1 assigned · 0 held (3 total)"));
        assert!(out.contains("node_a"));
    }

    #[test]
    fn render_hub_jobs_hints_state_filter() {
        let body = json!({
            "jobs": [{
                "jobId": "job-1",
                "state": "queued",
                "priority": 5,
                "assignedNodeId": null,
                "loopId": null,
                "updatedAt": "2026-01-01T00:00:00Z"
            }]
        });
        let out = render_hub_jobs(plain(), &body);
        assert!(out.contains("job-1"));
        assert!(out.contains("--state <queued|assigned|held|completed|failed|cancelled>"));
    }

    #[test]
    fn render_session_detail_suggests_next_commands() {
        let body = json!({
            "id": "sess-1",
            "title": "fix auth",
            "status": "running",
            "harness": "codex",
            "project_root": "/tmp/project",
            "visibility": "private",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:05:00Z",
            "labels": ["auth", "bug"],
            "familiar_id": "charm"
        });
        let out = render_session_detail(&body);
        assert!(out.contains("Session sess-1"));
        assert!(out.contains("title       fix auth"));
        assert!(out.contains("familiar    charm"));
        assert!(out.contains("labels      auth, bug"));
        assert!(out.contains("coven attach sess-1"));
        assert!(out.contains("coven sessions events sess-1"));
    }

    #[test]
    fn render_session_events_shows_cursor_hint_when_more() {
        let body = json!({
            "events": [{
                "seq": 7,
                "id": "evt-7",
                "session_id": "sess-1",
                "kind": "pty_output",
                "payload_json": "{\"text\":\"hello\\nworld\"}",
                "created_at": "2026-01-01T00:00:00Z"
            }],
            "nextCursor": { "afterSeq": 7 },
            "hasMore": true
        });
        let out = render_session_events(&body);
        assert!(out.contains("pty_output"));
        assert!(!out.contains('\r'));
        assert!(out.contains("--after-seq 7"));
    }

    #[test]
    fn render_session_log_prints_ts_level_message_lines() {
        let body = json!([
            { "ts": "2026-01-01T00:00:00Z", "level": "info", "message": "hello" }
        ]);
        let out = render_session_log(&body);
        assert_eq!(out, "2026-01-01T00:00:00Z [info] hello\n");
    }

    // ── End-to-end parity: seeded home → real API body → renderer ───────────
    //
    // These tests exist to catch key drift: if a DTO field is renamed on the
    // API side, the rendered output loses real values and the assertions
    // below fail — the fixture-only tests above cannot see that.

    fn get_body(home: &Path, path: &str) -> Result<Value> {
        let response = crate::api::handle_request("GET", path, home, None)?;
        anyhow::ensure!(
            response.status < 400,
            "GET {path} failed with {}: {}",
            response.status,
            response.body
        );
        serde_json::from_str(&response.body).map_err(Into::into)
    }

    #[test]
    fn familiars_renderer_matches_live_api_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("familiars.toml"),
            "[[familiar]]\n\
             id = \"charm\"\n\
             display_name = \"Charm\"\n\
             role = \"steward\"\n\
             description = \"keeps the hearth\"\n",
        )?;
        let body = get_body(temp.path(), "/api/v1/familiars")?;
        let out = render_familiars(plain(), &body);
        assert!(out.contains("charm"), "id column lost: {out}");
        assert!(out.contains("Charm"), "display_name column lost: {out}");
        assert!(out.contains("steward"), "role column lost: {out}");
        assert!(out.contains("keeps the hearth"), "description lost: {out}");
        Ok(())
    }

    #[test]
    fn skills_renderer_matches_live_api_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("skills").join("eval-loop");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("metadata.json"),
            r#"{"name":"eval-loop","description":"run the loop","version":"2.0.0","author":"coven","category":"ops"}"#,
        )?;
        let body = get_body(temp.path(), "/api/v1/skills")?;
        let out = render_skills(plain(), &body);
        assert!(out.contains("eval-loop"), "id lost: {out}");
        assert!(out.contains("2.0.0"), "version lost: {out}");
        assert!(out.contains("ops"), "category lost: {out}");
        assert!(out.contains("run the loop"), "description lost: {out}");
        Ok(())
    }

    #[test]
    fn memory_renderer_matches_live_api_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("memory").join("charm");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("hearth-notes.md"), "# Hearth\nembers burning\n")?;
        let body = get_body(temp.path(), "/api/v1/memory")?;
        let out = render_memory(plain(), &body);
        assert!(out.contains("charm"), "familiar_id lost: {out}");
        assert!(out.contains("hearth-notes"), "title lost: {out}");
        Ok(())
    }

    #[test]
    fn research_renderer_matches_live_api_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("research");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("results.tsv"),
            "3\tstream continuity\t9.0\t2.5\tadopt\tnotes.md\n",
        )?;
        let body = get_body(temp.path(), "/api/v1/research")?;
        let out = render_research(plain(), &body);
        assert!(out.contains("stream continuity"), "topic lost: {out}");
        assert!(out.contains("adopt"), "decision lost: {out}");
        assert!(out.contains("2.5"), "delta lost: {out}");
        Ok(())
    }

    #[test]
    fn calls_renderer_matches_live_api_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let call_id = crate::coven_calls::emit_running(
            temp.path(),
            "nova",
            "sage",
            "summarize the release notes",
            Some("sess-9"),
        )?;
        let list = get_body(temp.path(), "/api/v1/coven-calls")?;
        let out = render_calls(plain(), &list);
        assert!(out.contains("nova → sage"), "caller/callee lost: {out}");
        // No session `sess-9` exists, so nothing can say the call is running.
        assert!(out.contains("unknown"), "status lost: {out}");
        assert!(
            !out.contains("running"),
            "a missing session is not running: {out}"
        );

        let detail = get_body(temp.path(), &format!("/api/v1/coven-calls/{call_id}"))?;
        let out = render_call_detail(plain(), &detail);
        assert!(out.contains("caller     nova"), "caller lost: {out}");
        assert!(
            out.contains("coven sessions show sess-9"),
            "session link lost: {out}"
        );
        Ok(())
    }

    #[test]
    fn calls_list_path_carries_the_filters_url_encoded() {
        assert_eq!(calls_list_path(None, None), "/api/v1/coven-calls");
        assert_eq!(
            calls_list_path(Some("s 1&x"), None),
            "/api/v1/coven-calls?sessionId=s+1%26x"
        );
        assert_eq!(
            calls_list_path(None, Some("sage")),
            "/api/v1/coven-calls?familiarId=sage"
        );
        assert_eq!(
            calls_list_path(Some("s-1"), Some("sage")),
            "/api/v1/coven-calls?sessionId=s-1&familiarId=sage"
        );
    }

    #[test]
    fn a_filtered_calls_list_holds_only_the_matching_calls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        crate::coven_calls::emit_running(home, "nova", "sage", "first task", Some("s 1"))?;
        crate::coven_calls::emit_running(home, "cody", "kitty", "second task", Some("s-2"))?;

        let by_session = render_calls(
            plain(),
            &get_body(home, &calls_list_path(Some("s 1"), None))?,
        );
        let by_familiar = render_calls(
            plain(),
            &get_body(home, &calls_list_path(None, Some("kitty")))?,
        );
        let none = get_body(home, &calls_list_path(Some("nope"), None))?;
        let none = render_filtered_calls(plain(), &none);

        assert!(by_session.contains("first task") && !by_session.contains("second task"));
        assert!(by_familiar.contains("second task") && !by_familiar.contains("first task"));
        assert_eq!(none, "No delegation calls match.\n");
        Ok(())
    }

    #[test]
    fn call_detail_says_when_the_status_comes_from_the_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let call_id =
            crate::coven_calls::emit_running(temp.path(), "nova", "sage", "task", Some("gone"))?;
        let detail = get_body(temp.path(), &format!("/api/v1/coven-calls/{call_id}"))?;

        let out = render_call_detail(plain(), &detail);

        assert!(out.contains("status     unknown"), "{out}");
        assert!(
            out.contains("the ledger still says running"),
            "a derived status must say so: {out}"
        );
        Ok(())
    }

    #[test]
    fn call_detail_says_when_the_result_was_cut() {
        let body = json!({ "call": {
            "id": "call-1", "callerFamiliarId": "nova", "calleeFamiliarId": "sage",
            "status": "completed", "createdAt": "2026-01-01T00:00:00Z", "request": "task",
            "artifact": "the first part", "artifactTruncated": true,
        }});

        let out = render_call_detail(plain(), &body);

        assert!(out.contains("the first part"), "{out}");
        assert!(out.contains("cut at 16 KiB"), "{out}");
    }

    #[test]
    fn hub_renderers_match_live_api_bodies() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let register = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/hub/nodes",
            temp.path(),
            None,
            Some(
                r#"{"nodeId":"node_a","role":"compute_executor","transport":"ssh","capabilities":["gpu"]}"#,
            ),
        )?;
        anyhow::ensure!(register.status == 201, "register: {}", register.body);
        let enqueue = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/hub/jobs",
            temp.path(),
            None,
            Some(r#"{"jobId":"job-1","requiredCapabilities":["gpu"],"priority":5}"#),
        )?;
        anyhow::ensure!(enqueue.status == 201, "enqueue: {}", enqueue.body);

        let status = get_body(temp.path(), "/api/v1/hub/status")?;
        let out = render_hub_status(plain(), &status);
        assert!(out.contains("role       hub"), "role lost: {out}");
        assert!(
            out.contains("nodes      1/1 available"),
            "nodes lost: {out}"
        );
        assert!(out.contains("1 queued"), "queue lost: {out}");
        assert!(out.contains("node_a"), "node row lost: {out}");

        let nodes = get_body(temp.path(), "/api/v1/hub/nodes")?;
        let out = render_hub_nodes(plain(), &nodes);
        assert!(out.contains("node_a"), "nodeId lost: {out}");
        assert!(out.contains("compute_executor"), "role lost: {out}");
        assert!(out.contains("gpu"), "capabilities lost: {out}");

        let jobs = get_body(temp.path(), "/api/v1/hub/jobs?state=queued")?;
        let out = render_hub_jobs(plain(), &jobs);
        assert!(out.contains("job-1"), "jobId lost: {out}");
        assert!(out.contains("queued"), "state lost: {out}");

        let routing = get_body(temp.path(), "/api/v1/hub/routing")?;
        let out = render_hub_routing(plain(), &routing);
        assert!(
            out.contains("No routing decisions recorded."),
            "unexpected routing render: {out}"
        );

        // Assign the job so the routing table gains a row, then confirm the
        // renderer surfaces the live envelope's route fields.
        let assign = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/hub/jobs/job-1/assign",
            temp.path(),
            None,
            Some(r#"{"nodeId":"node_a"}"#),
        )?;
        anyhow::ensure!(assign.status == 200, "assign: {}", assign.body);

        let routing = get_body(temp.path(), "/api/v1/hub/routing")?;
        let out = render_hub_routing(plain(), &routing);
        assert!(out.contains("job-1"), "routed jobId lost: {out}");
        assert!(out.contains("node_a"), "routed nodeId lost: {out}");

        let assigned = get_body(temp.path(), "/api/v1/hub/jobs?state=assigned")?;
        let out = render_hub_jobs(plain(), &assigned);
        assert!(out.contains("job-1"), "assigned job lost: {out}");
        assert!(out.contains("node_a"), "assigned node lost: {out}");
        Ok(())
    }

    #[test]
    fn hub_detail_renderers_match_live_api_bodies() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let register = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/hub/nodes",
            temp.path(),
            None,
            Some(
                r#"{"nodeId":"node_a","role":"compute_executor","transport":"ssh","capabilities":["gpu"]}"#,
            ),
        )?;
        anyhow::ensure!(register.status == 201, "register: {}", register.body);
        let enqueue = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/hub/jobs",
            temp.path(),
            None,
            Some(r#"{"jobId":"job-1","requiredCapabilities":["gpu"],"priority":5}"#),
        )?;
        anyhow::ensure!(enqueue.status == 201, "enqueue: {}", enqueue.body);
        let assign = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/hub/jobs/job-1/assign",
            temp.path(),
            None,
            Some(r#"{"nodeId":"node_a"}"#),
        )?;
        anyhow::ensure!(assign.status == 200, "assign: {}", assign.body);

        let node = get_body(temp.path(), "/api/v1/hub/nodes/node_a")?;
        let out = render_hub_node_detail(plain(), &node);
        assert!(out.contains("Hub node node_a"), "node id lost: {out}");
        assert!(out.contains("compute_executor"), "role lost: {out}");
        assert!(out.contains("gpu"), "capabilities lost: {out}");
        assert!(
            out.contains("coven hub nodes node_a --json"),
            "json hint lost: {out}"
        );

        let job = get_body(temp.path(), "/api/v1/hub/jobs/job-1")?;
        let out = render_hub_job_detail(plain(), &job);
        assert!(out.contains("Hub job job-1"), "job id lost: {out}");
        assert!(out.contains("assigned"), "state lost: {out}");
        assert!(out.contains("node_a"), "assigned node lost: {out}");
        assert!(out.contains("route"), "route section lost: {out}");
        assert!(
            out.contains("coven hub dispatch job-1"),
            "dispatch hint lost: {out}"
        );

        // Persist a dispatch record directly: the dispatch route runs a live
        // transport, which a unit test must not do.
        let conn = crate::store::open_store(&temp.path().join(crate::STORE_FILE_NAME))?;
        crate::store::upsert_executor_dispatch(
            &conn,
            &crate::store::ExecutorDispatchRecord {
                job_id: "job-1".into(),
                node_id: "node_a".into(),
                status: "completed".into(),
                job_json: r#"{"jobId":"job-1","command":["echo","ok"]}"#.into(),
                envelope_json: Some(
                    r#"{"jobId":"job-1","status":"completed","exitCode":0}"#.into(),
                ),
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:05Z".into(),
            },
        )?;
        let dispatch = get_body(temp.path(), "/api/v1/hub/dispatches/job-1")?;
        let out = render_hub_dispatch(plain(), &dispatch);
        assert!(
            out.contains("Executor dispatch job-1"),
            "dispatch id lost: {out}"
        );
        assert!(out.contains("node_a"), "dispatch node lost: {out}");
        assert!(out.contains("completed"), "dispatch status lost: {out}");
        assert!(out.contains("exitCode"), "envelope lost: {out}");
        Ok(())
    }

    #[test]
    fn render_hub_dispatch_marks_missing_envelope() {
        let out = render_hub_dispatch(
            plain(),
            &json!({
                "jobId": "job-2",
                "nodeId": "node_a",
                "status": "dispatched",
                "job": {"command": ["true"]},
                "envelope": null,
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z",
            }),
        );
        assert!(
            out.contains("no result reported yet"),
            "missing-envelope state lost: {out}"
        );
    }

    #[test]
    fn scheduler_renderers_match_live_api_bodies() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let decide = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/scheduler/decisions",
            temp.path(),
            None,
            Some(
                r#"{
                    "jobId": "job-gpu-loop",
                    "requiredCapabilities": ["gpu"],
                    "taskWeight": "heavyweight",
                    "travelState": "hub_active",
                    "nodes": [{
                        "nodeId": "node-compute-idle",
                        "role": "compute_executor",
                        "available": true,
                        "capabilities": ["gpu"],
                        "queuePressure": 1
                    }]
                }"#,
            ),
        )?;
        anyhow::ensure!(decide.status < 400, "decision: {}", decide.body);
        let decision_id = serde_json::from_str::<Value>(&decide.body)?["decisionId"]
            .as_str()
            .context("decision id missing")?
            .to_string();

        let decision = get_body(
            temp.path(),
            &format!("/api/v1/scheduler/decisions/{decision_id}"),
        )?;
        let out = render_scheduler_decision(&decision);
        assert!(
            out.contains(&format!("Scheduler decision {decision_id}")),
            "decision id lost: {out}"
        );
        assert!(out.contains("job-gpu-loop"), "job id lost: {out}");
        assert!(
            out.contains("node-compute-idle (compute_executor)"),
            "target lost: {out}"
        );
        assert!(
            out.contains(&format!("coven scheduler decision {decision_id} --json")),
            "json hint lost: {out}"
        );

        let redispatch = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/scheduler/redispatch",
            temp.path(),
            None,
            Some(
                r#"{
                    "loopId": "loop-gpu",
                    "jobId": "job-gpu-loop",
                    "currentNodeId": "compute-primary",
                    "requiredCapabilities": ["gpu"],
                    "loopResumable": true,
                    "nodes": [
                        {
                            "nodeId": "compute-primary",
                            "role": "compute_executor",
                            "available": false,
                            "capabilities": ["gpu"],
                            "queuePressure": 3,
                            "queuedJobIds": ["job-gpu-loop"]
                        },
                        {
                            "nodeId": "compute-fallback",
                            "role": "compute_executor",
                            "available": true,
                            "capabilities": ["gpu"],
                            "queuePressure": 1,
                            "queuedJobIds": []
                        }
                    ]
                }"#,
            ),
        )?;
        anyhow::ensure!(redispatch.status < 400, "redispatch: {}", redispatch.body);

        let loop_state = get_body(temp.path(), "/api/v1/scheduler/loops/loop-gpu")?;
        let out = render_scheduler_loop(&loop_state);
        assert!(
            out.contains("Scheduler loop loop-gpu"),
            "loop id lost: {out}"
        );
        assert!(out.contains("redispatched"), "state lost: {out}");
        assert!(
            out.contains("compute-fallback (compute_executor)"),
            "target lost: {out}"
        );
        assert!(
            out.contains("1 job(s) on compute-primary: job-gpu-loop"),
            "preserved subqueue lost: {out}"
        );
        assert!(
            out.contains("coven scheduler loop loop-gpu --json"),
            "json hint lost: {out}"
        );
        Ok(())
    }

    #[test]
    fn travel_state_renderer_matches_live_api_body() -> Result<()> {
        let temp = tempfile::tempdir()?;

        // No profile and no deltas: the hub-active default.
        let state = get_body(temp.path(), "/api/v1/travel/state?clientId=laptop-1")?;
        let out = render_travel_state("laptop-1", &state);
        assert!(
            out.contains("Travel state for client laptop-1"),
            "client lost: {out}"
        );
        assert!(out.contains("state      hub_active"), "state lost: {out}");
        assert!(out.contains("hub        reachable"), "hub flag lost: {out}");
        assert!(out.contains("execution  allowed"), "execution lost: {out}");

        // With a fresh generated profile the state machine reports travel_local.
        let profile = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/travel/profiles",
            temp.path(),
            None,
            Some(
                r#"{
                    "familiarId": "sage",
                    "workspaceId": "workspace-1",
                    "expiresInSeconds": 604800,
                    "staleAfterSeconds": 172800,
                    "includeContext": ["memory"]
                }"#,
            ),
        )?;
        anyhow::ensure!(profile.status < 400, "profile: {}", profile.body);
        let profile_id = serde_json::from_str::<Value>(&profile.body)?["profileId"]
            .as_str()
            .context("profile id missing")?
            .to_string();

        let state = get_body(
            temp.path(),
            &format!("/api/v1/travel/state?clientId=laptop-1&profileId={profile_id}"),
        )?;
        let out = render_travel_state("laptop-1", &state);
        assert!(out.contains("travel_local"), "state lost: {out}");
        assert!(out.contains(&profile_id), "profile id lost: {out}");
        assert!(out.contains("freshness  fresh"), "freshness lost: {out}");
        assert!(
            out.contains("coven travel state --client laptop-1 --json"),
            "json hint lost: {out}"
        );
        Ok(())
    }

    #[test]
    fn session_renderers_match_live_api_bodies() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let conn = crate::store::open_store(&home.join(crate::STORE_FILE_NAME))?;
        crate::store::insert_session(
            &conn,
            &crate::store::SessionRecord {
                id: "sess-live".into(),
                project_root: "/tmp/project".into(),
                harness: "codex".into(),
                title: "fix auth".into(),
                status: "running".into(),
                exit_code: None,
                archived_at: None,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:05:00Z".into(),
                conversation_id: None,
                familiar_id: Some("charm".into()),
                execution_binding: None,
                labels: vec!["auth".into()],
                visibility: "private".into(),
                external: false,
                transcript_path: None,
            },
        )?;
        crate::store::insert_event_with_privacy(
            &conn,
            home,
            &crate::store::EventRecord {
                seq: 0,
                id: "evt-1".into(),
                session_id: "sess-live".into(),
                kind: "output".into(),
                payload_json: r#"{"data":"hello world"}"#.into(),
                created_at: "2026-01-01T00:01:00Z".into(),
            },
        )?;
        drop(conn);

        let detail = get_body(home, "/api/v1/sessions/sess-live")?;
        let out = render_session_detail(&detail);
        assert!(out.contains("Session sess-live"), "id lost: {out}");
        assert!(out.contains("title       fix auth"), "title lost: {out}");
        assert!(out.contains("familiar    charm"), "familiar lost: {out}");
        assert!(out.contains("labels      auth"), "labels lost: {out}");

        let events = get_body(home, "/api/v1/sessions/sess-live/events?limit=10")?;
        let out = render_session_events(&events);
        assert!(out.contains("output"), "kind lost: {out}");
        assert!(out.contains("hello world"), "payload lost: {out}");

        let log = get_body(home, "/api/v1/sessions/sess-live/log")?;
        let out = render_session_log(&log);
        assert!(out.contains("2026-01-01T00:01:00Z"), "ts lost: {out}");
        Ok(())
    }

    // ── Plain / styled split ─────────────────────────────────────────────
    //
    // `view_text` and every renderer behind it has two call shapes: the
    // escape-free one that feeds the ratatui chat transcript, and the
    // brand-tinted one that goes to raw stdout. These tests pin both halves:
    // the plain half must keep the exact bytes it shipped with, and the
    // styled half must differ from it by escapes alone.

    /// Drop SGR escape sequences, leaving the visible characters. Used to
    /// prove a styled render and its plain twin occupy the same columns.
    fn strip_ansi(value: &str) -> String {
        let mut out = String::new();
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Every in-scope observe surface rendered from one fixture set, so the
    /// plain and styled renders can be compared surface by surface.
    fn observe_surfaces(p: theme::Palette) -> Vec<(&'static str, String)> {
        let health = json!({
            "covenVersion": "1.2.3",
            "hub": { "nodesTotal": 2, "nodesAvailable": 1 }
        });
        let overview = json!({
            "open_sessions": 3,
            "active_familiars": 1,
            "total_familiars": 2,
            "skills_count": 4,
            "research_iterations": 5,
            "last_research_delta": 2
        });
        let familiars = json!([
            { "id": "charm", "display_name": "Charm", "role": "steward",
              "status": "offline", "memory_freshness": "2d ago",
              "description": "keeps the hearth" },
            { "id": "sage", "display_name": "Sage", "role": "researcher",
              "status": "active", "memory_freshness": "—",
              "description": "reads everything" }
        ]);
        let skills = json!([
            { "id": "eval-loop", "version": "1.0.0", "category": "general",
              "owner": "coven", "description": "run the eval loop" }
        ]);
        let memory = json!([
            { "familiar_id": "sage", "title": "notes", "updated_at": "2026-01-01T00:00:00Z",
              "excerpt": "a note" }
        ]);
        let research = json!([
            { "iteration": 1, "topic": "colors", "score": "0.5", "delta": "0.1",
              "decision": "keep", "source": "local" }
        ]);
        let calls = json!({ "ok": true, "calls": [
            { "id": "call-1", "callerFamiliarId": "nova", "calleeFamiliarId": "sage",
              "status": "running", "createdAt": "2026-01-01T00:00:00Z",
              "request": "summarize the release notes" },
            { "id": "call-2", "callerFamiliarId": "nova", "calleeFamiliarId": "sage",
              "status": "failed", "createdAt": "2026-01-01T00:00:00Z",
              "request": "explode" }
        ]});
        let call_detail = json!({ "ok": true, "call": {
            "id": "call-1", "callerFamiliarId": "nova", "calleeFamiliarId": "sage",
            "status": "completed", "createdAt": "2026-01-01T00:00:00Z",
            "endedAt": "2026-01-01T01:00:00Z", "sessionId": "sess-9",
            "request": "summarize", "artifact": "done" }});
        let hub_status = json!({
            "role": "hub", "hubId": "hub_1", "nodesTotal": 1, "nodesAvailable": 1,
            "globalQueue": { "queued": 2, "assigned": 1, "held": 0, "total": 3 },
            "nodes": [{ "nodeId": "node_a", "available": true, "queuePressure": 0,
                        "lastHealthAt": "2026-01-01T00:00:00Z" }]
        });
        let hub_single = json!({
            "role": "hub", "hubId": "hub_1", "nodesTotal": 0, "nodesAvailable": 0,
            "globalQueue": { "queued": 0, "assigned": 0, "held": 0, "total": 0 },
            "nodes": []
        });
        let hub_nodes = json!({ "nodes": [{
            "nodeId": "node_a", "role": "executor", "transport": "tcp",
            "available": false, "queuePressure": 1, "capabilities": ["codex"],
            "updatedAt": "2026-01-01T00:00:00Z" }]});
        let hub_node_detail = json!({
            "nodeId": "node_a", "role": "executor", "transport": "tcp",
            "available": true, "queuePressure": 0, "capabilities": ["codex"],
            "lastHealthAt": "2026-01-01T00:00:00Z", "lastError": "boom",
            "registeredAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z"
        });
        let hub_jobs = json!({ "jobs": [
            { "jobId": "job-1", "state": "queued", "priority": 5,
              "assignedNodeId": null, "loopId": null, "updatedAt": "2026-01-01T00:00:00Z" },
            { "jobId": "job-2", "state": "failed", "priority": 1,
              "assignedNodeId": "node_a", "loopId": "loop-1", "updatedAt": "2026-01-01T00:00:00Z" }
        ]});
        let hub_job_detail = json!({
            "jobId": "job-1", "state": "assigned", "priority": 5,
            "requiredCapabilities": ["codex"], "assignedNodeId": "node_a",
            "loopId": "loop-1", "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "route": { "nodeId": "node_a", "decisionId": "dec-1", "reason": "least pressure" },
            "payload": { "task": "x" }
        });
        let hub_dispatch = json!({
            "jobId": "job-1", "nodeId": "node_a", "status": "completed",
            "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z",
            "job": { "task": "x" }, "envelope": null
        });
        let hub_routing = json!({ "routes": [{
            "jobId": "job-1", "nodeId": "node_a", "decisionId": "dec-1",
            "reason": "least pressure", "updatedAt": "2026-01-01T00:00:00Z" }]});
        let familiar_ward = json!({
            "ok": true, "familiarId": "sage",
            "workspace": "/var/tmp/coven-test/familiars/sage",
            "ward": {
                "principalKeyFingerprint": "SHA256:principal-key",
                "defaultTier": 2,
                "surface": [
                    { "path": "SOUL.md", "tier": 0 },
                    { "path": "memory/", "tier": 2 }
                ],
                "protectedSurface": ["SOUL.md"]
            }
        });

        vec![
            ("status", render_status(p, None, &health, &overview)),
            ("familiars", render_familiars(p, &familiars)),
            ("familiars_empty", render_familiars(p, &json!([]))),
            ("familiar_ward", render_familiar_ward(p, &familiar_ward)),
            ("skills", render_skills(p, &skills)),
            ("memory", render_memory(p, &memory)),
            ("research", render_research(p, &research)),
            ("calls", render_calls(p, &calls)),
            ("call_detail", render_call_detail(p, &call_detail)),
            ("hub_status", render_hub_status(p, &hub_status)),
            ("hub_status_single", render_hub_status(p, &hub_single)),
            ("hub_nodes", render_hub_nodes(p, &hub_nodes)),
            (
                "hub_node_detail",
                render_hub_node_detail(p, &hub_node_detail),
            ),
            ("hub_jobs", render_hub_jobs(p, &hub_jobs)),
            ("hub_job_detail", render_hub_job_detail(p, &hub_job_detail)),
            ("hub_dispatch", render_hub_dispatch(p, &hub_dispatch)),
            ("hub_routing", render_hub_routing(p, &hub_routing)),
        ]
    }

    fn transcript(surfaces: &[(&'static str, String)]) -> String {
        let mut out = String::new();
        for (name, text) in surfaces {
            out.push_str(&format!("### {name}\n{text}@@@END@@@\n"));
        }
        out
    }

    /// The bytes every observe surface produced before color existed,
    /// captured from `main`. `TerminalMode::NoColor` must still reproduce
    /// them exactly: `--json`, pipes, `NO_COLOR`, `--color=never`, the Cast
    /// shell's plain path, the chat transcript, and the smoke tests all read
    /// this output, and none of them may see an escape or a shifted column.
    const NO_COLOR_BASELINE: &str = r##"### status
Coven status

  daemon     not running — start it with `coven daemon start`
  version    1.2.3
  sessions   3 open
  familiars  1 active / 2 total
  skills     4 installed
  research   5 iterations (last Δ 2)
  hub        1/2 nodes available (details: coven hub status)

Next: coven sessions · coven familiars · coven run <harness> "<task>"
@@@END@@@
### familiars
ID     NAME   ROLE        STATUS   MEMORY  DESCRIPTION
charm  Charm  steward     offline  2d ago  keeps the hearth
sage   Sage   researcher  active   —       reads everything

2 familiar(s) · roster file: ~/.coven/familiars.toml
@@@END@@@
### familiars_empty
No familiars configured.
Create one with `coven familiar create <name>`, or add [[familiar]] entries to ~/.coven/familiars.toml.
@@@END@@@
### familiar_ward
Familiar sage — Ward surface

  workspace  /var/tmp/coven-test/familiars/sage
  principal  SHA256:principal-key
  unmatched  tier 2 (logged)

  tier              path
  0      protected  SOUL.md
  2      logged     memory/

  protected: SOUL.md
@@@END@@@
### skills
ID         VERSION  CATEGORY  OWNER  DESCRIPTION
eval-loop  1.0.0    general   coven  run the eval loop

1 skill(s)
@@@END@@@
### memory
FAMILIAR  TITLE  UPDATED               EXCERPT
sage      notes  2026-01-01T00:00:00Z  a note

1 memory file(s)
@@@END@@@
### research
ITER  TOPIC   SCORE  DELTA  DECISION  SOURCE
1     colors  0.5    0.1    keep      local

1 research iteration(s)
@@@END@@@
### calls
ID      CALL         STATUS   CREATED               REQUEST
call-1  nova → sage  running  2026-01-01T00:00:00Z  summarize the release notes
call-2  nova → sage  failed   2026-01-01T00:00:00Z  explode

2 call(s) · detail: coven calls <id>
@@@END@@@
### call_detail
Coven call call-1

  caller     nova
  callee     sage
  status     completed
  created    2026-01-01T00:00:00Z
  ended      2026-01-01T01:00:00Z
  session    sess-9 (coven sessions show sess-9)

  request
    summarize

  artifact
    done
@@@END@@@
### hub_status
Hub status

  role       hub
  hub id     hub_1
  nodes      1/1 available
  queue      2 queued · 1 assigned · 0 held (3 total)

NODE    AVAILABLE  PRESSURE  LAST HEALTH
node_a  true       0         2026-01-01T00:00:00Z
@@@END@@@
### hub_status_single
Hub status

  role       hub
  hub id     hub_1
  nodes      0/0 available
  queue      0 queued · 0 assigned · 0 held (0 total)

No executor nodes registered — this daemon is running single-host.
See docs/HUB-OPERATIONS.md to register nodes.
@@@END@@@
### hub_nodes
NODE    ROLE      TRANSPORT  AVAILABLE  PRESSURE  CAPABILITIES  UPDATED
node_a  executor  tcp        false      1         codex         2026-01-01T00:00:00Z

1 node(s) · detail: coven hub nodes <id>
@@@END@@@
### hub_node_detail
Hub node node_a

  role          executor
  transport     tcp
  available     true
  pressure      0
  capabilities  codex
  last health   2026-01-01T00:00:00Z
  last error    boom
  registered    2026-01-01T00:00:00Z
  updated       2026-01-01T00:00:00Z

  jobs: coven hub jobs --state assigned · full record: coven hub nodes node_a --json
@@@END@@@
### hub_jobs
JOB    STATE   PRIORITY  NODE    LOOP    UPDATED
job-1  queued  5         —       —       2026-01-01T00:00:00Z
job-2  failed  1         node_a  loop-1  2026-01-01T00:00:00Z

2 job(s) · detail: coven hub jobs <id> · filter with --state <queued|assigned|held|completed|failed|cancelled>
@@@END@@@
### hub_job_detail
Hub job job-1

  state      assigned
  priority   5
  requires   codex
  node       node_a
  loop       loop-1
  created    2026-01-01T00:00:00Z
  updated    2026-01-01T00:00:00Z

  route
    node       node_a
    decision   dec-1
    reason     least pressure

  payload
    {"task":"x"}

  dispatch record: coven hub dispatch job-1 · full record: coven hub jobs job-1 --json
@@@END@@@
### hub_dispatch
Executor dispatch job-1

  node       node_a
  status     completed
  created    2026-01-01T00:00:00Z
  updated    2026-01-01T00:00:00Z

  job spec
    {"task":"x"}

  result envelope
    — (no result reported yet)

  full record: coven hub dispatch job-1 --json
@@@END@@@
### hub_routing
JOB    NODE    DECISION  REASON          UPDATED
job-1  node_a  dec-1     least pressure  2026-01-01T00:00:00Z

1 route(s)
@@@END@@@
"##;

    #[test]
    fn no_color_render_is_byte_identical_to_the_pre_color_baseline() {
        assert_eq!(transcript(&observe_surfaces(plain())), NO_COLOR_BASELINE);
    }

    #[test]
    fn no_color_render_emits_no_escape_bytes_at_all() {
        for (name, text) in observe_surfaces(plain()) {
            assert!(
                !text.contains('\x1b'),
                "{name} leaked an escape into the plain render: {text:?}"
            );
        }
        assert_eq!(theme::Palette::plain().mode, theme::TerminalMode::NoColor);
    }

    /// Column math runs on plain cells and the escapes are wrapped around
    /// them afterwards, so stripping the escapes back out of a styled render
    /// has to land on the plain render character for character — same column
    /// stops, same line breaks, same trailing-space trimming.
    #[test]
    fn styled_render_keeps_the_plain_column_positions() {
        let styled = observe_surfaces(theme::palette_for(theme::TerminalMode::TrueColor));
        let plain = observe_surfaces(plain());
        assert_eq!(styled.len(), plain.len());
        for ((name, styled), (_, plain)) in styled.iter().zip(plain.iter()) {
            // Empty-state surfaces are pure teaching prose: no header row, no
            // field label, no status word, so there is nothing to tint.
            if *name != "familiars_empty" {
                assert_ne!(
                    styled, plain,
                    "{name} rendered identically in truecolor — it never got styled"
                );
            }
            assert_eq!(
                strip_ansi(styled),
                *plain,
                "{name} shifted columns between the styled and plain renders"
            );
        }
    }

    /// The restrained palette: header rows and field labels carry brand
    /// tokens, status words carry their status semantic, and body text keeps
    /// the terminal's default foreground.
    #[test]
    fn styled_render_tints_headers_labels_and_status_words() {
        let p = theme::palette_for(theme::TerminalMode::TrueColor);
        let surfaces: std::collections::HashMap<_, _> = observe_surfaces(p).into_iter().collect();
        let primary = p.primary.to_string();
        let label = p.field_label.to_string();
        let reset = p.reset.to_string();

        let familiars = &surfaces["familiars"];
        assert!(
            familiars.starts_with(&format!("{primary}ID     NAME")),
            "roster header is not brand-tinted: {familiars:?}"
        );
        // A recognized lifecycle word takes its status token; an unknown one
        // would stay at the default foreground.
        let ready = p.status(theme::Status::Ready).to_string();
        let idle = p.status(theme::Status::Idle).to_string();
        assert!(familiars.contains(&format!("{idle}offline{reset}")));
        assert!(familiars.contains(&format!("{ready}active{reset}")));
        // Free text is never tinted.
        assert!(familiars.contains("keeps the hearth"));
        assert!(!familiars.contains(&format!("{primary}keeps the hearth")));

        let status = &surfaces["status"];
        assert!(status.contains(&format!("  {label}daemon{reset}     {idle}not running")));
        assert!(status.contains(&format!("  {label}version{reset}    1.2.3")));

        let jobs = &surfaces["hub_jobs"];
        assert!(jobs.contains(&format!("{}failed{reset}", p.status(theme::Status::Error))));
        assert!(jobs.contains(&format!("{idle}queued{reset}")));
    }

    /// Every escape this renderer opens is closed on the same cell, so a
    /// daemon-supplied value that smuggles in an escape of its own cannot
    /// repaint anything past its own column.
    #[test]
    fn styled_cells_always_close_their_escape_pair() {
        let p = theme::palette_for(theme::TerminalMode::TrueColor);
        let hostile = "\x1b[48;2;255;0;0m";
        let body = json!([{
            "id": "charm",
            "display_name": hostile,
            "role": "steward",
            "status": "active",
            "memory_freshness": "—",
            "description": "keeps the hearth"
        }]);
        let out = render_familiars(p, &body);
        let reset = p.reset.to_string();
        // The tinted status cell closes, and the untrusted display name is
        // passed through unstyled rather than being wrapped by us.
        assert!(out.contains(&format!("{}active{reset}", p.status(theme::Status::Ready))));
        assert_eq!(
            out.matches(&reset).count(),
            // One for the header row, one for the tinted status cell.
            2,
            "unbalanced escape pairs: {out:?}"
        );
    }

    /// `render_table` measures with `chars().count()`, and escapes are
    /// chars — a tinted cell must not widen its own column.
    #[test]
    fn render_table_measures_columns_before_tinting_them() {
        let p = theme::palette_for(theme::TerminalMode::TrueColor);
        let rows = vec![
            vec!["a".to_string(), "running".to_string()],
            vec!["longer-id".to_string(), "failed".to_string()],
        ];
        let styled = render_table_tinted(p, &["ID", "STATE"], &rows, tint_status_column(1));
        let plain = render_table_tinted(plain(), &["ID", "STATE"], &rows, tint_status_column(1));
        assert_eq!(strip_ansi(&styled), plain);
        let lines: Vec<String> = styled.lines().map(strip_ansi).collect();
        assert_eq!(lines[0], "ID         STATE");
        assert_eq!(lines[1], "a          running");
        assert_eq!(lines[2], "longer-id  failed");
    }

    #[test]
    fn status_tint_vocabulary_is_closed() {
        assert_eq!(
            status_tint("running"),
            Some(theme::status_token(theme::Status::Working))
        );
        assert_eq!(
            status_tint("failed"),
            Some(theme::status_token(theme::Status::Error))
        );
        assert_eq!(
            status_tint("held"),
            Some(theme::status_token(theme::Status::Warning))
        );
        // Unknown, mixed-case, and decorated words stay at the terminal
        // default rather than guessing a semantic.
        assert_eq!(status_tint("RUNNING"), None);
        assert_eq!(status_tint("—"), None);
        assert_eq!(status_tint("running \x1b[31m"), None);
        assert_eq!(status_tint(""), None);
    }
}
