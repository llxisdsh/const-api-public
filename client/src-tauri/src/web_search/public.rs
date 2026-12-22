use super::*;
use futures_util::{StreamExt, stream::FuturesUnordered};
use reqwest::RequestBuilder;
use sources::Source::*;
use tokio::time::{Instant, sleep_until};

const COOLDOWN: i64 = 90;

fn limited(path: &Path) -> bool {
    use std::io::Read;
    let mut raw = String::new();
    if let Ok(file) = std::fs::File::open(path)
        && file.take(24).read_to_string(&mut raw).is_ok()
        && let Ok(until) = raw.parse::<i64>()
    {
        return (1..=3600).contains(&until.saturating_sub(crate::supplier::now_unix()));
    }
    false
}

// Only throttle deadlines survive a process. Never store queries or responses.
fn cool_down(path: &Path, seconds: i64) -> std::io::Result<()> {
    let dir = path.parent().expect("search state directory");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    write!(
        file,
        "{}",
        crate::supplier::now_unix() + seconds.clamp(1, 3600)
    )?;
    file.persist(path)?;
    Ok(())
}

async fn direct(
    client: &Client,
    source: Source,
    url: &str,
    query: &str,
    state: Option<&Path>,
) -> Result<Vec<Hit>, String> {
    let path = state.map(|dir| dir.join(format!("search-{}.until", source.name())));
    // arXiv requires one connection and at least three seconds between requests.
    let _lease = if source == Arxiv
        && let Some(dir) = state
    {
        std::fs::create_dir_all(dir).map_err(|_| "cannot create search state")?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("search-arxiv.lock"))
            .map_err(|_| "cannot open search state")?;
        file.try_lock().map_err(|_| "busy")?;
        Some(file)
    } else {
        None
    };
    if path.as_deref().is_some_and(limited) {
        return Err("rate limited".into());
    }
    if source == Arxiv
        && let Some(path) = &path
    {
        cool_down(path, 4).map_err(|_| "cannot save search state")?;
    }
    let request = source.request(client, url, query)?;
    let outcome = fetch(request, source, path.as_deref()).await;
    if matches!(
        outcome.as_deref().err().map(String::as_str),
        Some("HTTP 429" | "rate limited")
    ) && let Some(path) = &path
        && !limited(path)
    {
        let _ = cool_down(path, COOLDOWN);
    }
    outcome
}

// Community APIs sometimes interleave recommendations. Drop off-topic cards
// before applying the result limit and falling back to a site-scoped index.
pub(super) fn within(hits: Vec<Hit>, domain: &str, query: &str) -> Result<Vec<Hit>, String> {
    let lower = query.to_lowercase();
    let terms: Vec<_> = lower
        .split_whitespace()
        .map(|t| t.trim_matches(['"', '\'', '，', '。', ',', '?', '？']))
        .filter(|s| {
            !s.is_empty()
                && !matches!(
                    *s,
                    "the"
                        | "of"
                        | "and"
                        | "a"
                        | "is"
                        | "in"
                        | "on"
                        | "for"
                        | "to"
                        | "how"
                        | "csdn"
                        | "juejin"
                        | "zhihu"
                        | "linuxdo"
                        | "linux.do"
                        | "知乎"
                        | "掘金"
                )
        })
        .collect();
    let mut matches = Vec::new();
    for item in hits {
        if !on_site(&item.url, domain) {
            continue;
        }
        let title = item.title.to_lowercase();
        let snippet = item.snippet.to_lowercase();
        let mut score = 0;
        for &term in &terms {
            if title.contains(term) {
                score += 3;
            } else if snippet.contains(term) {
                score += 1;
            } else if term
                .chars()
                .all(|ch| ('\u{3400}'..='\u{9fff}').contains(&ch))
            {
                // A Chinese query may be written as a sentence without spaces.
                let mut chars = term.char_indices().peekable();
                while let Some((start, _)) = chars.next() {
                    let Some(&(next, ch)) = chars.peek() else {
                        break;
                    };
                    let pair = &term[start..next + ch.len_utf8()];
                    if !matches!(pair, "掘金" | "知乎")
                        && (title.contains(pair) || snippet.contains(pair))
                    {
                        score += 1;
                        break;
                    }
                }
            }
        }
        if terms.is_empty() || score > 0 {
            matches.push((score, item));
        }
    }
    matches.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
    parse::usable(
        matches
            .into_iter()
            .map(|(_, item)| item)
            .take(RESULT_LIMIT)
            .collect(),
    )
}

