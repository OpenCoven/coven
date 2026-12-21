//! Explicit local setup, separate from the visual profile picker.
use super::*;
use crate::familiar_create::{derive_id, orders::Plan};
use crossterm::event::{KeyCode as K, KeyModifiers as Mods};
use std::{path::PathBuf, thread::JoinHandle};

#[derive(Default, PartialEq, Eq)]
enum Step {
    #[default]
    Edit,
    Review,
    Saving,
    Done,
}

#[derive(Default)]
pub(in crate::tui::chat) struct Setup {
    home: Option<PathBuf>,
    job: Option<JoinHandle<anyhow::Result<Plan>>>,
    plan: Option<Plan>,
    faces: HashMap<String, usize>,
    index: usize,
    name: String,
    error: String,
    step: Step,
}

impl Setup {
    pub(in crate::tui::chat) fn start(&mut self, home: Option<PathBuf>) {
        self.home = home;
        if self.home.is_some() {
            self.reload();
        }
    }
    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub(super) fn needed(&self) -> bool {
        self.home.is_some() && !self.busy() && self.plan.as_ref().is_none_or(|p| !p.valid)
    }
    pub(super) fn face(&self, id: &str) -> Option<usize> {
        self.faces.get(id).copied()
    }
    pub(super) fn reload(&mut self) {
        if self.busy() {
            return;
        }
        self.step = Step::Edit;
        self.error.clear();
        self.name.clear();
        self.index = 0;
        self.plan = None;
        if let Some(home) = self.home.clone() {
            self.job = Some(std::thread::spawn(move || Plan::load(&home)));
        } else {
            self.error = "COVEN_HOME unavailable".into();
        }
    }
    pub(super) fn poll(&mut self) -> bool {
        if !self.job.as_ref().is_some_and(|t| t.is_finished()) {
            return false;
        }
        let Some(job) = self.job.take() else {
            return false;
        };
        let saving = self.step == Step::Saving;
        match job
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Orders worker stopped")))
        {
            Err(err) => {
                self.error = err.to_string();
                self.step = Step::Edit;
                if !saving {
                    self.faces.clear();
                }
            }
            Ok(plan) => {
                self.faces.clear();
                if plan.valid {
                    for m in &plan.members {
                        if let Some(i) = FACES.iter().position(|(_, key, _)| {
                            m.order
                                .as_deref()
                                .is_some_and(|v| key.eq_ignore_ascii_case(v))
                        }) {
                            self.faces.insert(m.id.clone(), i);
                        }
                    }
                }
                self.index = plan
                    .members
                    .iter()
                    .position(|m| m.order.as_ref().is_none_or(|k| !plan.keys.contains(k)))
                    .unwrap_or(0);
                self.plan = Some(plan);
                self.step = if saving { Step::Done } else { Step::Edit };
            }
        }
        true
    }
    pub(super) fn insert(&mut self, s: &str) {
        if self.step == Step::Edit
            && self.plan.as_ref().is_some_and(|p| p.members.is_empty())
            && !self.busy()
        {
            if self.name.len() + s.len() <= 96 && !s.chars().any(char::is_control) {
                self.name.push_str(s);
                self.error.clear();
            } else {
                self.error = "Use one short name".into();
            }
        }
    }
    pub(super) fn move_by(&mut self, step: isize) {
        let n = self.plan.as_ref().map_or(0, |p| p.members.len());
        if n > 0 {
            self.index = (self.index as isize + step).rem_euclid(n as isize) as usize;
        }
    }
    pub(super) fn assign(&mut self, index: usize, step: isize) {
        let Some(p) = self.plan.as_mut() else { return };
        let Some(member) = p.members.get_mut(index) else {
            return;
        };
        self.index = index;
        if self.step != Step::Edit || step == 0 || self.job.is_some() {
            return;
        }
        let n = p.keys.len();
        let i = p
            .keys
            .iter()
            .position(|k| Some(k) == member.order.as_ref())
            .map_or(if step > 0 { 0 } else { n - 1 }, |i| {
                (i as isize + step).rem_euclid(n as isize) as usize
            });
        member.order = Some(p.keys[i].clone());
        self.error.clear();
    }
}

