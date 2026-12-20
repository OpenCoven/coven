//! Public read-only fallbacks. Reconstruct routes from the selected slug and checked
//! identifiers. Never navigate to URLs supplied by a page or a Markdown document.
use super::*;
use scraper::{Html, Selector};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

const UNAVAILABLE: &str = "Repository view unavailable · v HTML · o GitHub";
const MIB: u64 = 1024 * 1024;
fn check(flag: &AtomicBool) -> R<()> {
    if flag.load(Ordering::Relaxed) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

fn page(repo: &str, path: &str, flag: &AtomicBool) -> R<Html> {
    check(flag)?;
    let url = Url::parse(&format!("https://github.com/{repo}{path}")).map_err(|_| UNAVAILABLE)?;
    let text = Page::fetch_bounded(&url, "text/html", 4 * MIB).map_err(|_| UNAVAILABLE)?;
    Ok(Html::parse_document(&text))
}

fn payload(doc: &Html) -> R<V> {
    let sel =
        Selector::parse(r#"script[type="application/json"][data-target="react-app.embeddedData"]"#)
            .unwrap();
    let text = doc
        .select(&sel)
        .next()
        .and_then(|node| node.text().next())
        .ok_or(UNAVAILABLE)?;
    let mut data: V = serde_json::from_str(text).map_err(|_| UNAVAILABLE)?;
    Ok(data["payload"].take())
}

fn history(data: &V) -> R<Vec<Item>> {
    let mut list = Vec::new();
    for group in array(&data["commitsRefRoute"]["commitGroups"])? {
        for c in array(&group["commits"])? {
            let id = sha(&c["oid"])?;
            list.push(Item {
                id,
                title: val(&c["shortMessage"]),
                meta: format!(
                    "GitHub web · {} · {}",
                    val(&c["authors"][0]["displayName"]),
                    val(&c["committedDate"])
                ),
                state: "Commit".into(),
                body: "Summary only · o opens the commit on GitHub".into(),
                ..Default::default()
            });
            if list.len() == 50 {
                return Ok(list);
            }
        }
    }
    if list.is_empty() {
        return Err(UNAVAILABLE.into());
    }
    Ok(list)
}

fn listings(repo: &str, t: usize, data: &V) -> R<Vec<Item>> {
    let route = if t == 1 {
        "repoPullsDashboardContentRoute"
    } else {
        "issuesIndexContentRoute"
    };
    array(&data[route]["results"])?
        .iter()
        .take(50)
        .map(|entry| {
            let v = if t == 1 { entry } else { &entry["issue"] };
            if !val(&v["repoNameWithOwner"]).eq_ignore_ascii_case(repo) {
                return Err(UNAVAILABLE.into());
            }
            let number = v["number"].as_u64().filter(|n| *n > 0).ok_or(UNAVAILABLE)?;
            let author = val(&v["author"][if t == 1 { "displayLogin" } else { "login" }]);
            let state = val(&v["state"]);
            let state = state
                .rsplit('_')
                .next()
                .filter(|s| matches!(*s, "OPEN" | "CLOSED" | "MERGED" | "DRAFT"))
                .ok_or(UNAVAILABLE)?;
            Ok(Item {
                id: number.to_string(),
                title: val(&v["title"]),
                meta: format!("GitHub web · @{author} · {}", val(&v["createdAt"])),
                state: state.into(),
                head: if t == 1 {
                    sha(&v["headSha"])?
                } else {
                    String::new()
                },
                body: "Summary only · o opens the discussion on GitHub".into(),
            })
        })
        .collect()
}

fn tree(repo: &str, doc: &Html) -> R<String> {
    let sel = Selector::parse("virtual-filter-input[src]").unwrap();
    let path = doc
        .select(&sel)
        .next()
        .and_then(|n| n.attr("src"))
        .ok_or(UNAVAILABLE)?;
    let (base, id) = path.rsplit_once('/').ok_or(UNAVAILABLE)?;
    if !base.eq_ignore_ascii_case(&format!("/{repo}/tree-list")) {
        return Err(UNAVAILABLE.into());
    }
    sha(&V::from(id))
}

pub(super) fn valid(path: &str) -> bool {
    path.len() <= 2048
        && !path.contains(['\n', '\\'])
        && !path.split('/').any(|p| matches!(p, "" | "." | ".."))
        && clean(path) == path
}

fn index(rev: String, items: Vec<Item>, data: &V) -> R<Data> {
    let paths = array(&data["paths"])?;
    if paths.len() > 100_000 || paths.is_empty() {
        return Err(UNAVAILABLE.into());
    }
    let mut files = Vec::new();
    for path in paths {
        if let Some(name) = path.as_str().filter(|s| valid(s)) {
            // File finder supplies names only. An empty object ID disables REST blob fallback.
            files.push((name.to_owned(), String::new()));
        }
    }
    files.sort_unstable();
    if files.is_empty() || files.windows(2).any(|w| w[0] == w[1]) {
        return Err(UNAVAILABLE.into());
    }
    Ok(Data::Index(rev, files, items))
}

pub(super) fn browse(repo: &str, job: Job, flag: &AtomicBool) -> R<Data> {
    let read = |path| payload(&page(repo, path, flag)?);
    match job {
        Job::List(t @ (1 | 2)) => Ok(Data::List(
            t,
            listings(repo, t, &read(if t == 1 { "/pulls" } else { "/issues" })?)?,
        )),
        Job::Index | Job::List(3) => {
            let result = read("/commits/HEAD/").and_then(|data| history(&data));
            if matches!(job, Job::List(3)) {
                return Ok(Data::List(3, result?));
            }
            let items = result.unwrap_or_default();
            let rev = match items.first() {
                Some(c) => c.id.clone(),
                None => sha(&read("")?["codeViewRepoRoute"]["refInfo"]["currentOid"])?,
            };
            let id = tree(repo, &page(repo, &format!("/find/{rev}"), flag)?)?;
            check(flag)?;
            let url = Url::parse(&format!("https://github.com/{repo}/tree-list/{id}"))
                .map_err(|_| UNAVAILABLE)?;
            let body =
                Page::fetch_bounded(&url, "application/json", 8 * MIB).map_err(|_| UNAVAILABLE)?;
            index(
                rev,
                items,
                &serde_json::from_str(&body).map_err(|_| UNAVAILABLE)?,
            )
        }
        _ => Err(UNAVAILABLE.into()),
    }
}

fn raw_url(project: &Project, rev: &str, name: &str) -> R<Url> {
    let repo = project.repository().ok_or(UNAVAILABLE)?;
    let rev = sha(&V::from(rev))?;
    if !valid(name) {
        return Err("Invalid repository path".into());
    }
    let mut url = Url::parse(&format!("https://raw.githubusercontent.com/{repo}/{rev}"))
        .map_err(|_| UNAVAILABLE)?;
    url.path_segments_mut()
        .map_err(|_| UNAVAILABLE)?
        .extend(name.split('/'));
    Ok(url)
}

// Only immutable commit URLs. Share bounded bytes across reopens, never private data or failures.
#[derive(Default)]
struct Cache(VecDeque<(Url, Arc<Vec<u8>>)>);
impl Cache {
    fn insert(&mut self, key: Url, data: Arc<Vec<u8>>) {
        self.0.retain(|(k, _)| k != &key);
        self.0.push_back((key, data));
        while self.0.len() > 32
            || self.0.iter().map(|(_, v)| v.len()).sum::<usize>() > 24 * MIB as usize
        {
            self.0.pop_front();
        }
    }
}
static CACHE: Mutex<Cache> = Mutex::new(Cache(VecDeque::new()));

fn raw(url: Url, limit: u64, flag: &AtomicBool) -> R<Vec<u8>> {
    check(flag)?;
    let hit = CACHE
        .lock()
        .ok()
        .and_then(|c| c.0.iter().find(|(k, _)| k == &url).map(|(_, v)| v.clone()));
    if let Some(bytes) = hit.filter(|b| b.len() as u64 <= limit) {
        return Ok((*bytes).clone());
    }
    bounded_download(|| {
        check(flag)?;
        let response = Page::response(
            &url,
            "*/*",
            &[
                "text/plain",
                "application/octet-stream",
                "image/png",
                "image/jpeg",
                "image/webp",
                "image/bmp",
                "image/svg+xml",
                "image/gif",
                "video/mp4",
                "video/webm",
                "video/quicktime",
                "video/x-msvideo",
                "video/x-matroska",
                "video/x-m4v",
            ],
        )?;
        let bytes = Page::read_bytes(response, limit).map_err(|e| match e {
            "Page too large" if limit == 4 * MIB => "File exceeds 4 MiB · o GitHub",
            "Page too large" => "Media exceeds 16 MiB · o GitHub",
            _ => e,
        })?;
        check(flag)?;
        let data = Arc::new(bytes);
        if let Ok(mut cache) = CACHE.lock() {
            cache.insert(url, data.clone())
        }
        Ok((*data).clone())
    })
}

fn pinned(
    project: &Project,
    rev: &str,
    name: &str,
    id: &str,
    limit: u64,
    flag: &AtomicBool,
) -> R<Vec<u8>> {
    if !id.is_empty() {
        sha(&V::from(id))?;
    }
    let url = raw_url(project, rev, name)?;
    match raw(url, limit, flag) {
        Err(e)
            if !id.is_empty()
                && matches!(e.as_str(), crate::reader::FAILED | "Redirect refused") =>
        {
            super::blob(project, id, limit, flag)
        }
        result => result,
    }
}

pub fn file(project: &Project, rev: &str, name: String, id: &str, flag: &AtomicBool) -> R<Data> {
    let bytes = pinned(project, rev, &name, id, 4 * MIB, flag)?;
    document(name, bytes)
}
pub fn media_file(
    project: &Project,
    rev: &str,
    name: &str,
    id: &str,
    flag: &AtomicBool,
) -> R<Vec<u8>> {
    pinned(project, rev, name, id, 16 * MIB, flag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pinned_urls_encode_names_and_reject_untrusted_routes() {
        let repo = "a/b".parse().unwrap();
        let rev = "b".repeat(40);
        let url = raw_url(&repo, &rev, "test/#? %2E.md").unwrap();
        assert_eq!(
            url.as_str(),
            format!("https://raw.githubusercontent.com/a/b/{rev}/test/%23%3F%20%252E.md")
        );
        for name in [
            "",
            "/etc",
            "../a",
            "a/./b",
            "x//y",
            "x\\y",
            "a\nb",
            "x\x1b",
            "a/\u{202e}b",
        ] {
            assert!(raw_url(&repo, &rev, name).is_err());
        }
        assert!(raw_url(&repo, "main", "x").is_err());
        let stop = AtomicBool::new(true);
        assert_eq!(
            file(&repo, &rev, "x".into(), "", &stop).unwrap_err(),
            "Cancelled"
        );
        assert!(media_file(&repo, &rev, "x", "bad", &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn web_index_validates_tree_and_names() {
        let rev = "a".repeat(40);
        let doc = |base: &str| {
            Html::parse_document(&format!(
                "<virtual-filter-input src='{base}/{rev}'></virtual-filter-input>"
            ))
        };
        assert_eq!(tree("o/r", &doc("/O/R/tree-list")).unwrap(), rev);
        for b in [
            "/other/r/tree-list",
            "https://github.com/o/r/tree-list",
            "/o/r/other",
        ] {
            assert!(tree("o/r", &doc(b)).is_err());
        }
        let Data::Index(_, files, _) = index(
            rev.clone(),
            vec![],
            &json!({"paths":["z","a/../b","a","/","x\n"]}),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            files,
            [
                ("a".to_owned(), String::new()),
                ("z".to_owned(), String::new())
            ]
        );
        assert!(index(rev, vec![], &json!({"paths":["x","x"]})).is_err());
    }

    #[test]
    fn summaries_are_explicit_and_scoped_to_the_repository() {
        let rev = "a".repeat(40);
        let doc = Html::parse_document(&format!(
            r#"<script type="application/json" data-target="react-app.embeddedData">{{"payload":{{"commitsRefRoute":{{"commitGroups":[{{"commits":[{{"oid":"{rev}","shortMessage":"title"}}]}}]}}}}}}</script>"#
        ));
        let list = history(&payload(&doc).unwrap()).unwrap();
        assert_eq!(list[0].id, rev);
        assert!(list[0].body.contains("Summary only"));
        let issue = json!({"issuesIndexContentRoute":{"results":[{"issue":{"number":12,"title":"test\u{001b}","state":"REPO_ISSUE_STATE_OPEN","repoNameWithOwner":"a/b"}}]}});
        assert_eq!(listings("a/b", 2, &issue).unwrap()[0].title, "test");
        assert!(listings("b/c", 2, &issue).is_err());
        let prs = json!({"repoPullsDashboardContentRoute":{"results":[{"number":1,"headSha":rev,"state":"REPO_PULL_REQUEST_STATE_OPEN","repoNameWithOwner":"a/b"}]}});
        assert_eq!(listings("a/b", 1, &prs).unwrap()[0].head, rev);
        assert!(listings("a/b", 1, &issue).is_err());
    }

    #[test]
    fn cache_is_bounded_and_revision_specific() {
        let repo = "a/b".parse().unwrap();
        let key = |i| raw_url(&repo, &format!("{i:040x}"), "a").unwrap();
        let mut cache = Cache::default();
        for i in 0..40 {
            cache.insert(key(i), Arc::new(vec![i]));
        }
        assert_eq!(cache.0.len(), 32);
        assert_eq!(cache.0[0].0, key(8));
        cache.insert(key(39), Arc::new(vec![0; 16 * MIB as usize]));
        cache.insert(key(40), Arc::new(vec![0; 9 * MIB as usize]));
        assert_eq!(cache.0.len(), 1);
    }
}
