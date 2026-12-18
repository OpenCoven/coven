//! Public GitHub HTML and explicit public repository searches. Keep navigation independent of the docs
//! allowlist, with no ambient credentials, redirects or executable content.
pub mod review;
use super::{clean, BlockKind, Item, Page, Reader, Result, Url, REFUSED};
use scraper::{Html, Selector};
use std::{collections::HashSet, str::FromStr};

#[derive(Clone, Debug)]
pub struct Project(Url, Option<usize>);

/// Only the fixed search endpoint receives an explicitly submitted query.
/// No project path, authorization, or repository contents are attached.
pub fn search_repositories(query: &str) -> Result<Vec<String>> {
    let query = query.trim();
    if query.is_empty()
        || query.len() > 120
        || !query
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
        || !query.bytes().any(|b| b.is_ascii_alphanumeric())
    {
        return Err("Enter a repository name or Organization/Repo");
    }
    let mut url = Url::parse("https://api.github.com/search/repositories").map_err(|_| REFUSED)?;
    url.query_pairs_mut()
        .append_pair("q", &format!("{query} in:name is:public"))
        .append_pair("per_page", "10");
    bounded_download(|| {
        let body = Page::fetch_text(&url, "application/json")
            .map_err(|_| "Search unavailable · try Organization/Repo")?;
        repository_names(&body)
    })
}

fn repository_names(body: &str) -> Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Results {
        items: Vec<Repo>,
    }
    #[derive(serde::Deserialize)]
    struct Repo {
        full_name: String,
        private: bool,
    }
    let results: Results = serde_json::from_str(body).map_err(|_| "Unreadable GitHub results")?;
    let mut names = Vec::new();
    for item in results.items.into_iter().take(10) {
        let name = item.full_name;
        if !item.private
            && name.matches('/').count() == 1
            && name.parse::<Project>().is_ok()
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    Ok(names)
}

// Esc drops the result. Keep the network limit across cancel/reopen cycles.
fn bounded_download<T, E: From<&'static str>>(
    download: impl FnOnce() -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    ACTIVE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < 4).then_some(n + 1)
        })
        .map_err(|_| "Previous downloads still finishing")?;
    let result = download();
    ACTIVE.fetch_sub(1, Ordering::Relaxed);
    result
}

const INVALID: &str = "Expected Organization/Repo or GitHub tree/blob URL";

impl Project {
    pub fn url(&self) -> &str {
        self.0.as_str()
    }
    pub fn repository(&self) -> Option<&str> {
        let slug = self.0.path().strip_prefix('/')?;
        (slug.matches('/').count() == 1).then_some(slug)
    }
    pub fn line(&self) -> Option<usize> {
        self.1
    }
}

impl FromStr for Project {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self> {
        // Check raw segments before URL parsing can normalize dot paths.
        let (name, line) = if let Some((name, fragment)) = name.split_once("#L") {
            let line = fragment
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or(INVALID)?;
            (name, Some(line))
        } else {
            (name, None)
        };
        let full = name.strip_prefix("https://github.com/");
        let (owner, rest) = full.unwrap_or(name).split_once('/').ok_or(INVALID)?;
        let (repo, route) = rest.split_once('/').unwrap_or((rest, ""));
        if full.is_none() && rest.contains('/') {
            return Err(INVALID);
        }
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
            return Err(INVALID);
        }
        let root =
            Url::parse(&format!("https://github.com/{owner}/{repo}")).map_err(|_| INVALID)?;
        if line.is_some() && !route.starts_with("blob/") {
            return Err(INVALID);
        }
        let url = if route.is_empty() {
            root
        } else {
            entry_url(&root, &format!("/{owner}/{repo}/{route}")).ok_or(INVALID)?
        };
        Ok(Self(url, line))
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
        || path.chars().any(|c| c.is_control() || c.is_whitespace())
        || path.ends_with('/')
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
        || match parts.next()? {
            "tree" => parts.next()?.is_empty(),
            "blob" => parts.next()?.is_empty() || parts.next()?.is_empty(),
            _ => true,
        }
    {
        return None;
    }
    base.join(path).ok()
}

