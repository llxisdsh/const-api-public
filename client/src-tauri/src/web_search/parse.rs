//! Translate bounded provider responses into the same small, untrusted result type.
use super::*;
use dom_query::Document;
use sources::Source::*;

fn plain(s: &str) -> String {
    if !s.contains(['<', '&']) {
        return s.to_owned();
    }
    let doc = Document::fragment(s);
    doc.select("script,style").remove();
    doc.root().text().to_string()
}

fn text(row: &Value, names: &[&str]) -> String {
    names
        .iter()
        .filter_map(|k| row[*k].as_str())
        .find(|s| !s.trim().is_empty())
        .map(plain)
        .unwrap_or_default()
}

fn result(title: &str, url: &str, snippet: &str) -> Option<Hit> {
    hit(&json!({"title":title,"url":url,"snippet":snippet}))
}

pub(super) fn json_hits(source: Source, endpoint: &Url, value: &Value) -> Result<Vec<Hit>, String> {
    let rows = match source {
        Wiby => value,
        Wikipedia => &value["query"]["search"],
        Wikidata => &value["search"],
        Mdn => &value["documents"],
        Github | GithubCode | StackOverflow => &value["items"],
        HackerNews => &value["hits"],
        Csdn => &value["result_vos"],
        Juejin | Jina => &value["data"],
        Firecrawl => &value["data"]["web"],
        Brave => &value["web"]["results"],
        Keenable | Mwmbl | Tavily => &value["results"],
        _ => return Err("invalid response format".into()),
    };
    let mut hits = Vec::new();
    for row in rows.as_array().ok_or("missing results")?.iter().take(32) {
        let item = match source {
            Wiby => result(
                &text(row, &["Title", "title"]),
                &text(row, &["URL", "url"]),
                &text(row, &["Snippet", "Description", "snippet"]),
            ),
            Wikipedia => {
                let title = row["title"].as_str().unwrap_or_default();
                let mut url = endpoint.clone();
                url.set_query(None);
                url.path_segments_mut()
                    .expect("wiki URL")
                    .clear()
                    .push("wiki")
                    .push(&title.replace(' ', "_"));
                result(title, url.as_str(), &text(row, &["snippet"]))
            }
            Wikidata => {
                let Some(id) = row["id"]
                    .as_str()
                    .filter(|s| s.starts_with('Q') && s[1..].parse::<u64>().is_ok())
                else {
                    continue;
                };
                result(
                    &text(row, &["label"]),
                    &format!("https://www.wikidata.org/wiki/{id}"),
                    &text(row, &["description"]),
                )
            }
            Mdn => {
                let Some(path) = row["mdn_url"]
                    .as_str()
                    .filter(|s| s.starts_with('/') && !s.starts_with("//"))
                else {
                    continue;
                };
                result(
                    &text(row, &["title"]),
                    &format!("https://developer.mozilla.org{path}"),
                    &text(row, &["summary"]),
                )
            }
            Github => result(
                &text(row, &["full_name"]),
                row["html_url"].as_str().unwrap_or_default(),
                &text(row, &["description"]),
            ),
            GithubCode => {
                if row["repository"]["private"] != false {
                    continue;
                }
                let name = text(&row["repository"], &["full_name"]);
                let path = text(row, &["path"]);
                result(
                    &format!("{name} · {path}"),
                    row["html_url"].as_str().unwrap_or_default(),
                    row["text_matches"][0]["fragment"]
                        .as_str()
                        .unwrap_or_default(),
                )
            }
            StackOverflow => result(
                &text(row, &["title"]),
                row["link"].as_str().unwrap_or_default(),
                &format!(
                    "{} answers · score {} · {}",
                    row["answer_count"].as_u64().unwrap_or(0),
                    row["score"].as_i64().unwrap_or(0),
                    row["tags"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ),
            HackerNews => {
                let Some(id) = row["objectID"].as_str().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                result(
                    &text(row, &["title"]),
                    &format!("https://news.ycombinator.com/item?id={id}"),
                    &format!(
                        "{} points · {} comments · {}",
                        row["points"].as_u64().unwrap_or(0),
                        row["num_comments"].as_u64().unwrap_or(0),
                        text(row, &["url", "story_text"])
                    ),
                )
            }
            Csdn => result(
                &text(row, &["title"]),
                &text(row, &["url_location", "url"]),
                &text(row, &["digest", "description"]),
            ),
            Juejin => {
                let article = &row["result_model"];
                let info = &article["article_info"];
                let Some(id) = article["article_id"]
                    .as_str()
                    .or_else(|| info["article_id"].as_str())
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                let mut title = text(info, &["title"]);
                if title.is_empty() {
                    title = text(row, &["title"]);
                }
                result(
                    &title,
                    &format!("https://juejin.cn/post/{id}"),
                    &text(info, &["brief_content"]),
                )
            }
            Brave | Firecrawl | Jina => result(
                &text(row, &["title"]),
                row["url"].as_str().unwrap_or_default(),
                &text(row, &["description", "content"]),
            ),
            _ => hit(row),
        };
        if let Some(item) = item {
            merge(&mut hits, item);
            if source.site().is_none() && hits.len() == RESULT_LIMIT {
                break;
            }
        }
    }
    usable(hits)
}

pub(super) fn usable(hits: Vec<Hit>) -> Result<Vec<Hit>, String> {
    if hits.is_empty() {
        Err("no usable links".into())
    } else {
        Ok(hits)
    }
}

fn result_url(source: Source, url: &str) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let target = if url.starts_with("//") {
        Url::parse(&format!("https:{url}")).ok()?
    } else if source == Sogou && url.starts_with("/link?") {
        Url::parse(&format!("https://www.sogou.com{url}")).ok()?
    } else {
        Url::parse(url).ok()?
    };
    let host = target.domain()?;
    if source == DuckDuckGo
        && matches!(
            host,
            "duckduckgo.com" | "www.duckduckgo.com" | "html.duckduckgo.com"
        )
    {
        return target
            .query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned());
    }
    if source == Bing && matches!(host, "bing.com" | "www.bing.com") && target.path() == "/ck/a" {
        let (_, encoded) = target.query_pairs().find(|(k, _)| k == "u")?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.strip_prefix("a1")?.trim_end_matches('='))
            .ok()?;
        return String::from_utf8(bytes).ok();
    }
    Some(target.into())
}