pub(super) fn proceed(h: &mut State) {
    let s = &mut h.setup;
    if s.busy() {
        return;
    }
    if s.step == Step::Done {
        h.close();
        return;
    }
    let (Some(plan), Some(home)) = (&s.plan, s.home.clone()) else {
        return;
    };
    if s.step == Step::Review {
        let plan = plan.clone();
        let name = s.name.trim().to_owned();
        s.step = Step::Saving;
        s.job = Some(std::thread::spawn(move || plan.save(&home, &name)));
        return;
    }
    if plan.members.is_empty() {
        if derive_id(&s.name).is_empty() {
            s.error = "Use a name with a-z or 0-9".into();
            return;
        }
    } else {
        if let Some(i) = plan
            .members
            .iter()
            .position(|m| m.order.as_ref().is_none_or(|k| !plan.keys.contains(k)))
        {
            s.index = i;
            s.error = "Choose an Order with ← →".into();
            return;
        }
        if plan
            .members
            .iter()
            .filter(|m| m.order.as_deref() == Some("supreme"))
            .count()
            != 1
        {
            s.error = "Choose exactly one supreme".into();
            return;
        }
    }
    s.error.clear();
    s.step = Step::Review;
}

pub(super) fn key(h: &mut State, code: K, mods: Mods) {
    let s = &mut h.setup;
    match code {
        K::Esc if s.step == Step::Review => s.step = Step::Edit,
        K::Esc | K::F(10) => h.close(),
        K::Enter => proceed(h),
        K::Up | K::BackTab => s.move_by(-1),
        K::Down | K::Tab => s.move_by(1),
        K::Left => s.assign(s.index, -1),
        K::Right => s.assign(s.index, 1),
        K::Backspace if s.step == Step::Edit => {
            s.name.pop();
            s.error.clear();
        }
        K::Char('r' | 'R')
            if mods.contains(Mods::CONTROL)
                || s.plan.as_ref().is_none_or(|p| !p.members.is_empty()) =>
        {
            s.reload()
        }
        K::Char(c) if !mods.intersects(Mods::CONTROL | Mods::ALT) => s.insert(&c.to_string()),
        _ => {}
    }
}

