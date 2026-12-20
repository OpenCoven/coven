use super::*;
use coven_workspace::page::{Excerpt, Purpose};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub excerpt: Excerpt,
    pub purpose: Purpose,
    #[serde(default)]
    pub offline: bool,
}

impl Browser {
    pub(super) fn source(&self) -> Option<&Source> {
        self.state.generated.as_ref()?.source.as_ref()
    }

    pub(super) fn review_key(&mut self, key: K) {
        self.notice.clear();
        match key {
            K::Up | K::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            K::Down | K::Char('j') => self.scroll = self.scroll.saturating_add(1),
            K::PageDown => self.scroll = self.scroll.saturating_add(5),
            K::PageUp => self.scroll = self.scroll.saturating_sub(5),
            K::Home => self.scroll = 0,
            K::End => self.scroll = u16::MAX,
            K::Char('s') => {
                self.review = None;
                self.return_to_source();
            }
            _ => {}
        }
    }
    pub(super) fn return_to_source(&mut self) {
        if let Some(source) = self.source().cloned() {
            let clip = &source.excerpt;
            self.project_input(&clip.url);
            self.project_view.restore = Some(clip.index);
        }
    }
}
