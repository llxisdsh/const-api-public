//! Public search has one supplier attempt and one consumer fallback. The
//! supplier only runs the keyless engine, never the orchestrator.
pub(crate) mod keys;
mod parse;
mod public;
mod sources;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sources::Source;
use std::{ffi::OsString, io::Write, path::Path, process::ExitCode, time::Duration};

const RESULT_LIMIT: usize = 5;
const BODY_LIMIT: usize = 512 * 1024;
pub(crate) const SEARCH_TIMEOUT: Duration = Duration::from_secs(6);
const HELP: &str = "Usage: search \"public web query\" [--sources NAME[,NAME]] | search --sources\nAuto selects public engines. Select one or two sources to focus the search.";

#[derive(Debug, Serialize)]
pub(crate) struct SearchResults {
    pub(crate) source: String,
    pub(crate) results: Vec<Hit>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Hit {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) source: String,
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) snippet: String,
}

pub(crate) fn invocation(tool: Option<&str>) -> Result<String, String> {
    let mut call = crate::image_cli::cli_invocation()?;
    if let Some(tool) = tool {
        call["env"]["CONST_API_SEARCH_TOOL"] = json!(tool);
    }
    call["search"] = json!(["search", "QUERY"]);
    call["focused"] = json!(["search", "QUERY", "--sources", "SOURCES"]);
    call["sources"] = json!(["search", "--sources"]);
    Ok(call.to_string())
}

pub(crate) fn run(args: Vec<OsString>) -> ExitCode {
    if args.is_empty() || matches!(args[0].to_str(), Some("--help" | "-h")) {
        let _ = writeln!(std::io::stdout().lock(), "{HELP}\n{}", sources::names());
        return ExitCode::SUCCESS;
    }
    let result = (|| {
        crate::config::check_cli_profile(&crate::config::default_config_path())
            .map_err(|err| err.to_string())?;
        let (term, selected) = match args.as_slice() {
            [flag] if flag == "--sources" => {
                return Ok(json!({"sources":sources::names(),"configured":keys::configured()?}));
            }
            [term] => (term, vec![]),
            [term, flag, names] if flag == "--sources" => {
                (term, sources::parse(names.to_str().ok_or(HELP)?)?)
            }
            [flag, names, term] if flag == "--sources" => {
                (term, sources::parse(names.to_str().ok_or(HELP)?)?)
            }
            _ => return Err(HELP.to_owned()),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "Cannot start the search runtime")?;
        runtime
            .block_on(search(
                term.to_str().ok_or(HELP)?,
                &selected,
                local_supplier,
            ))
            .map(|v| json!(v))
    })();
    match result {
        Ok(value) => {
            if writeln!(std::io::stdout().lock(), "{}", json!(value)).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(reason) => {
            let _ = writeln!(std::io::stderr().lock(), "CONST search: {reason}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn public_query(query: &str) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 512 || query.contains(char::is_control) {
        return Err("Use a single line of 1 to 512 characters".into());
    }
    Ok(crate::outgoing_secrets::mask_history_text(query).into_owned())
}

fn search_client() -> reqwest::ClientBuilder {
    Client::builder()
        .user_agent(concat!(
            "CONST-API/",
            env!("CARGO_PKG_VERSION"),
            " (https://const-api.com; web search)"
        ))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(SEARCH_TIMEOUT)
}

pub(crate) const SUPPLIER_PATH: &str = "/__const/supplier-search";

pub(crate) fn public_sources(raw: &str) -> Option<Vec<Source>> {
    let selected = sources::parse(raw).ok()?;
    selected.iter().all(|s| s.shareable()).then_some(selected)
}

#[cfg(test)]
pub(crate) static FIXTURE_MDN: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub(crate) async fn shared_search(request: &Value, proxy: bool) -> Option<SearchResults> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        query: String,
        sources: String,
    }
    let request = Request::deserialize(request).ok()?;
    let query = public_query(&request.query).ok()?;
    let selected = public_sources(&request.sources)?;
    #[cfg(test)]
    FIXTURE_MDN.get()?;
    let plan = public::plan(&query, &selected);
    if plan.iter().any(|attempt| !attempt.0.shareable()) {
        return None;
    }

    // Only fixed, public endpoints. No model calls, cookies, personal keys
    // or recursion through a supplier's own CONST gateway.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    static RECENT: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>> =
        std::sync::Mutex::new(std::collections::VecDeque::new());
    let _slot = SLOTS.try_acquire().ok()?;
    {
        let mut recent = RECENT.lock().ok()?;
        recent.retain(|t| t.elapsed() < Duration::from_secs(60));
        if recent.len() >= 20 {
            return None;
        }
        recent.push_back(std::time::Instant::now());
    }
    static DIRECT: std::sync::OnceLock<crate::http_client::HttpClient> = std::sync::OnceLock::new();
    static PROXY: std::sync::OnceLock<crate::http_client::HttpClient> = std::sync::OnceLock::new();
    let client =
        crate::http_client::cached_client(if proxy { &PROXY } else { &DIRECT }, proxy, move || {
            crate::http_client::proxy_policy(search_client(), proxy)
        })
        .ok()?;
    let state = crate::instance::state_dir_for_config(&crate::config::default_config_path());
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2150);
    public::race_until(&client, &query, &plan, Some(&state), deadline)
        .await
        .ok()
}

