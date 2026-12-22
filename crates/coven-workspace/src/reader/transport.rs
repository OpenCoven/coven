//! Anonymous, connection-pooled reads. Search and repository REST quotas are independent.
use super::{Result, Url, FAILED};
use reqwest::{
    blocking::{Client, Response},
    header::HeaderMap,
    redirect,
};
use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(super) const PAUSED: &str = "API paused · o GitHub · R retry later";
static CORE: Mutex<Option<Instant>> = Mutex::new(None);
static SEARCH: Mutex<Option<Instant>> = Mutex::new(None);

fn budget(url: &Url) -> Option<&'static Mutex<Option<Instant>>> {
    (url.host_str() == Some("api.github.com")).then_some(if url.path().starts_with("/search/") {
        &SEARCH
    } else {
        &CORE
    })
}

fn delay(status: u16, headers: &HeaderMap, now: u64) -> Option<Duration> {
    let number = |key: &str| headers.get(key)?.to_str().ok()?.parse::<u64>().ok();
    let exhausted = number("x-ratelimit-remaining") == Some(0);
    let retry = number("retry-after");
    if !exhausted && status != 429 && !(status == 403 && retry.is_some()) {
        return None;
    }
    let reset = if exhausted {
        number("x-ratelimit-reset").map(|until| until.saturating_sub(now))
    } else {
        None
    };
    Some(Duration::from_secs(retry.max(reset).unwrap_or(60).max(1)))
}

pub(super) fn get(url: &Url, accept: &str) -> Result<Response> {
    let limit = budget(url);
    if let Some(limit) = limit {
        if limit
            .lock()
            .map_err(|_| FAILED)?
            .is_some_and(|t| t > Instant::now())
        {
            return Err(PAUSED);
        }
    }
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if CLIENT.get().is_none() {
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .referer(false)
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|_| FAILED)?;
        let _ = CLIENT.set(client);
    }
    let response = CLIENT
        .get()
        .ok_or(FAILED)?
        .get(url.clone())
        .header("Accept", accept)
        .header("User-Agent", "Coven-Workspace")
        .send()
        .map_err(|_| FAILED)?;
    if response.status().is_redirection() {
        return Err("Redirect refused");
    }
    if let Some(limit) = limit {
        let status = response.status().as_u16();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // A successful last response is still usable. Pause subsequent requests only.
        if let Some(wait) = delay(status, response.headers(), now) {
            let mut deadline = limit.lock().map_err(|_| FAILED)?;
            *deadline = (*deadline).max(Instant::now().checked_add(wait));
            if matches!(status, 403 | 429) {
                return Err(PAUSED);
            }
        }
        match status {
            403 => return Err("Public API request refused · o GitHub"),
            404 => return Err("Public repository or revision not found"),
            _ => {}
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_observes_both_deadlines_and_isolates_search() {
        let mut h = HeaderMap::new();
        assert_eq!(delay(403, &h, 10), None);
        assert_eq!(delay(429, &h, 10), Some(Duration::from_secs(60)));
        h.insert("x-ratelimit-remaining", "0".parse().unwrap());
        h.insert("x-ratelimit-reset", "75".parse().unwrap());
        assert_eq!(delay(200, &h, 10), Some(Duration::from_secs(65)));
        h.insert("retry-after", "80".parse().unwrap());
        assert_eq!(delay(403, &h, 10), Some(Duration::from_secs(80)));
        let which = |path: &str| budget(&Url::parse(path).unwrap());
        assert!(!std::ptr::eq(
            which("https://api.github.com/repos/o/r").unwrap(),
            which("https://api.github.com/search/repositories").unwrap()
        ));
        assert!(which("https://github.com/o/r").is_none());
    }
}

#[cfg(test)]
#[test]
#[ignore = "live public GitHub, run alone"]
fn read_public_repository_during_rest_cooldown() {
    use super::github::review::{file, run, Data, Job};
    use std::sync::atomic::AtomicBool;
    *CORE.lock().unwrap() = Some(Instant::now() + Duration::from_secs(180));
    let project = "OpenCoven/coven".parse().unwrap();
    let flag = AtomicBool::new(false);
    let Data::Index(rev, paths, history) = run(&project, Job::Index, &flag).unwrap() else {
        panic!()
    };
    println!(
        "{} files at {} · {} commits",
        paths.len(),
        rev,
        history.len()
    );
    assert!(!history.is_empty());
    let (name, id) = paths.iter().find(|(name, _)| name == "README.md").unwrap();
    assert!(id.is_empty());
    for _ in 0..2 {
        let start = Instant::now();
        let Data::Blob(_, lines) = file(&project, &rev, name.clone(), id, &flag).unwrap() else {
            panic!()
        };
        assert!(!lines.is_empty());
        println!("{} lines in {:?}", lines.len(), start.elapsed());
    }
    for tab in [1, 2] {
        let Data::List(_, items) = run(&project, Job::List(tab), &flag).unwrap() else {
            panic!()
        };
        println!("tab {} · {} summaries", tab, items.len());
    }
    assert_eq!(
        run(&project, Job::Diff(3, history[0].clone()), &flag).unwrap_err(),
        PAUSED
    );
    *CORE.lock().unwrap() = None;
}
