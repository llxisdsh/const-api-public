//! Search choices are local identifiers. A query cannot select an endpoint or supply credentials.
use super::*;
use reqwest::RequestBuilder;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Exa,
    Keenable,
    Mwmbl,
    Wiby,
    Wikipedia,
    Wikidata,
    Mdn,
    Github,
    GithubCode,
    StackOverflow,
    Arxiv,
    HackerNews,
    Csdn,
    Juejin,
    LinuxDo,
    Zhihu,
    Bing,
    Baidu,
    DuckDuckGo,
    Sogou,
    Startpage,
    Brave,
    Firecrawl,
    Jina,
    Tavily,
}
use Source::*;

const SOURCES: &[Source] = &[
    Exa,
    Keenable,
    Mwmbl,
    Wiby,
    Wikipedia,
    Wikidata,
    Mdn,
    Github,
    GithubCode,
    StackOverflow,
    Arxiv,
    HackerNews,
    Csdn,
    Juejin,
    LinuxDo,
    Zhihu,
    Bing,
    Baidu,
    DuckDuckGo,
    Sogou,
    Startpage,
    Brave,
    Firecrawl,
    Jina,
    Tavily,
];

pub(super) fn names() -> String {
    SOURCES
        .iter()
        .map(|s| s.name().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn parse(raw: &str) -> Result<Vec<Source>, String> {
    if raw.eq_ignore_ascii_case("auto") {
        return Ok(vec![]);
    }
    let mut selected = Vec::new();
    for word in raw.split(',') {
        let s = SOURCES
            .iter()
            .find(|s| s.name().eq_ignore_ascii_case(word.trim()))
            .ok_or_else(|| format!("Unknown source. Choose from {}", names()))?;
        if selected.len() == 2 || selected.contains(s) {
            return Err("Choose one or two distinct sources".into());
        }
        selected.push(*s);
    }
    Ok(selected)
}

pub(super) fn chinese(query: &str) -> bool {
    query
        .chars()
        .any(|c| ('\u{3400}'..='\u{9fff}').contains(&c))
}

// Only infer strong intent for agents whose native search wire has no source selector.
// Never automatically consume a user-provided service key.
pub(super) fn specialist(query: &str) -> Option<Source> {
    let q = query.to_ascii_lowercase();
    if q.contains("site:") {
        return None;
    }
    let hints: &[(Source, &[&str])] = &[
        (Mdn, &["mdn", "web api", "javascript ", "css ", "html5"]),
        (
            StackOverflow,
            &[
                "stackoverflow",
                "stack overflow",
                "typeerror:",
                "referenceerror:",
                "traceback (",
            ],
        ),
        (
            Github,
            &["github", "open source repo", "开源项目", "开源仓库"],
        ),
        (Arxiv, &["arxiv", "preprint", "预印本", "学术论文"]),
        (Wikidata, &["wikidata", "维基数据"]),
        (Wikipedia, &["wikipedia", "维基百科"]),
        (HackerNews, &["hacker news", "news.ycombinator.com"]),
        (Juejin, &["掘金", "juejin"]),
        (Csdn, &["csdn"]),
        (Zhihu, &["知乎", "zhihu"]),
        (LinuxDo, &["linux.do", "linuxdo"]),
        (Wiby, &["wiby", "独立网页", "indie web"]),
    ];
    hints
        .iter()
        .find(|(_, words)| words.iter().any(|word| q.contains(word)))
        .map(|(s, _)| *s)
}

impl Source {
    // New sources are local until explicitly reviewed for shared use.
    pub(super) fn shareable(self) -> bool {
        matches!(
            self,
            Exa | Keenable
                | Mwmbl
                | Wiby
                | Wikipedia
                | Wikidata
                | Mdn
                | Github
                | StackOverflow
                | Arxiv
                | HackerNews
                | Csdn
                | Juejin
                | LinuxDo
                | Zhihu
                | Bing
                | Baidu
                | DuckDuckGo
                | Sogou
                | Startpage
        )
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Exa => "Exa",
            Keenable => "Keenable",
            Mwmbl => "Mwmbl",
            Wiby => "Wiby",
            Wikipedia => "Wikipedia",
            Wikidata => "Wikidata",
            Mdn => "MDN",
            Github => "GitHub",
            GithubCode => "GitHubCode",
            StackOverflow => "StackOverflow",
            Arxiv => "arXiv",
            HackerNews => "HackerNews",
            Csdn => "CSDN",
            Juejin => "Juejin",
            LinuxDo => "LinuxDo",
            Zhihu => "Zhihu",
            Bing => "Bing",
            Baidu => "Baidu",
            DuckDuckGo => "DuckDuckGo",
            Sogou => "Sogou",
            Startpage => "Startpage",
            Brave => "Brave",
            Firecrawl => "Firecrawl",
            Jina => "Jina",
            Tavily => "Tavily",
        }
    }

    pub(super) fn endpoint(self, query: &str) -> &'static str {
        match self {
            Exa | LinuxDo | Zhihu => "https://mcp.exa.ai/mcp",
            Keenable => "https://api.keenable.ai/v1/search/public",
            Mwmbl => "https://api.mwmbl.org/api/v2/search/",
            Wiby => "https://wiby.me/json/",
            Wikipedia if chinese(query) => "https://zh.wikipedia.org/w/api.php",
            Wikipedia => "https://en.wikipedia.org/w/api.php",
            Wikidata => "https://www.wikidata.org/w/api.php",
            Mdn => "https://developer.mozilla.org/api/v1/search",
            Github => "https://api.github.com/search/repositories",
            GithubCode => "https://api.github.com/search/code",
            StackOverflow => "https://api.stackexchange.com/2.3/search/advanced",
            Arxiv => "https://export.arxiv.org/api/query",
            HackerNews => "https://hn.algolia.com/api/v1/search",
            Csdn => "https://so.csdn.net/api/v3/search",
            Juejin => "https://api.juejin.cn/search_api/v1/search",
            Bing => "https://www.bing.com/search",
            Baidu => "https://www.baidu.com/s",
            DuckDuckGo => "https://html.duckduckgo.com/html/",
            Sogou => "https://www.sogou.com/web",
            Startpage => "https://www.startpage.com/sp/search",
            Brave => "https://api.search.brave.com/res/v1/web/search",
            Firecrawl => "https://api.firecrawl.dev/v2/search",
            Jina => "https://s.jina.ai/",
            Tavily => "https://api.tavily.com/search",
        }
    }

    // Specialist results must actually point to the claimed site. Only
    // community sources use the separate site-restricted index fallback.
    pub(super) fn result_domain(self) -> Option<&'static str> {
        match self {
            Wikipedia => Some("wikipedia.org"),
            Wikidata => Some("wikidata.org"),
            Mdn => Some("developer.mozilla.org"),
            Github | GithubCode => Some("github.com"),
            StackOverflow => Some("stackoverflow.com"),
            Arxiv => Some("arxiv.org"),
            HackerNews => Some("news.ycombinator.com"),
            _ => self.site(),
        }
    }

    pub(super) fn site(self) -> Option<&'static str> {
        match self {
            LinuxDo => Some("linux.do"),
            Zhihu => Some("zhihu.com"),
            Juejin => Some("juejin.cn"),
            Csdn => Some("csdn.net"),
            _ => None,
        }
    }

    pub(super) fn request(
        self,
        client: &Client,
        endpoint: &str,
        query: &str,
    ) -> Result<RequestBuilder, String> {
        let get = |pairs: &[(&str, &str)]| {
            let mut url = Url::parse(endpoint).expect("fixed search endpoint");
            url.query_pairs_mut().extend_pairs(pairs);
            client.get(url)
        };
        let limit = RESULT_LIMIT.to_string();
        let lang = if chinese(query) { "zh" } else { "en" };
        Ok(match self {
            Exa => client.post(endpoint).header("Accept", "application/json, text/event-stream")
                .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                    "name":"web_search_exa","arguments":{
                        "query":query,"numResults":RESULT_LIMIT,
                        "objective":"Prefer relevant primary sources in the query language, with short factual excerpts that answer the query. Omit duplicates."
                    }
                }})),
            Keenable => client.post(endpoint).header("X-Keenable-Title", "CONST API")
                .json(&json!({"query":query,"max_results":RESULT_LIMIT,"snippet_max_length":400})),
            Mwmbl|Wiby|Bing|DuckDuckGo => get(&[("q",query)]),
            Sogou|Startpage => get(&[("query",query)]),
            Baidu => get(&[("wd",query)]),
            Wikipedia => get(&[("action","query"),("list","search"),("srsearch",query),("srlimit",&limit),("srprop","snippet"),("format","json"),("utf8","1")]),
            Wikidata => get(&[("action","wbsearchentities"),("search",query),("language",lang),("uselang",lang),("limit",&limit),("format","json")]),
            Mdn => get(&[("q",query),("locale",if lang=="zh" {"zh-CN"} else {"en-US"}),("size",&limit)]),
            Github => get(&[("q",query),("per_page",&limit)]),
            GithubCode => get(&[("q",&format!("{query} is:public")),("per_page",&limit)])
                .header("Accept","application/vnd.github.text-match+json")
                .bearer_auth(keys::for_source(self)?),
            StackOverflow => get(&[("site","stackoverflow"),("order","desc"),("sort","relevance"),("pagesize",&limit),("q",query)]),
            Arxiv => get(&[("search_query",&format!("all:{query}")),("start","0"),("max_results",&limit)]),
            HackerNews => get(&[("query",query),("tags","story"),("hitsPerPage",&limit)]),
            Csdn => get(&[("q",query),("p","1"),("t","blog")]),
            Juejin => client.post(endpoint).json(&json!({"key_word":query,"search_type":2,"limit":RESULT_LIMIT,"cursor":"0","sort_type":0})),
            Brave => get(&[("q",query),("count",&limit)]).header("X-Subscription-Token",keys::for_source(self)?),
            Jina => get(&[("q",query)]).header("Accept","application/json").header("X-Retain-Images","none")
                .header("X-Respond-With","no-content").bearer_auth(keys::for_source(self)?),
            Firecrawl => client.post(endpoint).bearer_auth(keys::for_source(self)?)
                .json(&json!({"query":query,"limit":RESULT_LIMIT,"sources":["web"]})),
            Tavily => client.post(endpoint).bearer_auth(keys::for_source(self)?)
                .json(&json!({"query":query,"max_results":RESULT_LIMIT,"search_depth":"basic"})),
            LinuxDo|Zhihu => unreachable!("scoped search"),
        })
    }
}