async fn provider(
    client: &Client,
    source: Source,
    url: &str,
    query: &str,
    state: Option<&Path>,
) -> Result<Vec<Hit>, String> {
    let Some(site) = source.site() else {
        return direct(client, source, url, query, state).await;
    };
    if matches!(source, Csdn | Juejin)
        && let Ok(hits) = direct(client, source, url, query, state).await
        && let Ok(hits) = within(hits, site, query)
    {
        return Ok(hits);
    }
    // Site searches may use an index, but never deliver links outside the chosen site.
    let scoped = format!("site:{site} {query}");
    let mut reason = String::new();
    for engine in [Exa, Keenable] {
        match direct(client, engine, engine.endpoint(query), &scoped, state)
            .await
            .and_then(|h| within(h, site, query))
        {
            Ok(mut hits) => {
                for hit in &mut hits {
                    hit.source = format!("{} via {}", source.name(), engine.name());
                }
                return Ok(hits);
            }
            Err(e) => reason = e,
        }
    }
    Err(reason)
}

#[derive(Clone, Copy)]
pub(super) struct Attempt<'a>(pub Source, pub &'a str, pub u64);

pub(super) fn plan(query: &str, selected: &[Source]) -> Vec<Attempt<'static>> {
    // Keep both sides of the transport fixture on loopback, including automatic fallbacks.
    #[cfg(test)]
    if let Some(url) = FIXTURE_MDN.get() {
        return if selected.is_empty() || selected == [Mdn] {
            vec![Attempt(Mdn, url, 0)]
        } else {
            Vec::new()
        };
    }
    let mut plan = Vec::new();
    let mut add = |s: Source, ms| {
        plan.push(Attempt(s, s.endpoint(query), ms));
    };
    if !selected.is_empty() {
        for &s in selected {
            add(s, 0);
        }
    } else {
        let specialist = sources::specialist(query);
        if let Some(s) = specialist {
            add(s, 0);
        }
        // Community searches already have their own domain-restricted fallback.
        if !matches!(specialist, Some(LinuxDo | Zhihu | Csdn | Juejin)) {
            add(Exa, 0);
            if sources::chinese(query) {
                // Give Chinese queries a domestic route even when overseas DNS stalls.
                add(Sogou, 0);
                add(Keenable, 350);
                add(Baidu, 700);
                if specialist.is_none() {
                    add(Bing, 1400);
                }
            } else {
                add(Keenable, 350);
                add(Mwmbl, 1400);
                add(Bing, 2100);
            }
        }
    }
    plan
}

// Reciprocal ranks let independent agreement lift a page. Keep the best snippet,
// use source order for ties and give each selected engine room in the top five.
fn ranked(mut batches: Vec<(usize, Source, Vec<Hit>)>) -> SearchResults {
    batches.sort_by_key(|b| b.0);
    let mut ranked: Vec<(f64, Hit)> = Vec::new();
    for (_, source, batch) in batches {
        for (index, mut item) in batch.into_iter().enumerate() {
            if item.source.is_empty() {
                item.source = source.name().to_owned();
            }
            let score = 1.0 / (10 + index) as f64;
            if let Some((weight, prior)) = ranked.iter_mut().find(|(_, hit)| hit.url == item.url) {
                *weight += score;
                if prior.snippet.len() < item.snippet.len() {
                    prior.snippet = item.snippet;
                }
            } else {
                ranked.push((score, item));
            }
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let results: Vec<_> = ranked
        .into_iter()
        .map(|(_, item)| item)
        .take(RESULT_LIMIT)
        .collect();
    let mut names = Vec::new();
    for item in &results {
        if !names.contains(&item.source.as_str()) {
            names.push(item.source.as_str());
        }
    }
    SearchResults {
        source: names.join(" + "),
        results,
    }
}

#[cfg(test)]
pub(super) async fn race(
    client: &Client,
    query: &str,
    plan: &[Attempt<'_>],
    state: Option<&Path>,
) -> Result<SearchResults, String> {
    race_until(
        client,
        query,
        plan,
        state,
        Instant::now() + Duration::from_secs(6),
    )
    .await
}

pub(super) async fn race_until(
    client: &Client,
    query: &str,
    plan: &[Attempt<'_>],
    state: Option<&Path>,
    mut deadline: Instant,
) -> Result<SearchResults, String> {
    let start = Instant::now();
    let mut pending = FuturesUnordered::new();
    let mut next = 0;
    let mut failures = Vec::new();
    let mut batches = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        while let Some(&Attempt(source, url, ms)) = plan.get(next) {
            if !pending.is_empty() && now < start + Duration::from_millis(ms) {
                break;
            }
            if !batches.is_empty() && ms != 0 && !pending.is_empty() {
                break;
            }
            let index = next;
            pending.push(async move {
                (
                    index,
                    source,
                    provider(client, source, url, query, state).await,
                )
            });
            next += 1;
        }
        if pending.is_empty() {
            break;
        }
        let wake = if batches.is_empty() {
            plan.get(next).map_or(deadline, |a| {
                deadline.min(start + Duration::from_millis(a.2))
            })
        } else {
            deadline
        };
        let (index, source, outcome) = tokio::select! {
            Some(item)=pending.next()=>item,
            _=sleep_until(wake)=>continue,
        };
        match outcome {
            Ok(hits) => {
                let rich = hits.iter().filter(|h| !h.snippet.is_empty()).count() >= 3;
                batches.push((index, source, hits));
                if rich && pending.is_empty() || batches.len() >= 2 {
                    break;
                }
                let grace = if plan.len() == 2 && plan[1].2 == 0 {
                    850
                } else if rich {
                    135
                } else {
                    350
                };
                deadline = deadline.min(Instant::now() + Duration::from_millis(grace));
            }
            Err(reason) => failures.push(format!("{} ({reason})", source.name())),
        }
    }
    if batches.is_empty() {
        if !pending.is_empty() {
            failures.push("search timed out".into());
        }
        return Err(failures.join(", "));
    }
    Ok(ranked(batches))
}

fn network_error(error: reqwest::Error) -> String {
    // reqwest error messages may include the complete query URL.
    if error.is_timeout() {
        "timeout"
    } else {
        "network error"
    }
    .into()
}

pub(super) async fn fetch(
    request: RequestBuilder,
    source: Source,
    path: Option<&Path>,
) -> Result<Vec<Hit>, String> {
    let mut response = request.send().await.map_err(network_error)?;
    let exa = source == Exa;
    let endpoint = response.url().clone();
    if response.status().as_u16() == 429
        && let Some(path) = path
        && let Some(seconds) = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.parse().ok())
    {
        let _ = cool_down(path, seconds);
    }
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let sse = exa
        && response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            });
    let mut body = Vec::new();
    let mut decoder = crate::protocol::stream::SseDecoder::default();
    let mut total = 0;
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        total += chunk.len();
        if total > BODY_LIMIT {
            return Err("response too large".into());
        }
        if sse {
            if let Some(value) = mcp_message(decoder.push(&chunk).map_err(|_| "invalid event")?) {
                return exa_hits(&value);
            }
        } else {
            body.extend_from_slice(&chunk);
        }
    }
    if sse {
        let value = mcp_message(decoder.finish().map_err(|_| "invalid event")?)
            .ok_or("missing search response")?;
        return exa_hits(&value);
    }
    if matches!(
        source,
        Bing | Baidu | DuckDuckGo | Sogou | Startpage | Arxiv
    ) {
        let text = std::str::from_utf8(&body).map_err(|_| "invalid encoding")?;
        return parse::markup(source, text);
    }
    let value: Value = serde_json::from_slice(&body).map_err(|_| "invalid response")?;
    if exa {
        return exa_hits(&value);
    }
    if source == StackOverflow
        && let Some(wait) = value["backoff"].as_i64()
        && let Some(path) = path
    {
        let _ = cool_down(path, wait);
    }
    parse::json_hits(source, &endpoint, &value)
}