fn valid_branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains("..")
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with('.'))
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-._/".contains(c))
}

// Use the token classes GitHub already rendered. Style is advisory and
// never changes source text. Offsets refer to sanitized UTF-8, without the gutter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    Comment,
    Literal,
    Keyword,
    Symbol,
    Number,
}

#[derive(Debug, Clone)]
pub struct Highlight {
    pub bytes: std::ops::Range<usize>,
    pub style_kind: Token,
}

fn source_line(cell: scraper::ElementRef<'_>) -> (String, Vec<Highlight>, bool) {
    let mut line = String::new();
    let mut colors = Vec::new();
    for text in cell.descendants().filter(|node| node.value().is_text()) {
        let mut style_kind = None;
        let mut hidden = false;
        for ancestor in text
            .ancestors()
            .take(32)
            .filter_map(scraper::ElementRef::wrap)
        {
            if ancestor == cell {
                break;
            }
            if matches!(ancestor.value().name(), "script" | "style" | "template")
                || ancestor.attr("hidden").is_some()
            {
                hidden = true;
                break;
            }
            style_kind = style_kind.or_else(|| {
                ancestor.value().classes().find_map(|class| match class {
                    "pl-c" => Some(Token::Comment),
                    "pl-s" | "pl-s1" | "pl-pds" => Some(Token::Literal),
                    "pl-k" | "pl-kos" | "pl-storage" => Some(Token::Keyword),
                    "pl-en" | "pl-ent" | "pl-v" | "pl-smi" | "pl-s3" => Some(Token::Symbol),
                    "pl-c1" | "pl-c2" => Some(Token::Number),
                    _ => None,
                })
            });
        }
        if hidden {
            continue;
        }
        let start = line.len();
        let chunk = clean(&text.value().as_text().unwrap().replace('\t', "    ")).replace('\n', "");
        line.push_str(&chunk);
        if let Some(style_kind) = style_kind.filter(|_| start < line.len() && colors.len() < 256) {
            colors.push(Highlight {
                bytes: start..line.len(),
                style_kind,
            });
        }
        if line.len() > 4096 {
            break;
        }
    }
    let end = line.char_indices().nth(1024).map(|(i, _)| i);
    if let Some(end) = end {
        line.truncate(end);
        colors.retain(|c| c.bytes.end <= end);
        line.push('…');
    }
    (line, colors, end.is_some())
}

