//! Project HTML into bounded, inert reading blocks. Inline markup is not a
//! paragraph break. A link still has to pass the same policy as a typed URL.
use super::{address, clean, Item, Page, Result, Url, LIMIT};
use scraper::{ElementRef, Html};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockKind {
    #[default]
    Paragraph,
    Heading(u8),
    Label,
    Bullet,
    Quote,
    Code,
    TableRow,
    Card,
    Continuation,
}

fn skip(el: ElementRef<'_>) -> bool {
    el.attr("hidden").is_some()
        || el.attr("aria-hidden") == Some("true")
        || matches!(
            el.attr("role"),
            Some("navigation" | "search" | "banner" | "contentinfo")
        )
        || matches!(
            el.value().name(),
            "script"
                | "style"
                | "noscript"
                | "head"
                | "template"
                | "iframe"
                | "form"
                | "svg"
                | "object"
                | "nav"
                | "aside"
                | "footer"
                | "button"
                | "dialog"
                | "select"
                | "textarea"
                | "canvas"
        )
}

fn visible(el: ElementRef<'_>) -> bool {
    let mut parents = el.ancestors().filter_map(ElementRef::wrap);
    !skip(el) && !parents.by_ref().take(64).any(skip) && parents.next().is_none()
}

#[derive(Default)]
struct Flow {
    text: String,
    links: Vec<(String, Url)>,
}

fn prose(raw: &str) -> String {
    clean(raw).split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Article<'a> {
    link_base: Option<&'a Url>,
    page: Page,
    flow: Flow,
}

impl Page {
    pub(super) fn parse(url: Url, html: &str) -> Result<Self> {
        if html.len() as u64 > LIMIT {
            return Err("Page too large");
        }
        let doc = Html::parse_document(html);
        let root = doc.root_element();
        let main = root
            .descendent_elements()
            .find(|el| {
                (el.value().name() == "main" || el.attr("role") == Some("main")) && visible(*el)
            })
            .unwrap_or(root);
        let mut articles = main
            .descendent_elements()
            .filter(|el| el.value().name() == "article" && visible(*el));
        let content = match (articles.next(), articles.next()) {
            (Some(article), None) => article,
            _ => main,
        };
        Self::from_element(&url, content, true)
    }

    pub(super) fn from_element(url: &Url, content: ElementRef<'_>, links: bool) -> Result<Self> {
        let mut article = Article {
            link_base: links.then_some(url),
            page: Page {
                origin: url.to_string(),
                ..Page::default()
            },
            flow: Flow::default(),
        };
        if !skip(content) {
            article.visit(content, 0, BlockKind::Paragraph);
            article.flush(BlockKind::Paragraph);
        }
        let mut page = article.page;
        // Skip breadcrumbs and toolbars before an article title. Keep a short
        // introductory label when it is the only item above the heading.
        if let Some(n) = page
            .items
            .iter()
            .take(12)
            .position(|i| i.kind == BlockKind::Heading(1))
        {
            if n > 1 {
                page.items.drain(..n);
            }
        }
        for i in 0..page.items.len().saturating_sub(1) {
            let item = &page.items[i];
            let next = &page.items[i + 1];
            if item.kind == BlockKind::Paragraph
                && item.link.is_none()
                && item.text.chars().count() <= 36
                && !item.text.ends_with(['.', ':', '!', '?'])
                && (matches!(next.kind, BlockKind::Heading(_))
                    || (next.kind == BlockKind::Paragraph && next.text.len() > 76))
            {
                page.items[i].kind = BlockKind::Label;
            }
        }
        if page.items.is_empty() {
            return Err("No readable text");
        }
        Ok(page)
    }
}

