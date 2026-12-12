//! Read-only sources. Documents never enter a chat input, command or model request.
use crate::{clean, review::Record, Scope};
use reqwest::{blocking::Client, redirect, Url};
use scraper::Html;
use std::{io::Read, sync::mpsc, time::Duration};

type Result<T> = std::result::Result<T, &'static str>;
const LIMIT: u64 = 2_000_000;
const REFUSED: &str = "Unsupported source";
const FAILED: &str = "Source unavailable";
const ROOTS: [&str; 5] = [
    "/OpenCoven/coven",
    "/zed-industries/gpui",
    "/alexrudloff/tuidraw",
    "/Gentleman-Programming/gentle-shell-gpui",
    "/jeremychone/rust-genai",
];

fn permitted(mut url: Url) -> Result<Url> {
    let host = url.host_str().ok_or(REFUSED)?;
    let path = url.path();
    if url.scheme() != "https"
        || url.port().is_some()
        || url.query().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || path.contains('%')
        || path.contains("//")
        || !(matches!(
            host,
            "docs.rs" | "docs.opencoven.ai" | "gpui.rs" | "ratatui.rs"
        ) || host == "github.com"
            && ROOTS
                .iter()
                .any(|r| path == *r || path.strip_prefix(r).is_some_and(|s| s.starts_with('/'))))
    {
        return Err(REFUSED);
    }
    url.set_fragment(None);
    if url.as_str().len() > 1024 {
        return Err(REFUSED);
    }
    Ok(url)
}

fn address(raw: &str, base: Option<&Url>) -> Result<Url> {
    if raw.len() > 1024
        || raw.contains(['\\', '@'])
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(REFUSED);
    }
    permitted(
        Url::options()
            .base_url(base)
            .parse(raw)
            .map_err(|_| REFUSED)?,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub text: String,
    pub link: Option<Url>,
}
#[derive(Clone, Debug, Default)]
struct Page {
    origin: String,
    local: Option<Record>,
    items: Vec<Item>,
    shortened: bool,
    index: usize,
}
impl Page {
    fn add(&mut self, raw: &str, link: Option<Url>) -> bool {
        let text = clean(raw).split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            return true;
        }
        if self.items.len() >= 350 {
            self.shortened = true;
            return false;
        }
        let mut excerpt: String = text.chars().take(260).collect();
        if excerpt.len() != text.len() {
            excerpt = excerpt.chars().take(259).collect();
            excerpt.push('…');
            self.shortened = true;
        }
        self.items.push(Item {
            text: excerpt,
            link,
        });
        true
    }
    fn parse(url: Url, html: &str) -> Result<Self> {
        if html.len() as u64 > LIMIT {
            return Err("Page too large");
        }
        let doc = Html::parse_document(html);
        let mut page = Page {
            origin: url.to_string(),
            ..Page::default()
        };
        'items: for node in doc.tree.nodes() {
            let Some(text) = node.value().as_text() else {
                continue;
            };
            let mut link = None;
            for (depth, parent) in node.ancestors().enumerate() {
                if depth >= 64 {
                    page.shortened = true;
                    continue 'items;
                }
                if let Some(el) = parent.value().as_element() {
                    if el.attr("hidden").is_some()
                        || matches!(
                            el.name(),
                            "script"
                                | "style"
                                | "noscript"
                                | "head"
                                | "template"
                                | "iframe"
                                | "form"
                                | "svg"
                                | "object"
                        )
                    {
                        continue 'items;
                    }
                    if el.name() == "a" {
                        link = el
                            .attr("href")
                            .and_then(|h| address(h, Some(&url)).ok())
                            .filter(|u| u != &url);
                    }
                }
            }
            if !page.add(text, link) {
                break;
            }
        }
        if page.items.is_empty() {
            return Err("No readable text");
        }
        Ok(page)
    }
    fn fetch(url: Url) -> Result<Self> {
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .referer(false)
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| FAILED)?;
        let response = client
            .get(url.clone())
            .header("Accept", "text/html")
            .send()
            .map_err(|_| FAILED)?;
        if response.status().is_redirection() {
            return Err("Redirect refused");
        }
        if response.status() != 200
            || !response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| {
                    s.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("text/html")
                })
        {
            return Err(FAILED);
        }
        let mut bytes = vec![];
        response
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| FAILED)?;
        Self::parse(
            url,
            std::str::from_utf8(&bytes).map_err(|_| "Expected UTF-8")?,
        )
    }
}

