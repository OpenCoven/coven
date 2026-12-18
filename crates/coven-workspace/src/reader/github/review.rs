//! Public GitHub review data for the native reader. No CLI credentials, checkout or disk cache.
mod web;
use super::{bounded_download, Page, Project, Url};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value as V;
use std::sync::atomic::{AtomicBool, Ordering};
pub type R<T> = Result<T, String>;
#[derive(Default, Clone, Debug)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub meta: String,
    pub body: String,
    pub state: String,
    pub head: String,
}
#[derive(Default, Debug)]
pub struct File {
    pub name: String,
    pub patch: String,
    pub add: u64,
    pub del: u64,
    pub status: String,
}
#[derive(Debug)]
pub enum Data {
    Index(String, Vec<(String, String)>, Vec<Item>),
    List(usize, Vec<Item>),
    Blob(String, Vec<String>),
    Diff(usize, Item, Vec<File>),
}
#[derive(Clone, Debug)]
pub enum Job {
    Index,
    List(usize),
    Blob(String, String),
    Diff(usize, Item),
}
fn clean(s: &str) -> String {
    crate::clean(&s.replace('\t', "    "))
}
fn val(v: &V) -> String {
    clean(v.as_str().unwrap_or_default())
}
fn array(v: &V) -> R<&Vec<V>> {
    v.as_array()
        .ok_or("Unexpected response from GitHub.".into())
}
fn sha(v: &V) -> R<String> {
    let s = v.as_str().unwrap_or_default();
    if s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Missing Git object ID.".into());
    }
    Ok(s.to_owned())
}
fn commits(data: &V) -> R<Vec<Item>> {
    array(data)?
        .iter()
        .map(|v| {
            let c = &v["commit"];
            let msg = val(&c["message"]);
            let (title, body) = msg.split_once('\n').unwrap_or((&msg, ""));
            Ok(Item {
                id: sha(&v["sha"])?,
                title: title.into(),
                body: body.trim().into(),
                meta: format!(
                    "{} · {}",
                    val(&c["author"]["name"]),
                    val(&c["author"]["date"])
                ),
                state: "Commit".into(),
                ..Item::default()
            })
        })
        .collect()
}
pub use web::{file, media_file};
/// Only accept a Git object from the public repository. A Markdown URL
/// or file name never becomes a request URL or a local file name.
pub fn media_blob(project: &Project, id: &str, cancelled: &AtomicBool) -> R<Vec<u8>> {
    blob(project, id, 16 * 1024 * 1024, cancelled)
}
fn blob(project: &Project, id: &str, limit: u64, cancelled: &AtomicBool) -> R<Vec<u8>> {
    let oversized = if limit == 4 * 1024 * 1024 {
        "File exceeds 4 MiB · o GitHub"
    } else {
        "Media exceeds 16 MiB · o GitHub"
    };
    let repo = project.repository().ok_or("Expected repository root")?;
    let id = sha(&V::String(id.into()))?;
    bounded_download(|| {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let url = Url::parse(&format!(
            "https://api.github.com/repos/{repo}/git/blobs/{id}"
        ))
        .map_err(|_| "Invalid repository")?;
        let response = Page::response(
            &url,
            "application/vnd.github.raw+json",
            // GitHub serves UTF-8 blobs (including SVG and LFS pointers) as text.
            &["application/octet-stream", "text/plain"],
        )?;
        if response.content_length().is_some_and(|n| n > limit) {
            return Err(oversized.into());
        }
        Page::read_bytes(response, limit).map_err(|err| match err {
            "Page too large" => oversized.into(),
            _ => err.into(),
        })
    })
}