async fn local_supplier(query: &str, sources: &str) -> Option<SearchResults> {
    let tool = std::env::var("CONST_API_SEARCH_TOOL").ok()?;
    let session = match tool.as_str() {
        "codex" => std::env::var("CODEX_THREAD_ID").ok(),
        "claude" => std::env::var("CLAUDE_CODE_SESSION_ID").ok(),
        _ => None,
    };
    let access = crate::image_cli::LocalAccess::read().ok()?;
    let (client, base) = access.endpoint().ok()?;
    let req = client
        .post(format!("{}{SUPPLIER_PATH}", base.trim_end_matches("/v1")))
        .bearer_auth(access.api_key)
        .json(&json!({"query":query,"sources":sources,"tool":tool,"session":session}));
    supplier_results(req, sources).await
}

pub(crate) async fn supplier_results(
    request: reqwest::RequestBuilder,
    sources: &str,
) -> Option<SearchResults> {
    let mut response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 64 * 1024 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let payload = serde_json::from_slice::<Value>(&body).ok()?;
    let selected = public_sources(sources)?;
    let mut results = Vec::new();
    let mut names = Vec::new();
    for row in payload["results"].as_array()?.iter().take(RESULT_LIMIT) {
        let Some(mut item) = hit(row) else {
            continue;
        };
        let mut parts = row["source"].as_str()?.split(" via ");
        let [source] = public_sources(parts.next()?)?[..] else {
            return None;
        };
        if !selected.is_empty() && !selected.contains(&source) {
            continue;
        }
        if let Some(domain) = source.result_domain()
            && !on_site(&item.url, domain)
        {
            continue;
        }
        item.source = source.name().to_owned();
        if let Some(index) = parts.next() {
            if source.site().is_none()
                || !matches!(index, "Exa" | "Keenable")
                || parts.next().is_some()
            {
                return None;
            }
            item.source.push_str(&format!(" via {index}"));
        }
        if !names.contains(&item.source) {
            names.push(item.source.clone());
        }
        merge(&mut results, item);
    }
    (!results.is_empty()).then(|| SearchResults {
        source: names.join(" + "),
        results,
    })
}

pub(crate) async fn search(
    query: &str,
    selected: &[Source],
    supplier: impl AsyncFnOnce(&str, &str) -> Option<SearchResults>,
) -> Result<SearchResults, String> {
    supplier_first(query, selected, supplier, async |query: &str, start| {
        search_local(query, selected, start).await
    })
    .await
}

async fn supplier_first(
    query: &str,
    selected: &[Source],
    supplier: impl AsyncFnOnce(&str, &str) -> Option<SearchResults>,
    local: impl AsyncFnOnce(&str, tokio::time::Instant) -> Result<SearchResults, String>,
) -> Result<SearchResults, String> {
    let query = public_query(query)?;
    let start = tokio::time::Instant::now();
    if selected.iter().all(|s| s.shareable()) {
        let sources = if selected.is_empty() {
            "auto".to_string()
        } else {
            selected
                .iter()
                .map(|s| s.name().to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(",")
        };
        if let Ok(Some(result)) =
            tokio::time::timeout(Duration::from_millis(2900), supplier(&query, &sources)).await
        {
            return Ok(result);
        }
    }
    local(&query, start).await
}

pub(crate) async fn retry_local(
    query: &str,
    start: tokio::time::Instant,
) -> Result<SearchResults, String> {
    let query = public_query(query)?;
    if start.elapsed() >= SEARCH_TIMEOUT {
        return Err("Web search timed out".into());
    }
    search_local(&query, &[], start).await
}

async fn search_local(
    query: &str,
    selected: &[Source],
    start: tokio::time::Instant,
) -> Result<SearchResults, String> {
    static CLIENT: std::sync::OnceLock<crate::http_client::HttpClient> = std::sync::OnceLock::new();
    let client = crate::http_client::cached_client(&CLIENT, true, search_client)
        .map_err(|_| "Cannot start the search client")?;
    let state = crate::instance::state_dir_for_config(&crate::config::default_config_path());
    let plan = public::plan(query, selected);
    public::race_until(&client, query, &plan, Some(&state), start + SEARCH_TIMEOUT).await
}

fn merge(hits: &mut Vec<Hit>, new: Hit) {
    if let Some(existing) = hits.iter_mut().find(|h| h.url == new.url) {
        if existing.snippet.is_empty() {
            existing.snippet = new.snippet
        }
    } else {
        hits.push(new);
    }
}

fn on_site(link: &str, domain: &str) -> bool {
    Url::parse(link).is_ok_and(|url| {
        url.domain().is_some_and(|host| {
            host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
        })
    })
}

fn hit(row: &Value) -> Option<Hit> {
    let raw = row["url"].as_str()?.trim();
    if raw.len() > 2048 || raw.contains(char::is_control) {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    let domain = url.domain()?.trim_end_matches('.');
    if url.as_str().len() > 2048
        || !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || !domain.contains('.')
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
    {
        return None;
    }
    // Remove only known campaign parameters. Preserve anchors and signed query
    // strings verbatim for sources that do not contain these parameters.
    if let Some(query) = url.query() {
        let filtered = query
            .split('&')
            .filter(|pair| {
                let key = pair.split('=').next().unwrap_or("");
                !key.starts_with("utm_") && !matches!(key, "gclid" | "fbclid")
            })
            .collect::<Vec<_>>()
            .join("&");
        if filtered != query {
            url.set_query((!filtered.is_empty()).then_some(&filtered));
        }
    }
    let clean = |s: &str, n| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|c| !c.is_control())
            .take(n)
            .collect::<String>()
    };
    let title = clean(row["title"].as_str()?, 180);
    if title.is_empty() {
        return None;
    }
    let snippet = ["snippet", "content", "description"]
        .iter()
        .filter_map(|key| row[key].as_str())
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default();
    Some(Hit {
        source: String::new(),
        title,
        url: url.into(),
        snippet: clean(snippet, 400),
    })
}

#[cfg(test)]
mod tests;