#[derive(Default)]
pub struct Reader {
    scope: Option<Scope>,
    pages: Vec<Page>,
    current: usize,
    pins: Vec<Page>,
    browsing: Option<usize>,
    pending: Option<mpsc::Receiver<Result<Page>>>,
    pub active: bool,
}

impl Reader {
    pub fn sync(&mut self, scope: &Scope, records: &[Record]) {
        if self.scope.as_ref() != Some(scope) {
            *self = Self {
                scope: Some(scope.clone()),
                ..Self::default()
            };
        }
        let valid = |p: &Page| p.local.as_ref().is_none_or(|r| records.contains(r));
        self.pins.retain(valid);
        if self.browsing.is_some_and(|i| i >= self.pins.len()) {
            self.browsing = None;
        }
        if !self.pages.iter().all(valid) {
            self.pages.clear();
            self.current = 0;
            self.close();
        }
    }
    pub fn close(&mut self) {
        self.pending = None;
        self.active = false;
        self.browsing = None;
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }
    fn push(&mut self, page: Page) {
        self.pages.truncate(self.current + 1);
        if self.pages.len() >= 24 {
            self.pages.remove(0);
        }
        self.pages.push(page);
        self.current = self.pages.len() - 1;
        self.active = true;
        self.browsing = None;
    }
    pub fn local(&mut self, record: &Record) {
        self.cancel();
        let mut page = Page {
            origin: format!("Daemon · {} · {}", record.title, record.status.label()),
            local: Some(record.clone()),
            ..Page::default()
        };
        for s in record.detail.lines() {
            if !page.add(s, None) {
                break;
            }
        }
        if !page.items.is_empty() {
            self.push(page);
        }
    }
    pub fn open(&mut self, raw: &str) -> Result<()> {
        let url = address(raw, None)?;
        if self.busy() {
            return Err("Esc cancels current request");
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(Page::fetch(url));
        });
        Ok(())
    }
    pub fn poll(&mut self) -> Option<Result<()>> {
        let answer = match self.pending.as_ref()?.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(_) => Err(FAILED),
            Ok(result) => result,
        };
        self.pending = None;
        Some(answer.map(|page| self.push(page)))
    }
    fn page(&self) -> Option<&Page> {
        if let Some(i) = self.browsing {
            self.pins.get(i)
        } else {
            self.pages.get(self.current)
        }
    }
    pub fn origin(&self) -> String {
        let Some(page) = self.page() else {
            return String::new();
        };
        let tag = if page.local.is_some() {
            ""
        } else {
            "Untrusted · "
        };
        let shortened = if page.shortened { " · truncated" } else { "" };
        let pin = self
            .browsing
            .map(|i| format!("Pin {}/{} · ", i + 1, self.pins.len()))
            .unwrap_or_default();
        format!("{pin}{tag}{}{shortened}", page.origin)
    }
    pub fn items(&self) -> &[Item] {
        self.page().map_or(&[], |p| p.items.as_slice())
    }
    pub fn index(&self) -> usize {
        self.page().map_or(0, |p| p.index)
    }
    pub fn step(&mut self, d: isize) {
        if let Some(i) = &mut self.browsing {
            *i = i.saturating_add_signed(d).min(self.pins.len() - 1);
        } else if let Some(p) = self.pages.get_mut(self.current) {
            p.index = p.index.saturating_add_signed(d).min(p.items.len() - 1);
        }
    }
    pub fn history(&mut self, d: isize) {
        self.cancel();
        self.browsing = None;
        if !self.pages.is_empty() {
            self.active = true;
            self.current = self
                .current
                .saturating_add_signed(d)
                .min(self.pages.len() - 1);
        }
    }
    pub fn find(&mut self, needle: &str) -> Result<()> {
        let needle = needle.trim().to_lowercase();
        let page = self
            .pages
            .get_mut(self.current)
            .ok_or("Open a source first")?;
        for offset in 1..=page.items.len() {
            let i = (page.index + offset) % page.items.len();
            if !needle.is_empty() && page.items[i].text.to_lowercase().contains(&needle) {
                page.index = i;
                self.browsing = None;
                self.active = true;
                return Ok(());
            }
        }
        Err("No match")
    }
    pub fn pin(&mut self) -> Result<()> {
        if self.pins.len() >= 24 {
            return Err("Pin limit reached");
        }
        let p = self.page().ok_or("No source")?;
        let item = p.items[p.index].clone();
        if self.browsing.is_some() {
            return Err("Already pinned");
        }
        let origin = format!("{} · ¶{}", p.origin, p.index + 1);
        if self
            .pins
            .iter()
            .any(|pin| pin.origin == origin && pin.local == p.local && pin.items[0] == item)
        {
            return Err("Already pinned");
        }
        self.pins.push(Page {
            origin,
            items: vec![item],
            index: 0,
            ..p.clone()
        });
        Ok(())
    }
    pub fn browse(&mut self) -> Result<()> {
        if self.pins.is_empty() {
            return Err("No pins");
        }
        self.active = true;
        self.browsing = if self.browsing.is_some() {
            None
        } else {
            Some(0)
        };
        Ok(())
    }
    pub fn remove_pin(&mut self) {
        if let Some(i) = self.browsing.take() {
            self.pins.remove(i);
            if !self.pins.is_empty() {
                self.browsing = Some(i.min(self.pins.len() - 1));
            }
        }
    }
    pub fn follow(&mut self) -> Result<()> {
        if let Some(i) = self.browsing.take() {
            self.push(self.pins[i].clone());
            return Ok(());
        }
        let url = self
            .items()
            .get(self.index())
            .and_then(|i| i.link.clone())
            .ok_or("No eligible link")?;
        self.open(url.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn docs() -> Url {
        address("https://docs.rs/item/", None).unwrap()
    }
    #[test]
    fn reject_ambient_access_and_path_confusion() {
        for bad in [
            "http://docs.rs/",
            "https://docs.rs:81",
            "https://docs.rs.evil.invalid",
            "https://user@docs.rs/",
            "https://docs.rs/?token=1",
            "https://127.0.0.1",
            "https://github.com/OpenCoven/coven-other",
            "https://github.com/OpenCoven/coven/%2f..",
            "https://github.com/OpenCoven/coven/../other",
            "file:///tmp/private",
            "https://docs.\nrs",
            "javascript:alert(1)",
        ] {
            assert!(address(bad, None).is_err(), "{bad}");
        }
        assert_eq!(
            address("guide#frag", Some(&docs())).unwrap().as_str(),
            "https://docs.rs/item/guide"
        );
        assert!(address("https://github.com/OpenCoven/coven/issues", None).is_ok());
    }
    #[test]
    fn bounded_text_and_links_only() {
        let p=Page::parse(docs(),&format!("<script>hidden</script><form><p>hidden</p></form><p hidden>hidden</p><a href='/link'><b>text\u{1b}\u{202e}</b></a><a href='file:///etc/passwd'>blocked</a><p>{}</p>{}","雨".repeat(270),"<p>more</p>".repeat(400))).unwrap();
        assert_eq!(p.items.len(), 350);
        assert_eq!(p.items[0].text, "text");
        assert!(p.items[0].link.is_some());
        assert!(p.items[1].link.is_none());
        assert_eq!(p.items[2].text.chars().count(), 260);
        assert!(p.shortened);
        assert!(Page::parse(docs(), &"a".repeat(LIMIT as usize + 1)).is_err());
    }
    #[test]
    fn history_pins_and_failure_preserve_provenance() {
        let mut r = Reader::default();
        let mut scope = crate::tests::target().scope;
        r.sync(&scope, &[]);
        r.push(Page::parse(docs(), "<p>One</p><p>Two</p>").unwrap());
        r.find("TWO").unwrap();
        r.pin().unwrap();
        assert!(r.pin().is_err());
        r.push(Page::parse(docs(), "Other").unwrap());
        r.history(-1);
        assert_eq!(r.index(), 1);
        r.history(1);
        assert!(r.open("file:///tmp").is_err());
        assert_eq!(r.items()[0].text, "Other");
        r.browse().unwrap();
        assert!(r
            .origin()
            .contains("Untrusted · https://docs.rs/item/ · ¶2"));
        assert_eq!(r.items()[0].text, "Two");
        let (tx, rx) = mpsc::channel();
        r.pending = Some(rx);
        scope.session.push('x');
        r.sync(&scope, &[]);
        assert!(tx.send(Page::parse(docs(), "late")).is_err());
        assert!(r.items().is_empty());
        assert!(r.browse().is_err());
    }
    #[test]
    #[ignore = "requires public HTTPS connectivity"]
    fn live_read_only() {
        let p = Page::fetch(address("https://docs.rs/gpui/latest/gpui/", None).unwrap()).unwrap();
        assert!(p
            .items
            .iter()
            .any(|i| i.text.to_lowercase().contains("gpui")));
        assert!(p.items.iter().any(|i| i.link.is_some()));
    }
}
