//! Public GitHub HTML only. Keep project navigation independent of the docs
//! allowlist, with no ambient credentials, redirects or executable content.
use super::{clean, BlockKind, Item, Page, Reader, Result, Url, REFUSED};
use scraper::{Html, Selector};
use std::{collections::HashSet, str::FromStr};

#[derive(Clone, Debug)]
pub struct Project(Url);

impl FromStr for Project {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self> {
        let invalid = "Expected Organization/Repo";
        let (owner, repo) = name.split_once('/').ok_or(invalid)?;
        if !(1..=39).contains(&owner.len())
            || owner.starts_with('-')
            || owner.ends_with('-')
            || !owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !(1..=100).contains(&repo.len())
            || matches!(repo, "." | "..")
            || !repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return Err(invalid);
        }
        Url::parse(&format!("https://github.com/{name}"))
            .map(Self)
            .map_err(|_| invalid)
    }
}

// GitHub supplies the branch (including non-main defaults) and path. Only
// accept root-relative file and folder anchors under this exact project.
fn entry_url(base: &Url, path: &str) -> Option<Url> {
    if path.len() > 2048 {
        return None;
    }
    let lower = path.to_ascii_lowercase();
    if !path.starts_with('/')
        || path.contains("//")
        || path.contains(['?', '#', '\\'])
        || path.chars().any(char::is_control)
        || ["%2f", "%5c", "%2e", "%00"]
            .iter()
            .any(|s| lower.contains(s))
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return None;
    }
    let mut parts = path[1..].split('/');
    let mut root = base.path_segments()?;
    if !parts.next()?.eq_ignore_ascii_case(root.next()?)
        || !parts.next()?.eq_ignore_ascii_case(root.next()?)
        || !matches!(parts.next()?, "tree" | "blob")
        || parts.next()?.is_empty()
        || parts.next()?.is_empty()
    {
        return None;
    }
    base.join(path).ok()
}

fn parse(url: &Url, html: &str) -> Result<Page> {
    let doc = Html::parse_document(html);
    let mut page = Page {
        origin: url.to_string(),
        ..Page::default()
    };
    let blob = url.path_segments().and_then(|mut p| p.nth(2)) == Some("blob");
    if !blob {
        let rows =
            Selector::parse("table[aria-labelledby=folders-and-files] a[title][href]").unwrap();
        let mut seen = HashSet::new();
        for a in doc.select(&rows) {
            let Some(link) = a.attr("href").and_then(|p| entry_url(url, p)) else {
                continue;
            };
            // The title of a collapsed directory path is an explanatory tooltip.
            let name = clean(&a.text().collect::<String>()).replace('\n', " ");
            if name.is_empty() || !seen.insert(link.clone()) {
                continue;
            }
            if page.items.len() == 1000 {
                page.shortened = true;
                break;
            }
            let folder = link.path_segments().and_then(|mut p| p.nth(2)) == Some("tree");
            page.items.push(Item {
                kind: BlockKind::Label,
                text: if folder { format!("{name}/") } else { name },
                link: Some(link),
            });
        }
    }
    if let Some(article) = doc
        .select(&Selector::parse("article.markdown-body").unwrap())
        .next()
    {
        if let Ok(md) = Page::from_element(url, article, false) {
            if blob {
                return Ok(md);
            }
            page.readme = md.items;
        }
    }
    if blob {
        let code = Selector::parse("[data-testid=code-cell][data-line-number]").unwrap();
        for cell in doc.select(&code) {
            let Some(n) = cell
                .attr("data-line-number")
                .and_then(|v| v.parse::<u32>().ok())
            else {
                continue;
            };
            if page.items.len() == 4000 {
                page.shortened = true;
                break;
            }
            let text =
                clean(&cell.text().collect::<String>().replace('\t', "    ")).replace('\n', "");
            let mut line: String = text.chars().take(1024).collect();
            if line.len() < text.len() {
                line.push('…');
                page.shortened = true;
            }
            page.items.push(Item {
                kind: BlockKind::Code,
                text: format!("{n:>4}  {line}"),
                link: None,
            });
        }
    }
    if page.items.is_empty() {
        return Err("No file preview");
    }
    Ok(page)
}

#[derive(Default)]
pub struct Explorer {
    reader: Reader,
    // Retain a failed target for explicit handoff to the signed-in browser.
    target: Option<Url>,
}

