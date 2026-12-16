//! A bounded snapshot the user can inspect before choosing whether to submit.
//! Only the displayed text is shared. Provenance never comes from the model.
use crate::reader::github::Explorer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Overview,
    Checklist,
    Explain,
}

impl Purpose {
    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Checklist => "Onboarding",
            Self::Explain => "Explain",
        }
    }
    #[cfg(feature = "local-layout")]
    pub(super) fn instruction(self) -> &'static str {
        match self {
            Self::Overview=>"Summarize the repository from this excerpt. Use notes for purpose, structure and useful entry points.",
            Self::Checklist=>"Create an onboarding checklist with three to six task rows. Each task should guide a newcomer to explore a specific file, concept or dependency in the excerpt.",
            Self::Explain=>"Explain this selection with three to six notes. Cite visible line numbers or section names. Describe specific symbols, relationships and constraints."
        }
    }
}

#[derive(Debug, Clone)]
pub struct Excerpt {
    pub url: String,
    pub index: usize,
    pub label: String,
    pub(super) text: String,
}

impl Excerpt {
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn capture(explorer: &Explorer, anchor: Option<usize>) -> Result<Self, &'static str> {
        if explorer.reader().busy() || explorer.failed() {
            return Err("Open a readable source first");
        }
        let url = explorer
            .current()
            .ok_or("Open a repository first")?
            .to_owned();
        let items = explorer.reader().items();
        let cursor = explorer.reader().index();
        let mut text = String::new();
        let mut index = cursor;
        let label = if explorer.directory() {
            text.push_str("Directory entries\n");
            for item in items.iter().take(40) {
                if text.len() + item.text.len() + 1 > 1800 {
                    break;
                }
                text.push_str(&item.text);
                text.push('\n');
            }
            if !explorer.readme().is_empty() {
                text.push_str("\nREADME excerpt\n");
                for item in explorer.readme() {
                    if text.len() + item.text.len() + 1 > 4096 {
                        break;
                    }
                    text.push_str(&item.text);
                    text.push('\n');
                }
            }
            "Directory excerpt".into()
        } else {
            let last = match anchor {
                Some(start) if start < items.len() => {
                    index = start.min(cursor);
                    start.max(cursor)
                }
                Some(_) => return Err("Select the range again"),
                None => cursor.saturating_add(39).min(items.len() - 1),
            };
            let mut end = index;
            for (i, item) in items.iter().enumerate().take(last + 1).skip(index) {
                if text.len() + item.text.len() + 1 > 4096 || i - index >= 40 {
                    if anchor.is_some() || i == index {
                        return Err("Select fewer rows · limit 40 rows / 4 KiB");
                    }
                    break;
                }
                text.push_str(&item.text);
                text.push('\n');
                end = i;
            }
            let unit = if explorer.numbered() {
                "Lines"
            } else {
                "Blocks"
            };
            format!("{unit} {}–{}", index + 1, end + 1)
        };
        Ok(Self {
            url,
            index,
            label,
            text,
        })
    }
}