pub(super) fn draw(buf: &mut Buffer, app: &mut App, area: Rect) {
    let h = &mut app.home;
    let width = area.width.min(62);
    let members = h
        .setup
        .plan
        .as_ref()
        .map_or(0, |p| p.members.len().min(9) as u16);
    let height = area.height.min((members + 10).max(13));
    let r = Rect::new(
        (area.width - width) / 2,
        (area.height - height) / 2,
        width,
        height,
    );
    h.graphics.cover(r);
    h.graphics.frame(r, BG);
    h.hits.clear();
    h.hit(area, Action::Close);
    h.hit(r, Action::Ignore);
    panel::dim(buf, area);
    card(buf, r, SURFACE, mix(SURFACE, LAV, 28));
    let line = |n| Rect::new(r.x + 2, r.y + n, width - 4, 1);
    let close = Rect::new(r.right() - 4, r.y + 1, 3, 1);
    center(buf, close, "×", DIM);
    h.hit(close, Action::Close);
    let s = &h.setup;
    let review = s.step == Step::Review;
    let title = match s.step {
        Step::Review => "Review Orders",
        Step::Saving => "Saving Orders…",
        Step::Done => "Orders verified",
        Step::Edit => "Familiar Orders",
    };
    text(buf, line(1), title, INK, true);
    if s.busy() {
        center(buf, r, "Checking roster…", DIM);
        return;
    }
    let footer = line(height - 2);
    let reload = Rect::new(footer.x, footer.y, 9, 1);
    if !s.error.is_empty() {
        text(buf, line(height - 4), &s.error, LAV, true);
        text(buf, line(height - 3), "Details · coven doctor", DIM, false);
    }
    let Some(plan) = &s.plan else {
        center(buf, reload, "R Reload", LAV);
        h.hit(reload, Action::Reload);
        return;
    };
    let new = plan.members.is_empty();
    let done = s.step == Step::Done;
    let prompt = if done {
        "Saved · Permissions unchanged"
    } else if review {
        if plan.installing() {
            "Install 9 Orders + save roster"
        } else {
            "Save roster · Keep registry"
        }
    } else if new {
        "Name your first supreme"
    } else if plan.valid {
        "Each familiar belongs to one Order."
    } else {
        "Assign one supreme · ← →"
    };
    text(buf, line(2), prompt, DIM, false);
    if height >= 12 {
        let note = if done {
            "Add more with coven familiar create NAME --order KEY"
        } else if new && review {
            "Save to create this familiar and its workspace."
        } else if new {
            "Every Coven has one supreme to coordinate the others."
        } else if review {
            "Check each assignment. Esc returns to editing."
        } else {
            "↑ ↓  Familiar     ← →  Order"
        };
        text(buf, line(3), note, DIM, false);
        text(
            buf,
            line(height - 5),
            "Orders do not grant permissions or change chat profiles.",
            DIM,
            false,
        );
    }
    let start = if height >= 12 { 5 } else { 3 };
    let end = height - if height >= 12 { 5 } else { 4 };
    let visible = usize::from((end - start).max(1));
    let mut actions = Vec::with_capacity(3 * visible + 1);
    if new {
        let row = line(start);
        fill(buf, row, mix(SURFACE, LAV, 12));
        let label = if review {
            format!("supreme · {}", derive_id(&s.name))
        } else {
            format!("› {}▏", s.name)
        };
        text(buf, row, &label, INK, true);
        if height >= 13 {
            if review {
                text(buf, line(start + 1), s.name.trim(), DIM, false);
            } else {
                text(
                    buf,
                    line(start + 1),
                    "Save creates a local workspace.",
                    DIM,
                    false,
                );
            }
        }
    } else {
        let offset = s.index.saturating_add(1).saturating_sub(visible);
        for (j, m) in plan.members.iter().skip(offset).take(visible).enumerate() {
            let i = offset + j;
            let row = line(start + j as u16);
            let selected = s.index == i;
            if selected {
                fill(buf, row, mix(SURFACE, LAV, 14));
            }
            let split = row.width / 2;
            let left = Rect::new(row.x + split - 2, row.y, 3, 1);
            let right = Rect::new(row.right() - 3, row.y, 3, 1);
            text(
                buf,
                Rect {
                    width: split - 2,
                    ..row
                },
                &m.id,
                INK,
                selected,
            );
            let order = m.order.as_deref().unwrap_or("Choose");
            text(
                buf,
                Rect::new(left.right(), row.y, right.x - left.right(), 1),
                order,
                LAV,
                true,
            );
            actions.push((row, Action::Assignment(i, 0)));
            if !review && !done {
                center(buf, left, "‹", DIM);
                center(buf, right, "›", DIM);
                actions.push((left, Action::Assignment(i, -1)));
                actions.push((right, Action::Assignment(i, 1)));
            }
        }
        if s.error.is_empty() {
            let count = plan
                .members
                .iter()
                .filter(|m| m.order.as_ref().is_some_and(|k| plan.keys.contains(k)))
                .count();
            text(
                buf,
                line(height - 3),
                &format!(
                    "{count}/{} assigned · {} Orders",
                    plan.members.len(),
                    plan.keys.len()
                ),
                DIM,
                false,
            );
        }
    }
    let next = Rect::new(footer.right() - 11, footer.y, 11, 1);
    let label = if done {
        "↵ Done"
    } else if review {
        "↵ Save"
    } else {
        "↵ Review"
    };
    fill(buf, next, mix(SURFACE, LAV, 22));
    center(buf, next, label, INK);
    if !done {
        if review {
            text(buf, footer, "Esc Edit", DIM, false);
            actions.push((reload, Action::EditOrders));
        } else {
            center(buf, reload, if new { "^R Reload" } else { "R Reload" }, DIM);
            actions.push((reload, Action::Reload));
        }
    }
    h.hits.extend(actions);
    h.hit(next, Action::Continue);
}