impl Explorer {
    pub fn reader(&self) -> &Reader {
        &self.reader
    }
    pub fn path(&self) -> Option<&str> {
        self.reader
            .page()?
            .origin
            .strip_prefix("https://github.com/")
    }
    pub fn readme(&self) -> &[Item] {
        self.reader.page().map_or(&[], |p| &p.readme)
    }
    pub fn directory(&self) -> bool {
        self.reader
            .items()
            .first()
            .is_some_and(|i| i.link.is_some())
    }
    pub fn url(&self) -> Option<&str> {
        self.target
            .as_ref()
            .map(Url::as_str)
            .or_else(|| self.reader.page().map(|p| p.origin.as_str()))
    }
    fn load(&mut self, url: Url) -> Result<()> {
        self.reader
            .load(url.clone(), |url| parse(&url, &Page::fetch_html(&url)?))?;
        self.target = Some(url);
        Ok(())
    }
    pub fn open(&mut self, project: Project) -> Result<()> {
        self.load(project.0)
    }
    pub fn open_readme(&mut self) -> Result<()> {
        let index = self
            .reader
            .items()
            .iter()
            .position(|item| {
                let name = item.text.to_ascii_lowercase();
                !name.ends_with('/') && (name == "readme" || name.starts_with("readme."))
            })
            .ok_or("No README in this folder")?;
        self.step(index as isize - self.reader.index() as isize);
        self.follow()
    }
    pub fn follow(&mut self) -> Result<()> {
        let link = self
            .reader
            .items()
            .get(self.reader.index())
            .and_then(|i| i.link.clone())
            .ok_or(REFUSED)?;
        self.load(link)
    }
    pub fn poll(&mut self) -> Option<Result<()>> {
        let result = self.reader.poll()?;
        if result.is_ok() {
            self.target = None;
        }
        Some(result)
    }
    pub fn cancel(&mut self) -> bool {
        if self.reader.cancel() {
            self.target = None;
            true
        } else {
            false
        }
    }
    pub fn history(&mut self, d: isize) {
        if self.target.take().is_none() {
            self.reader.history(d);
        }
    }
    pub fn step(&mut self, d: isize) {
        self.target = None;
        self.reader.step(d);
    }
    pub fn find(&mut self, needle: &str) -> Result<()> {
        self.target = None;
        self.reader.find(needle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_project_names_and_same_project_file_links() {
        for raw in [
            "a",
            "a/.",
            "a/..",
            "../b",
            "-a/b",
            "a/b/c",
            "a/b?x",
            "user@host/x",
            "a/%2e",
            "a/b#c",
            "a/b\\c",
            "a/\n",
        ] {
            assert!(raw.parse::<Project>().is_err(), "{raw}");
        }
        let base = "an-org/a.b_c".parse::<Project>().unwrap().0;
        assert!(super::super::address(base.as_str(), None).is_err());
        assert_eq!(
            entry_url(&base, "/An-Org/a.b_c/blob/dev/a%20b.rs")
                .unwrap()
                .as_str(),
            "https://github.com/An-Org/a.b_c/blob/dev/a%20b.rs"
        );
        for path in [
            "//other.com/x",
            "https://github.com/an-org/a.b_c",
            "/an-org/a.b_cc/tree/main/path",
            "/an-org/a.b_c/issues/1",
            "/an-org/a.b_c/tree/main/%2e%2E/path",
            "/an-org/a.b_c/blob/main/../file",
            "/an-org/a.b_c/tree/main/a%2fb",
            "/an-org/a.b_c/tree/main/a?query",
            "/an-org/a.b_c/tree/main/file#x",
        ] {
            assert!(entry_url(&base, path).is_none(), "{path}");
        }
    }

    #[test]
    fn rendered_file_table_and_markdown_stay_separate() {
        let base = "org/repo".parse::<Project>().unwrap().0;
        let page = parse(&base, r#"
            <a href="/org/repo/blob/dev/noise" title="ignore">x</a>
            <table aria-labelledby="folders-and-files"><tr><td>
            <a title="This path skips through empty directories" href="/Org/Repo/tree/dev/src/foo"><span>src/</span><span>foo</span></a>
            <a title="This path skips through empty directories" href="/Org/Repo/tree/dev/src/foo"><span>src/</span><span>foo</span></a>
            <a title="README.md" href="/Org/Repo/blob/dev/README.md">README.md</a>
            <a title="other" href="/org/other/tree/dev/src">other</a>
            </td></tr></table>
            <article class="markdown-body"><h1>Read me</h1><p>One <b>paragraph</b></p><script>never</script></article>"#).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].text, "src/foo/");
        assert_eq!(page.readme[1].text, "One paragraph");
        let url = page.items[1].link.as_ref().unwrap();
        let md = parse(url, r#"<article class="markdown-body"><h1>Text</h1><p>Read <a href="https://docs.rs/">docs</a></p></article>"#).unwrap();
        assert_eq!(md.items[0].kind, BlockKind::Heading(1));
        assert!(md.items.iter().all(|i| i.link.is_none()));
        let mut explorer = Explorer::default();
        explorer.reader.push(page);
        explorer.find("readme").unwrap();
        explorer.reader.push(md);
        explorer.history(-1);
        assert!(explorer.directory());
        assert_eq!(explorer.reader().index(), 1);
        explorer.history(1);
        assert!(!explorer.directory());
        let expected = base.join("/Org/Repo/blob/dev/README.md").unwrap();
        assert_eq!(explorer.url(), Some(expected.as_str()));
    }

    #[test]
    fn source_preserves_indentation_tokens_and_blank_lines() {
        let url = Url::parse("https://github.com/a/b/blob/dev/lib.rs").unwrap();
        let p = parse(&url, r#"<div data-testid="code-cell" data-line-number="1">  <span>let</span> x = &lt;T&gt;;</div>
        <div data-testid="code-cell" data-line-number="2"></div>"#).unwrap();
        assert_eq!(p.items[0].text, "   1    let x = <T>;");
        assert_eq!(p.items[1].text, "   2  ");
        assert!(parse(&url, "<script>unavailable</script>").is_err());
    }
}