fn document(name: String, bytes: Vec<u8>) -> R<Data> {
    if bytes.len() > 4 * 1024 * 1024 || bytes.iter().filter(|&&c| c == b'\n').count() > 100_000 {
        return Err("File too large · o GitHub".into());
    }
    if bytes.contains(&0) {
        return Err("Binary file. Open it on GitHub.".into());
    }
    let s = String::from_utf8(bytes).map_err(|_| "Non-UTF-8 file. Open it on GitHub.")?;
    let mut lines = Vec::new();
    let mut remaining = 4 * 1024 * 1024usize;
    for line in s.lines() {
        let line = clean(line);
        remaining = remaining
            .checked_sub(line.len())
            .ok_or("Expanded file exceeds 4 MiB")?;
        if line.len() > 64 * 1024 {
            return Err("Line exceeds 64 KiB · o GitHub".into());
        }
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new())
    }
    Ok(Data::Blob(name, lines))
}
/// Read only the selected public repository. All route segments other than the
/// validated slug are constants, parsed numbers or checked Git object IDs.
pub fn run(project: &Project, job: Job, cancelled: &AtomicBool) -> R<Data> {
    let repo = project.repository().ok_or("Expected repository root")?;
    bounded_download(|| {
        let result = fetch(job.clone(), |path| {
            if cancelled.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let url = Url::parse(&format!("https://api.github.com/repos/{repo}/{path}"))
                .map_err(|_| "Invalid repository")?;
            let body = Page::fetch_bounded(&url, "application/json", 8 * 1024 * 1024)?;
            serde_json::from_str(&body).map_err(|_| "Invalid GitHub response".into())
        });
        match result {
            Err(e)
                if matches!(job, Job::Index | Job::List(1..=3))
                    && matches!(
                        e.as_str(),
                        crate::reader::transport::PAUSED
                            | crate::reader::FAILED
                            | "Page too large"
                            | "Tree truncated · V opens the HTML explorer"
                    ) =>
            {
                web::browse(repo, job, cancelled)
            }
            other => other,
        }
    })
}

