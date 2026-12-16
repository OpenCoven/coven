//! A bounded snapshot the user can inspect before choosing whether to submit.
//! Only the displayed text is shared. Provenance never comes from the model.
use crate::reader::github::{Explorer, Project};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Excerpt {
    pub url: String,
    pub index: usize,
    pub label: String,
    pub(super) text: String,
}

impl Excerpt {
    /// Build reading tasks out of an explicitly captured excerpt. The text
    /// stays a snapshot and is never interpreted as file paths or actions.
    pub fn reading_plan(&self) -> super::Page {
        use super::{Kind, Page, Row};
        let repo = self
            .url
            .trim_start_matches("https://github.com/")
            .split('/')
            .take(2)
            .collect::<Vec<_>>()
            .join("/");
        let mut rows = Vec::new();
        let mut add = |id: &str, kind, label: &str, detail: &str| {
            rows.push(Row {
                id: id.into(),
                kind,
                label: label.chars().take(72).collect(),
                detail: detail.into(),
            })
        };
        let source = self.text();
        if let Some(entries) = source.strip_prefix("Directory entries\n") {
            let (tree, readme) = entries
                .split_once("\nREADME excerpt\n")
                .unwrap_or((entries, ""));
            add("map", Kind::Tree, "Project structure", tree.trim_end());
            if !readme.trim().is_empty() {
                add(
                    "purpose",
                    Kind::Task,
                    "Identify the project’s purpose",
                    readme.trim_end(),
                );
            }
            let groups = [
                (
                    "setup",
                    "Find the setup instructions",
                    &["contributing", "readme", "install"][..],
                ),
                (
                    "deps",
                    "Review dependencies",
                    &[
                        "cargo.toml",
                        "package.json",
                        "pyproject.toml",
                        "go.mod",
                        "requirements.txt",
                    ][..],
                ),
                (
                    "code",
                    "Trace an entry point",
                    &["src", "crates", "lib", "apps", "packages", "main."][..],
                ),
                (
                    "tests",
                    "Find the test suite",
                    &["tests", "test", "spec", "scripts", ".github"][..],
                ),
            ];
            for (id, label, keywords) in groups {
                if let Some(name) = tree
                    .lines()
                    .map(str::trim)
                    .find(|l| keywords.iter().any(|k| l.to_lowercase().starts_with(k)))
                {
                    add(
                        id,
                        Kind::Task,
                        &format!("{label} · {name}"),
                        &format!("S opens the source listing. Locate {name} and inspect its role."),
                    );
                }
            }
        } else {
            add("clip", Kind::Source, &self.label, source);
            add(
                "purpose",
                Kind::Task,
                "Describe this selection",
                "Identify its purpose and the file it belongs to. X shows the original selection.",
            );
            add(
                "dependencies",
                Kind::Task,
                "Trace a dependency",
                "Choose a name or reference in the selection and use S to find it in context.",
            );
        }
        add("questions",Kind::Task,"Record open questions","Check the captured excerpt against the current source. Note unanswered questions in chat.");
        Page {
            title: format!("Explore {repo}").chars().take(72).collect(),
            rows,
        }
    }
    pub fn valid(&self) -> bool {
        self.url.len() <= 2070
            && self
                .url
                .parse::<Project>()
                .is_ok_and(|p| p.url() == self.url)
            && self.index < 4000
            && !self.text.trim().is_empty()
            && self.text.len() <= 4096
            && crate::clean(&self.text) == self.text
            && !self.label.is_empty()
            && self.label.len() <= 80
            && !self.label.contains('\n')
            && crate::clean(&self.label) == self.label
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_bounded_reading_plan_uses_only_observed_entries() {
        let mut source = Excerpt {
            url: "https://github.com/Org/Repo".into(),
            index: 0,
            label: "Directory excerpt".into(),
            text: "Directory entries\nREADME.md\nsrc/\nCargo.toml\n\nREADME excerpt\nExample"
                .into(),
        };
        assert!(source.valid());
        let page = source.reading_plan();
        assert!(page.validate().is_ok());
        assert!(page.rows.iter().any(|r| r.label.contains("Cargo.toml")));
        assert!(!page.rows.iter().any(|r| r.id == "tests"));
        for url in ["https://example.org/Org/Repo", "Org/Repo", "file:///a"] {
            source.url = url.into();
            assert!(!source.valid());
        }
    }
}