fn parse(url: &Url, html: &str) -> Result<Page> {
    let doc = Html::parse_document(html);
    let branch = doc
        .select(&Selector::parse("button[id^=ref-picker-repos-header-ref-selector]").unwrap())
        .next()
        .map(|b| b.text().collect::<String>())
        .filter(|s| valid_branch(s))
        .unwrap_or_default();
    let mut page = Page {
        branch,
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
        if let Ok(mut md) = Page::from_element(url, article, false) {
            if blob {
                md.branch = page.branch;
                return Ok(md);
            }
            page.readme = md.items;
        }
    }
    if blob {
        page.numbered = true;
        let code = Selector::parse("[data-testid=code-cell][data-line-number]").unwrap();
        for cell in doc.select(&code) {
            let Some(n) = cell
                .attr("data-line-number")
                .and_then(|v| v.parse::<u32>().ok())
            else {
                continue;
            };
            if n as usize != page.items.len() + 1 || page.items.len() == 4000 {
                page.shortened = true;
                break;
            }
            let (line, colors, cut) = source_line(cell);
            page.shortened |= cut;
            page.colors.push(colors);
            page.items.push(Item {
                kind: BlockKind::Code,
                text: format!("{n:>4}  {line}"),
                link: None,
            });
        }
        // GitHub can render just the first thousand rows even when the HTML
        // is within our byte budget. Only trust its own file-size banner here.
        let size = Selector::parse("[data-testid=blob-size]").unwrap();
        let reported = doc.select(&size).next().and_then(|banner| {
            let summary = banner.text().collect::<String>();
            let (count, _) = summary.trim().split_once(" lines")?;
            count.replace(',', "").parse::<usize>().ok()
        });
        page.shortened |= reported.is_some_and(|count| count > page.items.len());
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
    target: Option<Project>,
    folder: Option<usize>,
}

impl Explorer {
    pub fn show_picker(&mut self) {
        // A closed document still has a current page. Drop that history so
        // the picker cannot resurrect a repository after leaving the reader.
        self.reader = Reader::default();
        self.folder = None;
        self.target = None;
    }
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
            .map(Project::url)
            .or_else(|| self.reader.page().map(|p| p.origin.as_str()))
    }
    pub fn open(&mut self, project: Project) -> Result<()> {
        if self.reader.busy() {
            return Err("Esc cancels current request");
        }
        let url = project.0.clone();
        // Reuse the bounded history for traversals. A reload explicitly bypasses it.
        if let Some(cached) = self
            .reader
            .pages
            .iter()
            .rev()
            .find(|p| p.origin == url.as_str())
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let _ = tx.send(Ok(cached.clone()));
            self.reader.pending = Some(rx);
        } else {
            self.fetch(url)?;
        }
        self.target = Some(project);
        Ok(())
    }
    fn fetch(&mut self, url: Url) -> Result<()> {
        self.reader.load(url, |url| {
            bounded_download(|| Page::fetch_html(&url).and_then(|html| parse(&url, &html)))
        })
    }
    pub fn reload(&mut self) -> Result<()> {
        let project = match self.target.clone() {
            Some(p) => p,
            None => self.current().ok_or(REFUSED)?.parse::<Project>()?,
        };
        self.fetch(project.0.clone())?;
        self.target = Some(project);
        Ok(())
    }
    pub fn current(&self) -> Option<&str> {
        self.reader.page().map(|p| p.origin.as_str())
    }
    pub fn failed(&self) -> bool {
        self.target.is_some() && !self.reader.busy()
    }
    pub fn branch(&self) -> &str {
        self.reader.page().map_or("", |p| &p.branch)
    }
    pub fn numbered(&self) -> bool {
        self.reader.page().is_some_and(|p| p.numbered)
    }
    pub fn highlights(&self, index: usize) -> &[Highlight] {
        self.reader
            .page()
            .and_then(|p| p.colors.get(index))
            .map_or(&[], Vec::as_slice)
    }
    pub fn shortened(&self) -> bool {
        self.reader.page().is_some_and(|p| p.shortened)
    }
    pub fn root(&self) -> Option<&str> {
        let path = self.path()?;
        let (_, tail) = path.split_once('/')?;
        Some(
            tail.split_once('/')
                .map_or(path, |(_, rest)| &path[..path.len() - rest.len() - 1]),
        )
    }
    // A ref may itself contain slashes. Only split at a branch verified by
    // GitHub's visible selector. Never guess the end of a branch name.
    pub fn relative(&self) -> Option<&str> {
        let path = self.path()?.strip_prefix(self.root()?)?;
        if path.is_empty() {
            return Some("");
        }
        let (_, rest) = path.strip_prefix('/')?.split_once('/')?;
        let suffix = rest.strip_prefix(self.branch())?;
        if suffix.is_empty() {
            Some("")
        } else {
            suffix.strip_prefix('/')
        }
    }
    pub fn switch_branch(&mut self, branch: &str) -> Result<()> {
        if !valid_branch(branch) {
            return Err("Invalid branch name");
        }
        let root = self.root().ok_or(REFUSED)?;
        self.open(format!("https://github.com/{root}/tree/{branch}").parse()?)
    }
    pub fn parent(&mut self) -> Result<()> {
        let root = self.root().ok_or(REFUSED)?;
        let branch = self.branch();
        let Some(relative) = self.relative() else {
            return self.open(root.parse()?);
        };
        if relative.is_empty() {
            return Err("Already at repository root");
        }
        let dir = relative.rsplit_once('/').map(|(d, _)| d);
        let mut address = format!("https://github.com/{root}/tree/{branch}");
        if let Some(dir) = dir {
            address.push('/');
            address.push_str(dir);
        } else if let Some(cached) = self
            .reader
            .pages
            .iter()
            .rev()
            .find(|p| p.origin == format!("https://github.com/{root}") && p.branch == branch)
        {
            address.clone_from(&cached.origin);
        }
        self.open(address.parse()?)
    }
    pub fn select(&mut self, index: usize) {
        if let Some(p) = self.reader.pages.get_mut(self.reader.current) {
            p.index = index.min(p.items.len().saturating_sub(1));
        }
    }
    pub fn go_line(&mut self, n: usize) -> Result<()> {
        if !self.numbered() || n == 0 || n > self.reader.items().len() {
            return Err("Line outside source preview");
        }
        self.select(n - 1);
        Ok(())
    }
    // Keep file browsing local to a directory the user has actually opened.
    pub fn listing(&self) -> &[Item] {
        if self.directory() {
            return self.reader.items();
        }
        self.folder
            .and_then(|id| self.reader.pages.get(id))
            .map_or(&[], |p| p.items.as_slice())
    }
    fn locate_folder(&self) -> Option<usize> {
        if self.directory() {
            return None;
        }
        let here = self.current()?;
        self.reader.pages.iter().rposition(|p| {
            p.items.first().is_some_and(|i| i.link.is_some())
                && p.items
                    .iter()
                    .any(|i| i.link.as_ref().is_some_and(|u| u.as_str() == here))
        })
    }
    pub fn open_entry(&mut self, index: usize) -> Result<()> {
        let link = self
            .listing()
            .get(index)
            .and_then(|i| i.link.clone())
            .ok_or(REFUSED)?;
        self.open(Project(link, None))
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
        self.open(Project(link, None))
    }
    pub fn poll(&mut self) -> Option<Result<()>> {
        let result = self.reader.poll()?;
        if result.is_ok() {
            self.folder = self.locate_folder();
            if let Some(line) = self.target.take().and_then(|p| p.1) {
                return Some(self.go_line(line));
            }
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
            self.folder = self.locate_folder();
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
    fn search_results_are_public_validated_slugs_only() {
        let body = r#"{"items":[{"full_name":"org/tool","private":false},{"full_name":"org/tool","private":false},{"full_name":"private/repo","private":true},{"full_name":"owner/repo/tree/main","private":false},{"full_name":"https://github.com/user/repo","private":false},{"full_name":"other/ok","private":false}]}"#;
        assert_eq!(repository_names(body).unwrap(), ["org/tool", "other/ok"]);
        for bad in [
            "..",
            "owner/repo",
            "x?token=1",
            "foo\nbar",
            "https://host.org",
        ] {
            assert!(search_repositories(bad).is_err());
        }
    }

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
    fn partial_server_render_is_marked_even_below_our_own_cap() {
        let url = Url::parse("https://github.com/a/b/blob/dev/lib.rs").unwrap();
        let html = r#"<div data-testid="blob-size"><span>6,594 lines (5951 loc) · 157 KB</span></div>
            <div data-testid="code-cell" data-line-number="1">test</div>
            <div data-testid="code-cell" data-line-number="2">test</div>"#;
        assert!(parse(&url, html).unwrap().shortened);
        assert!(!parse(&url, &html.replace("6,594", "2")).unwrap().shortened);
    }

    #[test]
    fn source_preserves_indentation_tokens_and_blank_lines() {
        let url = Url::parse("https://github.com/a/b/blob/dev/lib.rs").unwrap();
        let p = parse(&url, r#"<div data-testid="code-cell" data-line-number="1">  <span class="pl-k">let</span> x = &lt;T&gt;;<script>ignore</script></div>
        <div data-testid="code-cell" data-line-number="2"></div>"#).unwrap();
        assert_eq!(p.items[0].text, "   1    let x = <T>;");
        assert_eq!(p.items[1].text, "   2  ");
        assert_eq!(p.colors[0][0].bytes, 2..5);
        assert_eq!(p.colors[0][0].style_kind, Token::Keyword);
        assert!(parse(&url, "<script>unavailable</script>").is_err());
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    #[test]
    fn check_canonical_routes_before_normalization() {
        for route in [
            "https://github.com/o/r/blob/main/x#L0",
            "https://other.test/o/r",
            "https://github.com/o/r/tree/a/../b",
            "https://github.com/o/r/pulls",
            "https://github.com/o/r/tree/%2F",
            "https://github.com/o/r/tree/d?x",
            "o/r#L1",
        ] {
            assert!(route.parse::<Project>().is_err(), "{route}");
        }
        for branch in ["", "..", "release//3", "a?b", "a%20b", "abc#"] {
            assert!(!valid_branch(branch));
        }
        let p = "https://github.com/o/r/blob/fix/ui/src/test.rs#L2"
            .parse::<Project>()
            .unwrap();
        assert_eq!(p.line(), Some(2));
        assert!(!p.url().contains('#'));
    }
    #[test]
    fn branch_with_slash_cached_parent_line_anchor_and_failure() {
        let mut e = Explorer::default();
        let branch = r#"<button id="ref-picker-repos-header-ref-selector">fix/ui</button>"#;
        let dir = "https://github.com/o/r/tree/fix/ui/src"
            .parse::<Project>()
            .unwrap();
        let file = "https://github.com/o/r/blob/fix/ui/src/a.rs#L2"
            .parse::<Project>()
            .unwrap();
        let rows = r#"<table aria-labelledby="folders-and-files"><tr><td><a title="a.rs" href="/o/r/blob/fix/ui/src/a.rs">a.rs</a></td></tr></table>"#;
        let source = r#"<div data-testid="code-cell" data-line-number="1">A</div><div data-testid="code-cell" data-line-number="2">B</div>"#;
        e.reader
            .push(parse(&dir.0, &format!("{branch}{rows}")).unwrap());
        e.reader
            .push(parse(&file.0, &format!("{branch}{source}")).unwrap());
        e.open(file.clone()).unwrap();
        assert_eq!(e.poll(), Some(Ok(())));
        assert_eq!(e.reader.index(), 1);
        assert_eq!(e.relative(), Some("src/a.rs"));
        assert_eq!(e.listing().len(), 1);
        e.parent().unwrap();
        assert_eq!(e.poll(), Some(Ok(())));
        assert_eq!(e.current(), Some(dir.url()));
        e.open_entry(0).unwrap();
        assert!(e.cancel());
        assert_eq!(e.poll(), None);
        assert_eq!(e.current(), Some(dir.url()));
        let (tx, rx) = std::sync::mpsc::channel();
        e.reader.pending = Some(rx);
        e.target = Some(file.clone());
        tx.send(Err("no preview")).unwrap();
        assert_eq!(e.poll(), Some(Err("no preview")));
        assert_eq!(e.url(), Some(file.url()));
        assert_eq!(e.current(), Some(dir.url()));
        e.history(-1);
        assert_eq!(e.url(), Some(dir.url()));
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    use crate::page::Excerpt;

    #[test]
    fn review_freezes_only_the_requested_lines() {
        let project = "https://github.com/o/r/blob/dev/lib.rs"
            .parse::<Project>()
            .unwrap();
        let source: String = (1..=45)
            .map(|n| {
                format!(r#"<div data-testid="code-cell" data-line-number="{n}">row {n}</div>"#)
            })
            .collect();
        let mut explorer = Explorer::default();
        explorer.reader.push(parse(&project.0, &source).unwrap());
        explorer.go_line(7).unwrap();
        let clip = Excerpt::capture(&explorer, Some(4)).unwrap();
        assert_eq!(clip.label, "Lines 5–7");
        assert_eq!(clip.index, 4);
        assert_eq!(clip.text(), "   5  row 5\n   6  row 6\n   7  row 7\n");
        explorer.go_line(45).unwrap();
        assert!(Excerpt::capture(&explorer, Some(0)).is_err());
        explorer.target = Some(project);
        assert!(Excerpt::capture(&explorer, None).is_err());
        assert_eq!(clip.text().lines().count(), 3);
    }
}