fn mcp_message(frames: Vec<crate::protocol::stream::SseFrame>) -> Option<Value> {
    frames
        .into_iter()
        .filter_map(|frame| serde_json::from_str::<Value>(&frame.data).ok())
        .find(|msg| msg["id"] == 1)
}

fn exa_hits(value: &Value) -> Result<Vec<Hit>, String> {
    let result = &value["result"];
    if value["jsonrpc"] != "2.0" || value["id"] != 1 {
        return Err("invalid search response".into());
    }
    if !value["error"].is_null() || result["isError"] == true {
        let reason = value.to_string().to_ascii_lowercase();
        return Err(if reason.contains("rate limit")
            || reason.contains("rate_limit")
            || reason.contains("429")
        {
            "rate limited"
        } else {
            "search failed"
        }
        .into());
    }
    let mut hits = Vec::new();
    for block in result["content"].as_array().ok_or("missing results")? {
        if block["type"] != "text" {
            continue;
        }
        let Some(text) = block["text"].as_str() else {
            continue;
        };
        let lines: Vec<_> = text.lines().map(str::trim).collect();
        let mut i = 0;
        while i + 1 < lines.len() {
            let (Some(title), Some(url)) = (
                lines[i].strip_prefix("Title:"),
                lines[i + 1].strip_prefix("URL:"),
            ) else {
                i += 1;
                continue;
            };
            i += 2;
            let mut excerpt = Vec::new();
            while i < lines.len()
                && !(lines[i].starts_with("Title:")
                    && lines.get(i + 1).is_some_and(|s| s.starts_with("URL:")))
            {
                let line = lines[i];
                i += 1;
                if ["Published:", "Published Date:", "Author:"]
                    .iter()
                    .any(|s| line.starts_with(s))
                {
                    continue;
                }
                excerpt.push(
                    line.strip_prefix("Highlights:")
                        .or_else(|| line.strip_prefix("Text:"))
                        .unwrap_or(line),
                );
            }
            if let Some(hit) = hit(&json!({"title":title,"url":url,"snippet":excerpt.join(" ")})) {
                merge(&mut hits, hit);
                if hits.len() == RESULT_LIMIT {
                    return Ok(hits);
                }
            }
        }
    }
    if hits.is_empty() {
        return Err("no usable links".into());
    }
    Ok(hits)
}
