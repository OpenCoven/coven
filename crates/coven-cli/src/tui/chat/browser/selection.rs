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

    pub(super) fn select_source(&mut self) {
        if self.project_view.tree.is_some() {
            self.notice = "Open the file first · Enter".into();
            return;
        }
        match Excerpt::capture(&self.github, self.anchor) {
            Ok(excerpt) => {
                self.review = Some(Source {
                    excerpt,
                    offline: false,
                    purpose: if self.github.directory() {
                        Purpose::Overview
                    } else {
                        Purpose::Explain
                    },
                });
                self.scroll = 0;
            }
            Err(e) => self.notice = e.into(),
        }
    }

    pub(super) fn review_key(&mut self, key: K) {
        self.notice.clear();
        let Some(review) = &mut self.review else {
            return;
        };
        let read_only = self.state.pos.tab == Tab::Page;
        match key {
            K::Up | K::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            K::Down | K::Char('j') => self.scroll = self.scroll.saturating_add(1),
            K::PageDown => self.scroll = self.scroll.saturating_add(5),
            K::PageUp => self.scroll = self.scroll.saturating_sub(5),
            K::Home => self.scroll = 0,
            K::End => self.scroll = u16::MAX,
            K::Char('s') if read_only => {
                self.review = None;
                self.return_to_source();
            }
            _ if read_only => {}
            K::Char('1') => review.purpose = Purpose::Overview,
            K::Char('2') => review.purpose = Purpose::Checklist,
            K::Char('3') => review.purpose = Purpose::Explain,
            K::Char('c') => {
                let mut source = self.review.take().unwrap();
                source.offline = true;
                source.purpose = Purpose::Checklist;
                let page = source.excerpt.reading_plan();
                self.anchor = None;
                self.accept(
                    Document {
                        source: Some(source),
                        ..Document::new(page)
                    },
                    false,
                    "Local reading plan · no model · P save",
                );
            }
            K::Char('y') => {
                #[cfg(feature = "local-layout")]
                match coven_workspace::page::generate_from(&review.excerpt, review.purpose) {
                    Ok(rx) => {
                        self.job = Some(rx);
                        self.pending_source = self.review.take();
                        self.anchor = None;
                        self.scroll = 0;
                    }
                    Err(e) => self.notice = e.into(),
                }
                #[cfg(not(feature = "local-layout"))]
                {
                    self.notice = "Local AI requires local-layout".into();
                }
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