fn fetch(job: Job, mut api: impl FnMut(&str) -> R<V>) -> R<Data> {
    match job {
        Job::Index => {
            let history = api("commits?per_page=50")?;
            let list = commits(&history)?;
            let rev = list.first().ok_or("Empty repository")?.id.clone();
            let tree_id = sha(&history[0]["commit"]["tree"]["sha"])?;
            let tree = api(&format!("git/trees/{tree_id}?recursive=1"))?;
            if tree["truncated"] != false {
                return Err("Tree truncated · V opens the HTML explorer".into());
            }
            let mut paths = vec![];
            for f in array(&tree["tree"])? {
                if f["type"] == "blob" {
                    let path = val(&f["path"]);
                    if web::valid(&path) && path == f["path"].as_str().unwrap_or("") {
                        paths.push((path, sha(&f["sha"])?))
                    }
                }
            }
            paths.sort();
            Ok(Data::Index(rev, paths, list))
        }
        Job::List(3) => Ok(Data::List(3, commits(&api("commits?per_page=50")?)?)),
        Job::List(t @ (1 | 2)) => {
            let mut list = vec![];
            let endpoint = if t == 1 { "pulls" } else { "issues" };
            let limit = if t == 1 { 50 } else { 100 };
            for page in 1..=3 {
                let data = api(&format!(
                    "{endpoint}?state=all&sort=created&direction=desc&per_page={limit}&page={page}"
                ))?;
                let rows = array(&data)?;
                for v in rows {
                    if t == 2 && v.get("pull_request").is_some() {
                        continue;
                    }
                    let mut meta =
                        format!("@{} · {}", val(&v["user"]["login"]), val(&v["created_at"]));
                    if t == 1 {
                        meta +=
                            &format!("\n{} → {}", val(&v["head"]["ref"]), val(&v["base"]["ref"]))
                    }
                    for l in array(&v["labels"])? {
                        meta += &format!("  · {}", val(&l["name"]))
                    }
                    list.push(Item {
                        id: v["number"].as_u64().ok_or("Missing number")?.to_string(),
                        title: val(&v["title"]),
                        meta,
                        body: val(&v["body"]),
                        head: val(&v["head"]["sha"]),
                        state: if v["merged_at"].is_string() {
                            "MERGED".into()
                        } else if v["draft"] == true && v["state"] == "open" {
                            "DRAFT".into()
                        } else {
                            val(&v["state"]).to_uppercase()
                        },
                    });
                    if list.len() == 50 {
                        break;
                    }
                }
                if list.len() == 50 || rows.len() < limit {
                    break;
                }
            }
            Ok(Data::List(t, list))
        }
        Job::List(_) => Err("Unknown list".into()),
        Job::Blob(name, id) => {
            let id = sha(&V::String(id))?;
            let obj = api(&format!("git/blobs/{id}"))?;
            if obj["size"].as_u64().unwrap_or(0) > 4 * 1024 * 1024 {
                return Err("File exceeds 4 MiB. Open it on GitHub.".into());
            }
            let bytes = STANDARD
                .decode(
                    obj["content"]
                        .as_str()
                        .ok_or("No blob content")?
                        .replace(['\r', '\n'], ""),
                )
                .map_err(|_| "Invalid GitHub blob encoding")?;
            document(name, bytes)
        }
        Job::Diff(t, item) => {
            match t {
                1 if item
                    .id
                    .parse::<u64>()
                    .is_ok_and(|n| n.to_string() == item.id) => {}
                3 => {
                    sha(&V::String(item.id.clone()))?;
                }
                _ => return Err("Invalid comparison".into()),
            }
            let mut files = vec![];
            let mut remaining = 8 * 1024 * 1024usize;
            let mut seen = std::collections::HashSet::new();
            let check = |api: &mut dyn FnMut(&str) -> R<V>| -> R<(String, String, u64)> {
                let p = api(&format!("pulls/{}", item.id))?;
                let head = sha(&p["head"]["sha"])?;
                if head != item.head {
                    return Err("PR changed. Refresh Pull requests with R.".into());
                }
                Ok((
                    head,
                    sha(&p["base"]["sha"])?,
                    p["changed_files"].as_u64().ok_or("Missing file count")?,
                ))
            };
            let before = if t == 1 { Some(check(&mut api)?) } else { None };
            for page in 1..=30 {
                let path = if t == 1 {
                    format!("pulls/{}/files", item.id)
                } else {
                    format!("commits/{}", item.id)
                };
                let obj = api(&format!("{path}?per_page=100&page={page}"))?;
                let rows = array(if t == 1 { &obj } else { &obj["files"] })?;
                for f in rows {
                    let name = val(&f["filename"]);
                    if name.is_empty() || !seen.insert(name.clone()) || seen.len() > 3000 {
                        return Err("Incomplete comparison · o GitHub".into());
                    }
                    let patch = val(&f["patch"]);
                    remaining = remaining
                        .checked_sub(patch.len())
                        .ok_or("Comparison exceeds 8 MiB · o GitHub")?;
                    if patch.lines().count() > 100_000 {
                        return Err("Too many patch lines · o GitHub".into());
                    }
                    files.push(File {
                        name,
                        patch,
                        add: f["additions"].as_u64().unwrap_or(0),
                        del: f["deletions"].as_u64().unwrap_or(0),
                        status: val(&f["status"]),
                    })
                }
                if rows.len() < 100 {
                    break;
                }
                if page == 30 {
                    return Err("GitHub file limit reached. Review on GitHub.".into());
                }
            }
            if let Some(b) = before {
                if b != check(&mut api)? || b.2 != files.len() as u64 {
                    return Err("Incomplete or changed comparison. Refresh PRs with R.".into());
                }
            }
            Ok(Data::Diff(t, item, files))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn index_pins_tree_and_rejects_incomplete_results() {
        let rev = "a".repeat(40);
        let tree = "b".repeat(40);
        let blob = "c".repeat(40);
        for truncated in [false, true] {
            let result = fetch(Job::Index, |path| {
                if path == "commits?per_page=50" {
                    return Ok(
                        json!([{"sha":rev,"commit":{"tree":{"sha":tree},"message":"Title\nMore"}}]),
                    );
                }
                assert_eq!(path, format!("git/trees/{tree}?recursive=1"));
                Ok(json!({"truncated":truncated,"tree":[
                    {"type":"blob","path":"src/main.rs","sha":blob},
                    {"type":"blob","path":"src/../etc","sha":blob},
                    {"type":"blob","path":"bad\u{1b}","sha":blob},
                    {"type":"tree","path":"src","sha":tree}
                ]}))
            });
            if truncated {
                assert!(result.is_err());
                continue;
            }
            let Data::Index(commit, files, history) = result.unwrap() else {
                panic!()
            };
            assert_eq!(commit, rev);
            assert_eq!(files, [("src/main.rs".to_owned(), blob.clone())]);
            assert_eq!(history[0].body, "More");
        }
    }

    #[test]
    fn only_typed_routes_are_requested_and_blobs_are_inert() {
        for job in [
            Job::Blob("file".into(), "../".into()),
            Job::Diff(
                1,
                Item {
                    id: "2?x".into(),
                    ..Default::default()
                },
            ),
            Job::List(5),
        ] {
            assert!(fetch(job, |_| panic!("invalid route reached transport")).is_err());
        }
        let blob = |text: &[u8]| {
            fetch(Job::Blob("a".into(), "b".repeat(40)), |_| {
                Ok(json!({"content":STANDARD.encode(text)}))
            })
        };
        assert!(blob(b"binary\0").is_err());
        assert!(blob(&[0xff]).is_err());
        let Data::Blob(_, lines) = blob("a\tb\x1b[2J\u{202e}\n\nc".as_bytes()).unwrap() else {
            panic!()
        };
        assert_eq!(lines, ["a    b[2J", "", "c"]);
        let project = "OpenCoven/coven".parse().unwrap();
        assert!(media_blob(&project, "../other", &AtomicBool::new(false)).is_err());
        assert!(
            media_blob(&project, &"a".repeat(40), &AtomicBool::new(true))
                .unwrap_err()
                .contains("Cancelled")
        );
        assert!(run(&project, Job::Index, &AtomicBool::new(true))
            .unwrap_err()
            .contains("Cancelled"));
    }

    #[test]
    fn issue_list_excludes_pull_requests() {
        let Data::List(_, items) = fetch(Job::List(2), |path| {
            assert!(path.starts_with("issues?"));
            Ok(json!([{"pull_request":{}},{"number":9,"title":"A","labels":[], "state":"open"}]))
        })
        .unwrap() else {
            panic!()
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "9");
    }

    #[test]
    fn comparisons_verify_base_head_and_count_after_paging() {
        let item = Item {
            id: "7".into(),
            head: "a".repeat(40),
            ..Default::default()
        };
        for variant in ["valid", "head", "base", "count", "duplicate"] {
            let mut after = false;
            let result = fetch(Job::Diff(1, item.clone()), |path| {
                if path == "pulls/7" {
                    let head = if after && variant == "head" { "c" } else { "a" };
                    let base = if after && variant == "base" { "c" } else { "b" };
                    return Ok(
                        json!({"head":{"sha":head.repeat(40)},"base":{"sha":base.repeat(40)},"changed_files":if variant=="count" {2}else {1}}),
                    );
                }
                assert_eq!(path, "pulls/7/files?per_page=100&page=1");
                after = true;
                let file = json!({"filename":"a.rs","patch":"@@ -1 +1 @@\n-a\n+b"});
                Ok(if variant == "duplicate" {
                    json!([file, file])
                } else {
                    json!([file])
                })
            });
            assert_eq!(result.is_ok(), variant == "valid");
        }
    }
}
