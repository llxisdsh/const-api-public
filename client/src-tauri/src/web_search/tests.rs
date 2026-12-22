use super::*;

async fn race(
    client: &Client,
    query: &str,
    urls: [&str; 3],
    state: Option<&Path>,
) -> Result<SearchResults, String> {
    use public::Attempt;
    public::race(
        client,
        query,
        &[
            Attempt(Source::Exa, urls[0], 0),
            Attempt(Source::Keenable, urls[1], 350),
            Attempt(Source::Mwmbl, urls[2], 1400),
        ],
        state,
    )
    .await
}
use warp::{Filter, Reply};

#[tokio::test]
async fn exa_mcp_source_distinguishes_tool_limits_from_transport_success() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = warp::path::full().map(move |path:warp::path::FullPath|{
        tx.send(path.as_str().to_owned()).unwrap();
        let result = json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":
            "Title: Example\nURL: https://example.test/page?utm_campaign=foo\nAuthor: n/a\nPublished: n/a\nHighlights:\n useful excerpt\n\nTitle: Duplicate\nURL: https://example.test/page\nText: duplicate\n\nTitle: Two\nURL: https://example.test/page#anchor\nText: another\n\nTitle: Three\nURL: https://other.test/\nText: third"
        }]}});
        match path.as_str() {
            "/limit"=> warp::reply::json(&json!({"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"text":"Exceeded free MCP rate limit. Private body"}]}})).into_response(),
            "/sse"=> warp::reply::with_header(format!(": ping\n\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"progress\"}}\n\nevent: message\ndata: {result}\n\n"),"content-type","text/event-stream; charset=utf-8").into_response(),
            "/json"=>warp::reply::json(&result).into_response(),
            _=>warp::reply::json(&json!({"results":[{"title":"fallback","url":"https://example.test"}]})).into_response(),
        }
    });
    let (addr, server) = crate::bind_ephemeral!(mock, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let base = format!("http://{addr}");
    let client = search_client().no_proxy().build().unwrap();
    for path in ["/json", "/sse"] {
        let result = race(
            &client,
            "term",
            [&format!("{base}{path}"), &base, &base],
            Some(dir.path()),
        )
        .await
        .unwrap();
        assert_eq!(result.source, "Exa");
        assert_eq!(result.results.len(), 3);
        assert_eq!(result.results[0].url, "https://example.test/page");
        assert_eq!(result.results[0].snippet, "useful excerpt");
        assert_eq!(rx.try_recv().unwrap(), path);
        assert!(rx.try_recv().is_err());
    }
    for n in 0..2 {
        let result = race(
            &client,
            "term",
            [&format!("{base}/limit"), &base, &base],
            Some(dir.path()),
        )
        .await
        .unwrap();
        assert_eq!(result.source, "Keenable");
        if n == 0 {
            assert_eq!(rx.try_recv().unwrap(), "/limit")
        }
        assert_eq!(rx.try_recv().unwrap(), "/");
        assert_eq!(rx.try_recv().unwrap(), "/");
        assert!(rx.try_recv().is_err());
    }
    let stamp = std::fs::read_to_string(dir.path().join("search-Exa.until")).unwrap();
    assert!(stamp.parse::<i64>().is_ok());
    task.abort();
}

#[test]
fn search_hits_reject_private_urls_and_credentials() {
    let mut private = reqwest::Url::parse("https://example.com").unwrap();
    private.set_username("test").unwrap();
    private.set_password(Some("example")).unwrap();
    for url in ["http://127.0.0.1/p", private.as_str()] {
        assert!(hit(&json!({"title":"Test","url":url})).is_none());
    }
}

#[test]
fn standalone_commands_require_a_profile_but_not_skill_installation() {
    use crate::config::check_cli_profile;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("client.json");
    assert!(check_cli_profile(&path).is_err());
    for contents in ["{}", "{", r#"{"listen":" "}"#] {
        std::fs::write(&path, contents).unwrap();
        assert!(check_cli_profile(&path).is_err());
    }
    for contents in [
        r#"{"listen":"127.0.0.1:1234"}"#,
        r#"{"listen":"127.0.0.1:1234","configure_search_skill":false}"#,
        r#"{"listen":"127.0.0.1:1234","configure_search_skill":true}"#,
    ] {
        std::fs::write(&path, contents).unwrap();
        check_cli_profile(&path).unwrap();
    }
}

#[tokio::test]
async fn first_valid_source_wins_and_only_public_terms_are_sent() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = warp::method().and(warp::path::full()).and(warp::header::headers_cloned())
        .and(warp::body::bytes()).map(move |method, path: warp::path::FullPath, headers: http::HeaderMap, body: bytes::Bytes| {
            tx.send((method, path.as_str().to_string(), headers, body)).unwrap();
            let mut rows = vec![
                json!({"url":"javascript:bad","title":"no"}),
                json!({"url":"https://example.test/path","title":" Example\n title ", "snippet":"demo\nexcerpt"}),
                json!({"url":"https://example.test/path","title":"duplicate"}),
                json!({"url":"http://127.0.0.1/private","title":"no"}),
                json!({"url":"https://user@example.test/","title":"no"}),
            ];
            rows.extend((1..10).map(|i|json!({"url":format!("https://example.test/{i}"),"title":"test","snippet":"测".repeat(600)})));
            warp::reply::json(&json!({"results":rows}))
        });
    let (addr, server) = crate::bind_ephemeral!(mock, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let client = search_client().no_proxy().build().unwrap();
    let endpoint = format!("http://{addr}");
    let too_long = "a".repeat(513);
    let calls = [&endpoint[..], &endpoint[..], &endpoint[..]];
    let run = async |term: &str| race(&client, &public_query(term)?, calls, None).await;
    assert!(run("  ").await.is_err());
    assert!(run("line\nbreak").await.is_err());
    assert!(run(&too_long).await.is_err());
    let result = run(" 李白 email=person@example.test ").await.unwrap();
    assert_eq!(result.source, "Keenable");
    assert_eq!(result.results.len(), 5);
    assert_eq!(result.results[0].title, "Example title");
    assert_eq!(result.results[0].snippet, "demo excerpt");
    assert_eq!(result.results[1].url, "https://example.test/1");
    assert_eq!(result.results[1].snippet.chars().count(), 400);
    let (_, _, exa_headers, exa_body) = rx.try_recv().unwrap();
    assert!(!exa_headers.contains_key("authorization") && !exa_headers.contains_key("cookie"));
    let exa: Value = serde_json::from_slice(&exa_body).unwrap();
    assert_eq!(exa["params"]["name"], "web_search_exa");
    assert_eq!(exa["params"]["arguments"]["query"], "李白 email=[redacted]");
    let (method, path, headers, body) = rx.try_recv().unwrap();
    assert_eq!(method, http::Method::POST);
    assert_eq!(path, "/");
    assert_eq!(headers["x-keenable-title"], "CONST API");
    assert!(!headers.contains_key("authorization") && !headers.contains_key("cookie"));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "query":"李白 email=[redacted]", "max_results":5, "snippet_max_length":400
        })
    );
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn fallback_is_bounded_and_does_not_follow_redirects_or_leak_errors() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = warp::path::full().and(warp::method())
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .map(move |path: warp::path::FullPath, method, args| {
            let path = path.as_str();
            tx.send((path.to_owned(), method, args)).unwrap();
            match path {
                "/first" => warp::reply::with_status("private failure", http::StatusCode::TOO_MANY_REQUESTS).into_response(),
                "/empty" => warp::reply::json(&json!({"results":[]})).into_response(),
                "/bad" => warp::reply::html("not results").into_response(),
                "/large" => warp::reply::html("x".repeat(BODY_LIMIT + 1)).into_response(),
                "/redirect" => warp::redirect::temporary(http::Uri::from_static("/unexpected")).into_response(),
                _ => warp::reply::json(&json!({"results":[{"title":"Example","url":"https://example.test/doc","content":"Mwmbl excerpt"}]})).into_response(),
            }
        });
    let (addr, server) = crate::bind_ephemeral!(mock, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let client = search_client().no_proxy().build().unwrap();
    let base = format!("http://{addr}");
    let term = "Rust & C++ #中文";
    for path in ["/first", "/empty", "/bad", "/large", "/redirect"] {
        let found = race(
            &client,
            term,
            [
                &format!("{base}/first"),
                &format!("{base}{path}"),
                &format!("{base}/second"),
            ],
            None,
        )
        .await
        .unwrap();
        assert_eq!(found.source, "Mwmbl");
        assert_eq!(found.results[0].snippet, "Mwmbl excerpt");
        assert_eq!(rx.try_recv().unwrap().0, "/first");
        assert_eq!(rx.try_recv().unwrap().0, path);
        let (second, method, params) = rx.try_recv().unwrap();
        assert_eq!(second, "/second");
        assert_eq!(method, http::Method::GET);
        assert_eq!(params["q"], term);
        assert_eq!(params.len(), 1);
        assert!(rx.try_recv().is_err());
    }
    let error = race(
        &client,
        term,
        [
            &format!("{base}/first"),
            &format!("{base}/first"),
            &format!("{base}/bad"),
        ],
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error,
        "Exa (HTTP 429), Keenable (HTTP 429), Mwmbl (invalid response)"
    );
    assert_eq!(rx.len(), 3);

    // Neither pending request may block a fast alternative.
    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow = format!("http://{}", stalled.local_addr().unwrap());
    let client = search_client()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let found = tokio::time::timeout(
        Duration::from_secs(3),
        race(
            &client,
            term,
            [&slow, &slow, &format!("{base}/second")],
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(found.source, "Mwmbl");
    assert_eq!(rx.len(), 4);
    task.abort();
}

#[test]
fn search_source_selection_is_small_predictable_and_opt_in_for_keys() {
    use Source::*;
    for name in sources::names().split(", ") {
        assert_eq!(
            sources::parse(name).unwrap()[0].name().to_ascii_lowercase(),
            name
        );
    }
    for names in [
        "",
        "github,",
        "bing,bing",
        "mdn,github,exa",
        "auto,mdn",
        "https://example.test",
    ] {
        assert!(sources::parse(names).is_err());
    }
    let plan = |query: &str, choice: &str| {
        public::plan(query, &sources::parse(choice).unwrap())
            .into_iter()
            .map(|a| a.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(plan("JS fetch", "MDN"), [Mdn]);
    assert_eq!(
        plan("demo", "github,stackoverflow"),
        [Github, StackOverflow]
    );
    assert!(sources::parse("agy").is_err());
    assert_eq!(
        plan("国内新闻", "auto"),
        [Exa, Sogou, Keenable, Baidu, Bing]
    );
    assert_eq!(plan("国内新闻", "baidu"), [Baidu]);
    for id in [
        "agy",
        "brave",
        "firecrawl",
        "tavily",
        "jina",
        "githubcode",
        "exa,agy",
    ] {
        assert!(public_sources(id).is_none());
    }
    for (q, source) in [
        ("CSS grid", Mdn),
        ("开源项目", Github),
        ("TypeError: abc", StackOverflow),
        ("arXiv", Arxiv),
        ("维基百科", Wikipedia),
        ("掘金", Juejin),
        ("linux.do", LinuxDo),
        ("Rust release", Exa),
    ] {
        let engines = plan(q, "auto");
        assert_eq!(engines[0], source);
        assert!(engines.len() <= 5);
        assert!(
            engines
                .iter()
                .all(|engine| !matches!(engine, Brave | Firecrawl | Tavily | Jina | GithubCode))
        );
    }
}

#[test]
fn web_search_public_api_formats_and_credential_boundaries() {
    use Source::*;
    let client = search_client().no_proxy().build().unwrap();
    for source in [
        Mwmbl,
        Wiby,
        Wikipedia,
        Wikidata,
        Mdn,
        Github,
        StackOverflow,
        Arxiv,
        HackerNews,
        Csdn,
        Juejin,
        Bing,
        DuckDuckGo,
        Startpage,
        Baidu,
        Sogou,
    ] {
        let req = source
            .request(&client, source.endpoint("李白"), "李白 & C++")
            .unwrap()
            .build()
            .unwrap();
        assert!(
            !req.headers().contains_key("cookie") && !req.headers().contains_key("authorization")
        );
        if source != Juejin {
            assert!(
                req.url()
                    .query_pairs()
                    .any(|(_, value)| value.contains("李白 & C++"))
            );
        }
    }
    let simple = json!({"title":"<b>Search</b>", "url":"https://example.test/a","description":"<strong>result</strong>"});
    for (source, body, domain) in [
        (
            Wiby,
            json!([{"URL":"https://example.test","Title":"Search","Snippet":"result"}]),
            "example.test",
        ),
        (
            Wikipedia,
            json!({"query":{"search":[{"title":"C# test","snippet":"<span>result</span>"}]}}),
            "zh.wikipedia.org/wiki/C%23_test",
        ),
        (
            Wikidata,
            json!({"search":[{"id":"Q42","label":"Search","description":"result"}]}),
            "wikidata.org/wiki/Q42",
        ),
        (
            Mdn,
            json!({"documents":[{"mdn_url":"/en-US/docs/Fetch","title":"Search","summary":"result"}]}),
            "developer.mozilla.org/en-US/docs/Fetch",
        ),
        (
            Github,
            json!({"items":[{"full_name":"search/repo","html_url":"https://github.com/search/repo","description":"result"}]}),
            "github.com",
        ),
        (
            GithubCode,
            json!({"items":[{"repository":{"private":true},"html_url":"https://private.test/"},
            {"repository":{"full_name":"public/sample","private":false},"path":"src/lib.rs","html_url":"https://github.com/test","text_matches":[{"fragment":"result"}]}]}),
            "github.com",
        ),
        (
            StackOverflow,
            json!({"items":[{"title":"Foo &amp; bar","link":"https://stackoverflow.com/questions/123","answer_count":3,"tags":["result"]}]}),
            "stackoverflow.com",
        ),
        (
            HackerNews,
            json!({"hits":[{"title":"Search","objectID":"12","url":"https://result.test/"}]}),
            "news.ycombinator.com/item?id=12",
        ),
        (
            Csdn,
            json!({"result_vos":[{"title":"Search","url_location":"https://blog.csdn.net/article","digest":"result"}]}),
            "blog.csdn.net",
        ),
        (
            Juejin,
            json!({"data":[{"result_model":{"article_id":"123","article_info":{"title":"Search","brief_content":"result"}}}]}),
            "juejin.cn/post/123",
        ),
        (Brave, json!({"web":{"results":[simple]}}), "example.test"),
        (Firecrawl, json!({"data":{"web":[simple]}}), "example.test"),
        (
            Tavily,
            json!({"results":[{"title":"Search","url":"https://example.test","content":"result"}]}),
            "example.test",
        ),
        (Jina, json!({"data":[simple]}), "example.test"),
    ] {
        let url = Url::parse(source.endpoint("李白")).unwrap();
        let hits = parse::json_hits(source, &url, &body).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].url.contains(domain), "{source:?}");
        assert!(hits[0].snippet.contains("result"), "{source:?}");
        assert!(!hits[0].title.contains('<'));
    }
}

#[test]
fn web_search_markup_extracts_articles_not_challenges_or_trackers() {
    use Source::*;
    for (source, markup) in [
        (
            Bing,
            r#"<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLnRlc3Qv">Title</a></h2><p>result</p></li>"#,
        ),
        (
            DuckDuckGo,
            r#"<div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.test">Title</a><p class="result__snippet">result</p></div>"#,
        ),
        (
            Baidu,
            r#"<div id="content_left"><div class="c-container" mu="https://example.test"><h3><a href="/link">Title</a></h3><p class="c-abstract">result</p></div></div>"#,
        ),
        (
            Startpage,
            r#"<div class="w-gl__result"><a class="w-gl__result-title" href="https://example.test">Title</a><p class="w-gl__description">result</p></div>"#,
        ),
        (
            Sogou,
            r#"<div class="vrwrap"><h3><a href="https://example.test">Title</a></h3><p class="str_info">result</p></div>"#,
        ),
        (
            Arxiv,
            r#"<?xml version="1.0"?><feed><entry><id>http://arxiv.org/abs/123</id><title>Title</title><summary>result</summary></entry></feed>"#,
        ),
    ] {
        let hits = parse::markup(source, markup).unwrap();
        assert_eq!(hits[0].title, "Title");
        assert_eq!(hits[0].snippet, "result");
        assert_eq!(
            hits[0].url,
            if source == Arxiv {
                "https://arxiv.org/abs/123"
            } else {
                "https://example.test/"
            }
        );
        assert!(parse::markup(source, "<title>Captcha</title>").is_err());
    }
}

#[tokio::test]
async fn web_search_focused_pair_merges_ranks_and_excludes_unrequested_sources() {
    use public::Attempt;
    let route = warp::path::full().map(|path: warp::path::FullPath| {
        let n = if path.as_str() == "/left" { 1 } else { 2 };
        warp::reply::json(&json!({"results":[
            {"title":"own","url":format!("https://example.test/{n}"),"snippet":"own"},
            {"title":"shared","url":"https://example.test/same","snippet":"r".repeat(n)},
            {"title":"other","url":format!("https://example.test/other{n}"),"snippet":"other"},
            {"title":"last","url":format!("https://example.test/last{n}"),"snippet":"last"}
        ]}))
    });
    let (addr, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let client = search_client().no_proxy().build().unwrap();
    let merged = public::race(
        &client,
        "example",
        &[
            Attempt(Source::Keenable, &format!("http://{addr}/left"), 0),
            Attempt(Source::Mwmbl, &format!("http://{addr}/right"), 0),
        ],
        None,
    )
    .await
    .unwrap();
    assert_eq!(merged.results.len(), 5);
    assert_eq!(merged.results[0].title, "shared");
    assert_eq!(merged.results[0].snippet, "rr");
    assert_eq!(merged.results[1].source, "Keenable");
    assert_eq!(merged.results[2].source, "Mwmbl");
    task.abort();
}

#[test]
fn web_search_site_filter_keeps_only_relevant_pages_on_the_requested_site() {
    let page = |url: &str, title: &str, description: &str| {
        hit(&json!({"url":url,"title":title,"snippet":description})).unwrap()
    };
    let rows = vec![
        page("https://wrongjuejin.cn/", "React", ""),
        page("https://juejin.cn.example.test/", "React", ""),
        page(
            "https://juejin.cn/off-topic",
            "recommended article",
            "unrelated",
        ),
        page("https://juejin.cn/b", "hooks", "React hooks"),
        page("https://juejin.cn/a", "React Router", ""),
    ];
    let hits = public::within(rows, "juejin.cn", "React").unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].title, "React Router");
    let hits = public::within(
        vec![page("https://zhuanlan.zhihu.com/p", "李白", "")],
        "zhihu.com",
        "李白早期的诗",
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
}

#[tokio::test]
async fn web_search_local_retry_uses_only_the_remaining_budget() {
    let start = tokio::time::Instant::now() - SEARCH_TIMEOUT;
    assert_eq!(
        retry_local("public", start).await.unwrap_err(),
        "Web search timed out"
    );
    assert!(
        retry_local("secret\ninvalid", start)
            .await
            .unwrap_err()
            .contains("single line")
    );
}

#[tokio::test]
async fn supplier_search_precedes_one_local_fallback_and_excludes_private_sources() {
    let example = || SearchResults {
        source: "MDN".to_owned(),
        results: vec![
            hit(&json!({"title":"Fetch","url":"https://developer.mozilla.org/en-US/docs/Fetch"}))
                .unwrap(),
        ],
    };
    let mut calls = Vec::new();
    let result = supplier_first(
        " Fetch ",
        &[Source::Mdn],
        async |query: &str, sources: &str| {
            assert_eq!((query, sources), ("Fetch", "mdn"));
            calls.push("supplier");
            Some(example())
        },
        async |_: &str, _| panic!("supplier won"),
    )
    .await
    .unwrap();
    assert_eq!(result.source, "MDN");
    assert_eq!(calls, ["supplier"]);
    let local = async |q: &str, _: tokio::time::Instant| {
        assert_eq!(q, "public");
        Ok(example())
    };
    let steps = std::cell::Cell::new(0);
    supplier_first(
        "public",
        &[],
        async |_: &str, sources: &str| {
            assert_eq!(sources, "auto");
            assert_eq!(steps.replace(1), 0);
            None
        },
        async |q: &str, start| {
            assert_eq!(steps.replace(2), 1);
            local(q, start).await
        },
    )
    .await
    .unwrap();
    assert_eq!(steps.get(), 2);
    for choice in [vec![Source::Mdn, Source::Brave], vec![Source::GithubCode]] {
        supplier_first(
            "public",
            &choice,
            async |_: &str, _: &str| panic!("private source forwarded"),
            local,
        )
        .await
        .unwrap();
    }
    assert!(
        shared_search(&json!({"query":"demo","sources":"agy"}), false)
            .await
            .is_none()
    );
    assert!(
        shared_search(
            &json!({"query":"demo","sources":"mdn","url":"https://other.test/"}),
            false
        )
        .await
        .is_none()
    );
}

#[tokio::test]
async fn supplier_results_reject_unrelated_sources_and_keep_the_response_small() {
    let server = warp::post().map(|| warp::reply::json(&json!({"results":[
        {"source":"MDN","title":"unsafe","url":"file:///test"},
        {"source":"MDN","title":"forged","url":"https://developer.mozilla.org.example.test/"},
        {"source":"GitHub","title":"forged","url":"https://notgithub.com/project"},
        {"source":"MDN","title":"fetch","url":"https://developer.mozilla.org/en-US/docs/Fetch","snippet":"ok","secret":"unknown"},
        {"source":"MDN","title":"dup","url":"https://developer.mozilla.org/en-US/docs/Fetch"}
    ]})));
    let (address, serve) = crate::bind_ephemeral!(server, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(serve);
    let req = || {
        search_client()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{address}"))
    };
    assert!(supplier_results(req(), "github").await.is_none());
    let result = supplier_results(req(), "mdn").await.unwrap();
    assert_eq!(result.results.len(), 1);
    assert_eq!(result.results[0].title, "fetch");
    assert!(!json!(result).to_string().contains("secret"));
    task.abort();
}