impl Article<'_> {
    fn emit(&mut self, mut kind: BlockKind, mut text: &str, link: Option<Url>) {
        while !text.is_empty() {
            if self.page.items.len() >= 350 {
                self.page.shortened = true;
                return;
            }
            let end = text.char_indices().nth(260).map_or(text.len(), |(n, _)| {
                text[..n].rfind(' ').filter(|&i| i > n / 2).unwrap_or(n)
            });
            self.page.items.push(Item {
                kind,
                text: text[..end].to_owned(),
                link: link.clone(),
            });
            text = text[end..].trim_start();
            if kind != BlockKind::Code {
                kind = BlockKind::Continuation;
            }
        }
    }

    fn flush(&mut self, kind: BlockKind) {
        let Flow { text, mut links } = std::mem::take(&mut self.flow);
        if kind == BlockKind::Code {
            for line in clean(&text.replace('\t', "    ")).lines() {
                self.emit(kind, line.trim_end(), None);
            }
            return;
        }
        let text = prose(&text);
        let text = if kind == BlockKind::Card {
            text.trim_end_matches(" ·").to_owned()
        } else {
            text
        };
        if text.is_empty() {
            return;
        }
        let link = if links.len() == 1 && (kind == BlockKind::Card || links[0].0 == text) {
            links.pop().map(|(_, url)| url)
        } else {
            None
        };
        self.emit(kind, &text, link);
        for (label, url) in links {
            self.emit(BlockKind::Paragraph, &label, Some(url));
        }
    }

    fn visit(&mut self, el: ElementRef<'_>, depth: usize, parent: BlockKind) {
        use BlockKind::*;
        if depth >= 64 || self.page.items.len() >= 350 {
            self.page.shortened = true;
            return;
        }
        if skip(el) {
            return;
        }
        let name = el.value().name();
        if name == "br" && parent == Card {
            self.flow.text.push(' ');
            return;
        }
        if name == "br" {
            if parent == Code {
                self.flow.text.push('\n');
            } else {
                self.flush(parent);
            }
            return;
        }
        let link = self.link_base.filter(|_| name == "a").and_then(|base| {
            address(el.attr("href")?, Some(base))
                .ok()
                .filter(|url| url != base)
        });
        let kind = match name {
            _ if parent == Code || parent == Card => None,
            "pre" => Some(Code),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Some(Heading(name.as_bytes()[1] - b'0')),
            "li" => Some(Bullet),
            "blockquote" => Some(Quote),
            "tr" => Some(TableRow),
            "p" if matches!(parent, Bullet | Quote) => Some(parent),
            "a" if el
                .child_elements()
                .any(|e| matches!(e.value().name(), "h1" | "h2" | "h3" | "h4" | "p" | "div")) =>
            {
                Some(Card)
            }
            "a" if matches!(
                el.parent()
                    .and_then(ElementRef::wrap)
                    .map(|e| e.value().name()),
                Some("div" | "body" | "article" | "main" | "section")
            ) =>
            {
                Some(Paragraph)
            }
            "p" | "div" | "section" | "header" | "article" | "main" | "dl" | "dt" | "dd"
            | "summary" | "figcaption" | "figure" | "ul" | "ol" | "table" => Some(Paragraph),
            _ => None,
        };
        if kind.is_some() {
            self.flush(parent);
        }
        let current = kind.unwrap_or(parent);
        if parent == TableRow && matches!(name, "td" | "th") && !self.flow.text.trim().is_empty() {
            self.flow.text.push_str("  │  ");
        }
        if parent == Card && !self.flow.text.trim().is_empty() {
            match name {
                "h1" | "h2" | "h3" | "h4" => self.flow.text.push_str(" · "),
                "p" => self.flow.text.push_str(" — "),
                "code" | "span"
                    if el
                        .parent()
                        .and_then(ElementRef::wrap)
                        .is_some_and(|e| e.value().name() == "a") =>
                {
                    self.flow.text.push_str(" · ")
                }
                _ => {}
            }
        }
        let start = self.flow.text.len();
        for child in el.children() {
            if let Some(raw) = child.value().as_text() {
                self.flow.text.push_str(raw);
            } else if let Some(child) = ElementRef::wrap(child) {
                self.visit(child, depth + 1, current);
            }
        }
        if let Some(url) = link {
            if let Some(raw) = self.flow.text.get(start..) {
                let label = prose(raw);
                if !label.is_empty() && self.flow.links.len() < 350 {
                    self.flow.links.push((label, url));
                }
            }
        }
        if kind.is_some() {
            self.flush(current);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(html: &str) -> Page {
        Page::parse(Url::parse("https://docs.opencoven.ai/docs").unwrap(), html).unwrap()
    }

    #[test]
    fn article_preserves_sentences_and_omits_chrome() {
        let p = parse(
            r##"<nav>Menu</nav><main><aside>Duplicate</aside><article>
        <header><h1>From install to <em>evidence.</em></h1></header>
        <p>Run <code>coven</code> <strong>today</strong>.<button>Copy</button></p>
        <h2><a href="#start">Get started</a></h2>
        <div aria-hidden="true">noise</div>
        <a href="/docs/guide"><h3>Guide</h3><p>Read <b>this</b> first.</p></a>
        <pre><code><span>one</span>
  two</code></pre>
        <ul><li><strong>9</strong> sections</li></ul>
        </article><footer>End</footer></main>"##,
        );
        assert_eq!(p.items.len(), 7);
        assert_eq!(p.items[0].text, "From install to evidence.");
        assert_eq!(p.items[1].text, "Run coven today.");
        assert_eq!(p.items[2].kind, BlockKind::Heading(2));
        assert_eq!(p.items[3].kind, BlockKind::Card);
        assert_eq!(p.items[3].text, "Guide — Read this first.");
        assert_eq!(p.items[3].link.as_ref().unwrap().path(), "/docs/guide");
        assert_eq!(p.items[4].kind, BlockKind::Code);
        assert_eq!(p.items[5].text, "  two");
        assert_eq!(p.items[6].text, "9 sections");
    }

    #[test]
    fn long_paragraphs_continue_and_links_remain_separately_navigable() {
        let p = parse(&format!(
            "<p>{}end.</p><p>Open <a href='/a'>A</a> or <a href='/b'>B</a>.</p>",
            "word ".repeat(70)
        ));
        assert_eq!(p.items[1].kind, BlockKind::Continuation);
        assert!(p.items[1].text.ends_with("end."));
        assert_eq!(p.items[2].text, "Open A or B.");
        assert_eq!(p.items[3].link.as_ref().unwrap().path(), "/a");
        assert_eq!(p.items[4].link.as_ref().unwrap().path(), "/b");
    }
}
