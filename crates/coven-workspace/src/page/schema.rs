//! Pages carry display data only. Links resolve inside this exact page.
//! Neither a daemon identity nor a capability can be supplied by a document.
use super::{Kind, Page};
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    version: u8,
    page: Page,
}

const INVALID: &str = "Invalid page · previous view kept";

impl Page {
    pub fn parse_layout(text: &str) -> Result<Self, &'static str> {
        if text.len() > 64 * 1024 {
            return Err(INVALID);
        }
        let json = if let Some(body) = text.strip_prefix("```coven-page") {
            body.strip_suffix("```").ok_or(INVALID)?.trim()
        } else {
            text
        };
        let layout: Layout = serde_json::from_str(json).map_err(|_| INVALID)?;
        if layout.version != 1 {
            return Err(INVALID);
        }
        layout.page.validate()?;
        Ok(layout.page)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let label = |s: &str, n| {
            !s.trim().is_empty()
                && !s.contains('\n')
                && s.chars().count() <= n
                && crate::clean(s) == s
        };
        if !label(&self.title, 72) || !(1..=64).contains(&self.rows.len()) {
            return Err(INVALID);
        }
        let mut ids = HashSet::new();
        let mut bytes = 0;
        for r in &self.rows {
            bytes += r.detail.len() + r.label.len() + r.id.len();
            if r.id.is_empty()
                || r.id.len() > 64
                || !r
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                || !ids.insert(&r.id)
                || !label(&r.label, 80)
                || r.detail.len() > 8192
                || bytes > 48 * 1024
                || crate::clean(&r.detail) != r.detail
                || matches!(r.kind, Kind::Percent(101..))
            {
                return Err(INVALID);
            }
            match r.kind {
                Kind::Chart => {
                    let values: Vec<_> = r.detail.split_whitespace().collect();
                    if !(1..=64).contains(&values.len())
                        || values
                            .iter()
                            .any(|v| !matches!(v.parse::<u8>(), Ok(0..=100)))
                    {
                        return Err(INVALID);
                    }
                }
                Kind::Table => {
                    let mut rows = r.detail.lines().map(|s| s.split('|').count());
                    let cols = rows.next().ok_or(INVALID)?;
                    if !(2..=8).contains(&cols)
                        || r.detail.lines().count() > 64
                        || rows.any(|n| n != cols)
                    {
                        return Err(INVALID);
                    }
                }
                _ => {}
            }
        }
        for r in &self.rows {
            if r.kind == Kind::Link && (!ids.contains(&r.detail) || r.id == r.detail) {
                return Err(INVALID);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn layouts_are_bounded_and_cannot_select_external_targets() {
        let link = json!({"id":"a","kind":"link","label":"Open","detail":"b"});
        let row = json!({"id":"b","kind":"chart","label":"Sample","detail":"1 37 98"});
        let mut layout = json!({"version":1,"page":{"title":"A","rows":[link,row]}});
        assert!(Page::parse_layout(&layout.to_string()).is_ok());
        for (key, value) in [
            ("id", json!("a")),
            ("kind", json!("run")),
            ("detail", json!("101")),
            ("label", json!("\u{202e}")),
            ("href", json!("tool")),
        ] {
            let mut bad = layout.clone();
            bad["page"]["rows"][1][key] = value;
            assert!(Page::parse_layout(&bad.to_string()).is_err());
        }
        layout["page"]["rows"][0]["detail"] = json!("outside");
        assert!(Page::parse_layout(&layout.to_string()).is_err());
        layout["page"]["rows"][0]["detail"] = json!("b");
        layout["version"] = json!(2);
        assert!(Page::parse_layout(&layout.to_string()).is_err());
        assert!(Page::parse_layout(&"x".repeat(65537)).is_err());
    }
}