pub(super) fn markup(source: Source, body: &str) -> Result<Vec<Hit>, String> {
    let (card, anchor, summary) = match source {
        Bing => ("li.b_algo", "h2 a", ".b_caption p, p.b_lineclamp2, p"),
        DuckDuckGo => (".result:not(.result--ad)", ".result__a", ".result__snippet"),
        Baidu => (
            "#content_left .c-container, #content_left .result",
            "h3 a",
            ".c-abstract, .c-font-normal.c-color-text, [class*=content-right]",
        ),
        Sogou => (
            ".vrwrap, .rb",
            "h3 a, a[class*=titleLink]",
            ".str_info, .ft, [class*=summary]",
        ),
        Startpage => (
            ".w-gl__result, .result, .result-link-container",
            "a.w-gl__result-title, .result-title a, a.result-link",
            ".w-gl__description, .description, .result-description",
        ),
        Arxiv => ("entry", "title", "summary"),
        _ => unreachable!("not a markup engine"),
    };
    let document = Document::from(body);
    document.select("script,style,noscript").remove();
    let mut hits = Vec::new();
    for row in document.select(card).iter().take(24) {
        let link = row.select_single(anchor);
        let url = if source == Arxiv {
            let id = row.select_single("id").text();
            let Some(path) = id
                .trim()
                .strip_prefix("http://arxiv.org/abs/")
                .or_else(|| id.trim().strip_prefix("https://arxiv.org/abs/"))
            else {
                continue;
            };
            format!("https://arxiv.org/abs/{path}")
        } else {
            let raw = row
                .attr("mu")
                .or_else(|| link.attr("href"))
                .unwrap_or_default();
            let Some(url) = result_url(source, &raw) else {
                continue;
            };
            url
        };
        if let Some(item) = result(&link.text(), &url, &row.select_single(summary).text()) {
            merge(&mut hits, item);
            if hits.len() == RESULT_LIMIT {
                break;
            }
        }
    }
    usable(hits)
}
