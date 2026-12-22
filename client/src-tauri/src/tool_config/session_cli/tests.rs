use super::super::tests::with_temp_home;
use super::*;
use std::{fs, path::PathBuf};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn history(root: &Path, path: &str, events: &[Value]) {
    write(
        &root.join(path),
        &events
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    );
}
fn fixture(home: &Path) -> (PathBuf, PathBuf) {
    let cwd = home.join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let cfg = home.join("test.json");
    write(
        &cfg,
        r#"{"listen":"127.0.0.1:1234","configure_session_skill":false}"#,
    );
    (cwd, cfg)
}
fn list(cfg: &Path, cwd: &Path, source: &str) -> Vec<Value> {
    let res = execute(cfg, cwd, &["list", source]).unwrap();
    assert_eq!(res["unavailable"], json!([]), "{source}");
    res["conversations"].as_array().unwrap().clone()
}
fn one(cfg: &Path, cwd: &Path, source: &str) -> Value {
    let rows = list(cfg, cwd, source);
    assert_eq!(rows.len(), 1, "{source}");
    execute(cfg, cwd, &["read", rows[0]["id"].as_str().unwrap()]).unwrap()
}

#[test]
fn title_lookup_ranks_exact_matches_and_keeps_ambiguous_chats_separate() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        for (i, title) in ["Price Cap", "Price Cap", "Price Cap review", "Other"]
            .iter()
            .enumerate()
        {
            history(
                home,
                &format!(".claude/projects/p/{i}.jsonl"),
                &[
                    json!({"type":"user","cwd":cwd,"message":{"content":format!("task {i}")}}),
                    json!({"type":"custom-title","customTitle":"old title"}),
                    json!({"type":"custom-title","customTitle":title}),
                    json!({"type":"ai-title","aiTitle":"generated"}),
                    json!({"type":"assistant","cwd":cwd,"message":{"content":"Price Cap in message only"}}),
                ],
            );
        }
        history(
            home,
            ".claude/projects/p/other.jsonl",
            &[
                json!({"type":"custom-title","customTitle":"Price Cap"}),
                json!({"type":"user","cwd":home,"message":{"content":"unrelated"}}),
            ],
        );
        let result = execute(&cfg, &cwd, &["list", "claude", "  price   CAP "]).unwrap();
        assert_eq!(result["needs_selection"], true);
        assert_eq!(
            execute(&cfg, &cwd, &["list", "claude", "pri"]).unwrap()["needs_selection"],
            true
        );
        let items = result["conversations"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        for item in &items[..2] {
            assert_eq!(item["title"], "Price Cap");
            assert_eq!(item["title_source"], "native");
            assert_eq!(item["source"], "claude");
            assert_eq!(item["match"], "exact");
            assert!(item["updated_at"].is_string());
            assert!(item["messages"].is_null());
        }
        assert_ne!(items[0]["id"], items[1]["id"]);
        assert_eq!(items[2]["match"], "partial");
        assert!(!result.to_string().contains("in message only"));
        assert!(execute(&cfg, &cwd, &["read", "Price Cap"]).is_err());
        assert!(execute(&cfg, &cwd, &["list", "claude", " "]).is_err());
        assert_eq!(
            execute(&cfg, &cwd, &["list", "claude", "old title"]).unwrap()["conversations"],
            json!([])
        );
        let by_topic = execute(&cfg, &cwd, &["search", "all", "price cap"]).unwrap();
        assert_eq!(by_topic["conversations"][0]["match_before"], 2);
        assert_eq!(
            by_topic["conversations"][0]["preview"],
            "Price Cap in message only"
        );
        assert_eq!(by_topic["conversations"][3]["match"], "message");
        history(
            home,
            ".workbuddy/projects/p/x.jsonl",
            &[
                json!({"type":"message","role":"user","cwd":cwd,"content":"another task"}),
                json!({"type":"ai-title","aiTitle":"Price Cap"}),
            ],
        );
        let all = execute(&cfg, &cwd, &["list", "all", "Price Cap"]).unwrap();
        let matches = all["conversations"].as_array().unwrap();
        assert_eq!(matches.len(), 4);
        assert!(matches[..3].iter().any(|row| row["source"] == "workbuddy"));
        let chosen = execute(&cfg, &cwd, &["read", items[1]["id"].as_str().unwrap()]).unwrap();
        assert_eq!(chosen["title"], "Price Cap");
        assert_eq!(chosen["messages"][0]["text"], items[1]["preview"]);
    });
}

#[test]
fn workbuddy_title_lookup_goes_beyond_recent_list_and_masks_metadata() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        for i in 0..=LIST_LIMIT {
            let file = format!(".workbuddy/projects/p/{i}.jsonl");
            history(
                home,
                &file,
                &[
                    json!({"type":"message","role":"user","cwd":cwd,"content":"visible"}),
                    json!({"type":"ai-title","aiTitle":"stale"}),
                    json!({"type":"ai-title","aiTitle":if i == 0 {"路由优化"} else {"路由优化讨论"}}),
                ],
            );
            if i == 0 {
                fs::File::options()
                    .write(true)
                    .open(home.join(file))
                    .unwrap()
                    .set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                    )
                    .unwrap();
            }
        }
        let found = execute(&cfg, &cwd, &["list", "all", "路由优化"]).unwrap();
        assert_eq!(found["limited"], true);
        assert!(found.get("needs_selection").is_none());
        assert_eq!(found["conversations"].as_array().unwrap().len(), LIST_LIMIT);
        assert_eq!(found["conversations"][0]["match"], "exact");
        assert_eq!(found["conversations"][0]["source"], "workbuddy");
        assert_eq!(
            found["conversations"][0]["updated_ms"],
            1_700_000_000_000u64
        );
        let file = home.join(".workbuddy-ai/projects/p/s.jsonl");
        let prompt = json!({"type":"message","role":"user","cwd":cwd,"content":"第一句\n第二行"});
        let title = json!({"type":"ai-title","aiTitle":format!("最终\n标题 {} <thinking>hidden</thinking>",crate::outgoing_secrets::SYNTHETIC_KEY)});
        write(
            &file,
            &format!("{prompt}\n{}\n{title}\n{{", "x".repeat(3 * 1024 * 1024)),
        );
        let rows = list(&cfg, &cwd, "workbuddy-ai");
        assert_eq!(rows[0]["title"], "最终 标题 [redacted]");
        assert_eq!(one(&cfg, &cwd, "workbuddy-ai")["title"], rows[0]["title"]);
        write(&file, &prompt.to_string());
        let found = execute(&cfg, &cwd, &["list", "workbuddy-ai", "第二行"]).unwrap();
        assert_eq!(found["conversations"][0]["title"], "第一句 第二行");
        assert_eq!(found["conversations"][0]["title_source"], "first_user");
    });
}

#[test]
fn codex_uses_the_current_name_for_legacy_and_paginated_threads() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let path = ".codex/sessions/2026/01/01/rollout-live.jsonl";
        let events = [
            json!({"type":"session_meta","payload":{"id":"x","cwd":cwd}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":"task"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":"ok"}}),
        ];
        history(home, path, &events);
        history(
            home,
            ".codex/session_index.jsonl",
            &[
                json!({"id":"x","thread_name":"stale"}),
                json!({"id":"x","thread_name":"Index title"}),
                json!({"id":"other","thread_name":"hidden"}),
            ],
        );
        assert_eq!(one(&cfg, &cwd, "codex")["title"], "Index title");
        let db = rusqlite::Connection::open(home.join(".codex/state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,rollout_path TEXT,cwd TEXT,history_mode TEXT,name TEXT,title TEXT,first_user_message TEXT)").unwrap();
        db.execute(
            "INSERT INTO threads VALUES('x','rollout-live.jsonl',?,'legacy',NULL,'task','task')",
            [cwd.to_str().unwrap()],
        )
        .unwrap();
        history(
            home,
            ".codex/sessions/2026/01/01/rollout-stale.jsonl",
            &events,
        );
        assert_eq!(one(&cfg, &cwd, "codex")["title"], "Index title");
        db.execute_batch("UPDATE threads SET title='Desktop title'")
            .unwrap();
        assert_eq!(one(&cfg, &cwd, "codex")["title"], "Desktop title");
        db.execute_batch("UPDATE threads SET history_mode='paginated',name='Current name'")
            .unwrap();
        let found = execute(&cfg, &cwd, &["list", "codex", "current"]).unwrap();
        assert_eq!(found["limited"], false);
        assert_eq!(found["conversations"][0]["title"], "Current name");
        assert_eq!(one(&cfg, &cwd, "codex")["title"], "Current name");
        db.execute_batch("UPDATE threads SET name=NULL").unwrap();
        assert_eq!(list(&cfg, &cwd, "codex")[0]["title_source"], "first_user");
        db.execute("UPDATE threads SET cwd=?", [home.to_str().unwrap()])
            .unwrap();
        assert!(list(&cfg, &cwd, "codex").is_empty());
    });
}

#[test]
fn caller_session_ids_exclude_only_the_active_chat() {
    with_temp_home(|home| {
        let (cwd, _) = fixture(home);
        let project = Project::new(&cwd).unwrap();
        for (source, row) in [
            (
                "claude",
                json!({"type":"user","sessionId":"here","cwd":cwd,"message":{"content":"find my last chat"}}),
            ),
            (
                "codex",
                json!({"type":"session_meta","payload":{"id":"here","cwd":cwd}}),
            ),
        ] {
            let mut reader = records::Reader::default();
            reader.active_id = Some("here".to_owned());
            assert!(!reader.consume(&project, source, &row, true));
            reader.active_id = Some("another".to_owned());
            assert!(reader.consume(&project, source, &row, true));
        }
    });
}

#[test]
fn topic_result_points_to_the_hit_and_reply_in_an_older_page() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let mut events = vec![
            json!({"type":"user","cwd":cwd,"message":{"content":"first"}}),
            json!({"type":"user","cwd":cwd,"message":{"content":format!("{}关键字", "İ内容".repeat(120))}}),
            json!({"type":"assistant","cwd":cwd,"message":{"content":"reply"}}),
        ];
        for _ in 0..20 {
            events.push(json!({"type":"user","cwd":cwd,"message":{"content":"later"}}));
        }
        history(home, ".claude/projects/p/topic.jsonl", &events);
        let found = execute(&cfg, &cwd, &["search", "claude", "关键字"]).unwrap();
        let item = &found["conversations"][0];
        assert!(item["preview"].as_str().unwrap().contains("关键字"));
        assert_eq!(item["match_before"], 3);
        let page = execute(
            &cfg,
            &cwd,
            &[
                "read",
                item["id"].as_str().unwrap(),
                &item["match_before"].to_string(),
            ],
        )
        .unwrap();
        assert_eq!(page["messages"][2]["text"], "reply");
        assert!(!page.to_string().contains("later"));
    });
}

#[test]
fn workbuddy_history_scoped_and_filtered_without_skill_installation() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let other = home.join("repo-2");
        fs::create_dir_all(&other).unwrap();
        for (source, dir) in [
            ("workbuddy", ".workbuddy"),
            ("workbuddy-ai", ".workbuddy-ai"),
            ("codebuddy", ".codebuddy"),
        ] {
            let path = format!("{dir}/projects/same-slug/a.jsonl");
            history(
                home,
                &path,
                &[
                    json!({"type":"message","role":"user","cwd":cwd,"providerData":{"skipRun":true},"content":"hidden"}),
                    json!({"type":"message","role":"user","cwd":cwd,"content":[{"type":"input_text","text":"hidden workspace context"},{"type":"input_text","text":"<system-reminder>hidden</system-reminder><user_query>帮我继续</user_query>"},{"type":"input_image","text":"hidden"}]}),
                    json!({"type":"reasoning","role":"assistant","cwd":cwd,"content":"hidden"}),
                    json!({"type":"function_call_output","cwd":cwd,"content":"hidden"}),
                    json!({"type":"message","role":"assistant","cwd":cwd,"content":[{"type":"output_text","text":format!("{} {}",source,crate::outgoing_secrets::SYNTHETIC_KEY)}]}),
                ],
            );
            history(
                home,
                &format!("{dir}/projects/same-slug/b.jsonl"),
                &[json!({"type":"message","cwd":other,"role":"user","content":"other"})],
            );
            history(
                home,
                &format!("{dir}/projects/same-slug/none.jsonl"),
                &[json!({"type":"message","role":"user","content":"unscoped"})],
            );
            let read = one(&cfg, &cwd, source);
            assert_eq!(read["title"], "帮我继续");
            assert_eq!(read["messages"][0]["text"], "帮我继续");
            assert_eq!(read["messages"][1]["text"], format!("{source} [redacted]"));
            assert!(!read.to_string().contains("hidden"));
            let id = read["id"].as_str().unwrap();
            assert!(execute(&cfg, &other, &["read", id]).is_err());
            assert!(execute(&cfg, &cwd, &["read", &path]).is_err());
            assert!(execute(&cfg, &cwd, &["list", "../foo"]).is_err());
            for invalid in ["{}", r#"{"listen":123}"#, "{"] {
                write(&cfg, invalid);
                assert!(execute(&cfg, &cwd, &["list"]).is_err());
                assert!(execute(&cfg, &cwd, &["read", id]).is_err());
            }
            write(&cfg, r#"{"listen":"127.0.0.1:1234"}"#);
        }
        assert_eq!(list(&cfg, &cwd, "all").len(), 3);
        let found = execute(&cfg, &cwd, &["search", "workbuddy", "继续"]).unwrap();
        assert_eq!(found["conversations"].as_array().unwrap().len(), 1);
    });
}

#[test]
fn groups_visible_text_by_project_for_all_file_formats() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let turn = json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"continue"}]}});
        for (source, file) in [
            ("pi", ".pi/agent/sessions/p/x.jsonl"),
            ("omp", ".omp/agent/sessions/p/x.jsonl"),
            ("prime-agent", ".prime/agent/sessions/p/x.jsonl"),
            ("droid", ".factory/sessions/p/x.jsonl"),
            ("openclaw", ".openclaw/agents/main/sessions/x.jsonl"),
        ] {
            history(
                home,
                file,
                &[
                    json!({"type":if source=="droid" {"session_start"} else {"session"},"cwd":cwd,"title":"Review"}),
                    turn.clone(),
                    json!({"type":"session_info","name":"Review"}),
                ],
            );
            assert_eq!(list(&cfg, &cwd, source)[0]["title"], "Review");
            assert_eq!(
                one(&cfg, &cwd, source)["messages"][0]["text"],
                "continue",
                "{source}"
            );
        }
        for (source, dir) in [
            ("claude", ".claude"),
            ("openclaude", ".openclaude"),
            ("qoder", ".qoder"),
            ("qoder-cn", ".qoder-cn"),
        ] {
            history(
                home,
                &format!("{dir}/projects/p/x.jsonl"),
                &[
                    json!({"type":"user","cwd":cwd,"message":{"content":"task"}}),
                    json!({"type":"assistant","cwd":cwd,"message":{"content":[{"type":"thinking","text":"hidden"},{"type":"text","text":"answer"}]}}),
                    json!({"type":"user","cwd":cwd,"message":{"content":[{"type":"tool_result","content":"hidden"}]}}),
                ],
            );
            assert_eq!(one(&cfg, &cwd, source)["messages"][1]["text"], "answer");
        }
        history(
            home,
            ".qwen/projects/p/chats/x.jsonl",
            &[
                json!({"type":"user","cwd":cwd,"message":{"parts":[{"thought":true,"text":"hidden"},{"text":"continue"}]}}),
            ],
        );
        history(
            home,
            ".copilot/session-state/p/events.jsonl",
            &[
                json!({"type":"session.start","data":{"context":{"cwd":cwd}}}),
                json!({"type":"user.message","data":{"content":"continue"}}),
            ],
        );
        write(
            &home.join(".copilot/session-state/p/workspace.yaml"),
            &format!("cwd: '{}'\nname: Deployment", cwd.display()),
        );
        assert_eq!(list(&cfg, &cwd, "copilot")[0]["title"], "Deployment");
        history(
            home,
            ".dsh/sessions/p/x/session.jsonl",
            &[
                json!({"type":"session","cwd":cwd}),
                json!({"type":"user/message","data":{"content":[{"type":"text","text":"continue"}]}}),
                json!({"type":"session/title","data":{"title":"Search sources"}}),
            ],
        );
        history(
            home,
            ".gemini/tmp/p/chats/session-x.jsonl",
            &[
                json!({"projectHash":Project::new(&cwd).unwrap().hash,"sessionId":"x"}),
                json!({"type":"user","content":[{"text":"continue"}]}),
                json!({"$set":{"summary":"Search sources"}}),
            ],
        );
        for source in ["gemini", "deepseek-harness"] {
            assert_eq!(list(&cfg, &cwd, source)[0]["title"], "Search sources");
        }
        history(home, ".cline/data/sessions/x/x.json", &[json!({"cwd":cwd})]);
        let msg = json!({"messages":[{"role":"user","content":"continue"}],"working_dir":cwd});
        history(
            home,
            ".cline/data/sessions/x/x.messages.json",
            std::slice::from_ref(&msg),
        );
        history(home, ".jcode/sessions/session_1.json", &[msg]);
        for source in [
            "qwencode",
            "copilot",
            "deepseek-harness",
            "gemini",
            "cline",
            "jcode",
        ] {
            assert_eq!(
                one(&cfg, &cwd, source)["messages"][0]["text"],
                "continue",
                "{source}"
            );
        }
        for source in SOURCES.iter() {
            assert!(
                list(&cfg, home, source).is_empty(),
                "wrong directory: {source}"
            );
        }
    });
}

#[test]
fn codex_paginated_and_legacy_dont_duplicate_and_bound_output() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let log = ".codex/sessions/2026/01/01/rollout-a.jsonl";
        history(
            home,
            log,
            &[
                json!({"type":"session_meta","payload":{"cwd":cwd,"id":"one"}}),
                json!({"type":"response_item","payload":{"role":"user","type":"message","content":[{"type":"input_text","text":"same"}]}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"same"}}),
                json!({"type":"response_item","payload":{"type":"reasoning","text":"hidden"}}),
                json!({"type":"event_msg","payload":{"type":"agent_message","message":"answer"}}),
            ],
        );
        let read = one(&cfg, &cwd, "codex");
        assert_eq!(read["messages"].as_array().unwrap().len(), 2);
        let mut events = vec![
            json!({"type":"session_meta","payload":{"cwd":cwd,"id":"new","history_mode":"paginated"}}),
        ];
        for idx in 0..25 {
            events.push(
                json!({"type":"event_msg","payload":{"type":"item_completed","item":{
                "type":if idx==0 {"UserMessage"} else {"AgentMessage"},
                "content":[{"type":"Text","text":idx.to_string()}]}}}),
            );
        }
        history(home, log, &events);
        let read = one(&cfg, &cwd, "codex");
        assert_eq!(read["original_request"], "0");
        assert_eq!(read["messages"][11]["text"], "24");
        assert_eq!(read["before"], 13);
        let page = execute(&cfg, &cwd, &["read", read["id"].as_str().unwrap(), "13"]).unwrap();
        assert_eq!(page["messages"][11]["text"], "12");
        assert!(execute(&cfg, &cwd, &["read", read["id"].as_str().unwrap(), "0"]).is_err());
        let mut transcript = Transcript::default();
        transcript.push("user", &"汉".repeat(3400));
        assert!(transcript.truncated);
        assert_eq!(
            transcript.messages[0].text.chars().count(),
            MAX_MESSAGE_CHARS + 1
        );
    });
}

#[test]
fn sqlite_opencode_v1_v2_and_antigravity_metadata_are_checked_before_read() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let file = home.join(".local/share/opencode/opencode.db");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(r#"
            CREATE TABLE session(id TEXT,directory TEXT,time_updated INTEGER);
            CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,data TEXT);
            CREATE TABLE part(id TEXT,session_id TEXT,message_id TEXT,data TEXT);
            INSERT INTO message VALUES('m','s',1,'{"role":"user"}');
            INSERT INTO part VALUES('p','s','m','{"type":"text","text":"before"}');
            INSERT INTO part VALUES('q','s','m','{"type":"reasoning","text":"hidden"}');
            CREATE TABLE session_v2(id TEXT,directory TEXT,time_updated INTEGER,parent_id TEXT,time_archived INTEGER);
            CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,seq INTEGER,data TEXT);
            CREATE TABLE session_part(message_id TEXT,session_id TEXT,type TEXT,ordinal INTEGER,data TEXT);
            INSERT INTO session_message VALUES('m','s','user',1,'{"text":"after"}');
            INSERT INTO session_message VALUES('n','s','assistant',2,'{}');
            INSERT INTO session_part VALUES('n','s','text',1,'{"type":"text","text":"done"}');
            INSERT INTO session_part VALUES('n','s','reasoning',2,'{"text":"hidden"}');
        "#).unwrap();
        let native = super::super::normalize_codex_session_cwd(cwd.to_str().unwrap());
        db.execute("INSERT INTO session VALUES('s',?,200)", [&native])
            .unwrap();
        db.execute(
            "INSERT INTO session_v2 VALUES('s',?,300,NULL,NULL)",
            [native.replace('\\', "/")],
        )
        .unwrap();
        db.execute_batch("ALTER TABLE session_v2 ADD COLUMN title TEXT DEFAULT 'Fix latency'")
            .unwrap();
        drop(db);
        let before = fs::read(&file).unwrap();
        let rows = list(&cfg, &cwd, "opencode");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["preview"], "after");
        assert_eq!(rows[0]["title"], "Fix latency");
        assert_eq!(rows[1]["title_source"], "first_user");
        let found = execute(&cfg, &cwd, &["list", "opencode", "latency"]).unwrap();
        assert_eq!(found["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(found["conversations"][0]["id"], rows[0]["id"]);
        let read = execute(&cfg, &cwd, &["read", rows[0]["id"].as_str().unwrap()]).unwrap();
        assert_eq!(read["messages"][1]["text"], "done");
        assert!(!read.to_string().contains("hidden"));
        assert!(list(&cfg, home, "opencode").is_empty());
        assert_eq!(fs::read(&file).unwrap(), before);

        for source in ["mimocode", "kilo"] {
            let path = home.join(format!(".local/share/{source}/{source}.db"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::copy(&file, &path).unwrap();
            let db = rusqlite::Connection::open(path).unwrap();
            db.execute_batch("DROP TABLE session_v2; ALTER TABLE message ADD COLUMN agent_id TEXT DEFAULT 'main'").unwrap();
            if source == "mimocode" {
                db.execute_batch(
                    r#"INSERT INTO message VALUES('agent','s',2,'{"role":"user"}','child');
                INSERT INTO part VALUES('a','s','agent','{"type":"text","text":"hidden"}');"#,
                )
                .unwrap();
            }
            let read = one(&cfg, &cwd, source);
            assert_eq!(read["messages"].as_array().unwrap().len(), 1);
            assert_eq!(read["messages"][0]["text"], "before");
            assert!(list(&cfg, home, source).is_empty());
        }
        let file = home.join(".gemini/antigravity/conversation_summaries.db");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE conversation_summaries(conversation_id TEXT,workspace_uris TEXT);",
        )
        .unwrap();
        let uri = reqwest::Url::from_directory_path(&cwd).unwrap();
        db.execute(
            "INSERT INTO conversation_summaries VALUES('a',?),('b',?),('../bad',?)",
            [
                json!([uri.as_str()]).to_string(),
                json!([uri.as_str(), "file:///elsewhere"]).to_string(),
                json!([uri.as_str()]).to_string(),
            ],
        )
        .unwrap();
        for name in ["a", "b", "c"] {
            let prefix = format!(
                ".gemini/antigravity/brain/{name}/.system_generated/logs/chunks/transcript"
            );
            history(
                home,
                &format!("{prefix}/chunk_2.jsonl"),
                &[
                    json!({"type":"USER_INPUT","source":"USER_EXPLICIT","content":"<USER_REQUEST>task</USER_REQUEST>hidden"}),
                ],
            );
            history(
                home,
                &format!("{prefix}/chunk_10.jsonl"),
                &[json!({"type":"PLANNER_RESPONSE","source":"MODEL","content":"answer"})],
            );
        }
        let read = one(&cfg, &cwd, "antigravity");
        assert_eq!(read["messages"][0]["text"], "task");
        db.execute_batch(
            "ALTER TABLE conversation_summaries ADD COLUMN title TEXT DEFAULT 'My AGY task'",
        )
        .unwrap();
        assert_eq!(one(&cfg, &cwd, "antigravity")["title"], "My AGY task");
        assert_eq!(read["messages"][1]["text"], "answer");
        assert!(list(&cfg, home, "antigravity").is_empty());
    });
}

#[test]
fn separate_project_indexes_exclude_children_and_other_workspaces() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        history(
            home,
            ".kimi-code/session_index.jsonl",
            &[json!({"sessionId":"session_a","workDir":cwd})],
        );
        history(
            home,
            ".kimi-code/sessions/p/session_a/state.json",
            &[json!({"title":"Build a parser","agents":{"primary":{"type":"main"}}})],
        );
        let events = [
            json!({"type":"context.append_message","message":{"origin":{"kind":"user"},"role":"user","content":"continue"}}),
            json!({"type":"context.append_message","message":{"origin":{"kind":"system"},"role":"user","content":"hidden"}}),
            json!({"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"well "}}}),
            json!({"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"done"}}}),
        ];
        history(
            home,
            ".kimi-code/sessions/p/session_a/agents/primary/wire.jsonl",
            &events,
        );
        history(
            home,
            ".kimi-code/sessions/p/session_a/agents/child/wire.jsonl",
            &events,
        );
        let result = one(&cfg, &cwd, "kimicode");
        assert_eq!(result["title"], "Build a parser");
        assert_eq!(result["messages"][1]["text"], "well done");
        assert!(list(&cfg, home, "kimicode").is_empty());
        history(
            home,
            ".grok/sessions/x/summary.json",
            &[json!({"info":{"cwd":cwd}})],
        );
        history(
            home,
            ".grok/sessions/x/chat_history.jsonl",
            &[json!({"type":"user","content":"continue"})],
        );
        assert_eq!(
            one(&cfg, &cwd, "grok-build")["messages"][0]["text"],
            "continue"
        );
        history(
            home,
            ".grok/agent-host/projects/p/agent-transcripts/x/x.jsonl",
            &[json!({"role":"user","message":{"content":"continue"}})],
        );
        let meta = ".grok/agent-host/sessions/x/meta.json";
        history(
            home,
            meta,
            &[json!({"sessionId":"x","workspacePaths":[cwd,home]})],
        );
        assert_eq!(list(&cfg, &cwd, "grok-build").len(), 1);
        history(
            home,
            meta,
            &[json!({"sessionId":"x","workspacePaths":[cwd]})],
        );
        assert_eq!(list(&cfg, &cwd, "grok-build").len(), 2);
        assert!(list(&cfg, home, "grok-build").is_empty());
        let db = home.join(".hermes/state.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(db).unwrap();
        db.execute_batch(r#"
            CREATE TABLE sessions(id TEXT, model_config TEXT, started_at REAL, hidden INTEGER);
            CREATE TABLE messages(id INTEGER, session_id TEXT, role TEXT, content TEXT, timestamp REAL, active INTEGER, display_metadata TEXT);
            INSERT INTO messages VALUES(1,'s','user','continue',1,1,NULL),
                (2,'s','assistant','hidden',2,0,NULL),
                (3,'s','assistant','hidden',3,1,'{"model_only":true}'),
                (4,'h','user','hidden',4,1,NULL);
        "#).unwrap();
        db.execute(
            "INSERT INTO sessions VALUES ('s',?1,1,0),('h',?1,2,1)",
            [json!({"cwd":cwd}).to_string()],
        )
        .unwrap();
        let result = one(&cfg, &cwd, "hermes");
        assert_eq!(result["messages"][0]["text"], "continue");
        assert!(!result.to_string().contains("hidden"));
        assert!(list(&cfg, home, "hermes").is_empty());
    });
}

#[test]
fn t3_uses_worktree_and_visible_projection_only() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let path = home.join(".t3/userdata/statev2.sqlite");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(r#"
          CREATE TABLE projection_projects(project_id TEXT,workspace_root TEXT,deleted_at TEXT,archived_at TEXT);
          CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT,project_id TEXT,updated_at TEXT,deleted_at TEXT,archived_at TEXT,payload_json TEXT);
          CREATE TABLE orchestration_v2_projection_messages(message_id TEXT,thread_id TEXT,role TEXT,created_at TEXT,streaming INTEGER,payload_json TEXT);
          INSERT INTO orchestration_v2_projection_messages VALUES
            ('1','t','user','1',0,'{"text":"task","attachments":[{"name":"hidden"}]}'),
            ('2','t','assistant','2',0,'{"text":"done"}'),
            ('3','t','user','3',0,'{"text":"hidden","workflowScript":true}'),
            ('4','t','assistant','4',1,'{"text":"hidden"}');
        "#).unwrap();
        db.execute(
            "INSERT INTO projection_projects VALUES('p',?,NULL,NULL)",
            [home.to_str().unwrap()],
        )
        .unwrap();
        db.execute("INSERT INTO orchestration_v2_projection_threads VALUES('t','p','2026-01-01T00:00:00.000Z',NULL,NULL,?)",[json!({"worktreePath":cwd,"title":"Branch review"}).to_string()]).unwrap();
        assert!(list(&cfg, home, "t3-code").is_empty());
        let page = one(&cfg, &cwd, "t3-code");
        assert_eq!(page["title"], "Branch review");
        assert_eq!(page["messages"][1]["text"], "done");
        assert!(!page.to_string().contains("hidden"));
        db.execute(
            "UPDATE orchestration_v2_projection_threads SET archived_at='now'",
            [],
        )
        .unwrap();
        assert!(list(&cfg, &cwd, "t3-code").is_empty());
    });
}

#[test]
fn vibe_metadata_and_muse_retained_frames() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        history(
            home,
            ".vibe/logs/session/x/meta.json",
            &[json!({"environment":{"working_directory":cwd}})],
        );
        history(
            home,
            ".vibe/logs/session/x/messages.jsonl",
            &[
                json!({"role":"user","content":"task"}),
                json!({"role":"assistant","content":"done","tool_calls":["hidden"]}),
            ],
        );
        let event = json!({"payload_type":"runtime.session","payload":{"event":{"kind":"assistant_message_committed","text":"done"}}});
        history(
            home,
            ".local/share/muse/sessions/2026/01/02/x/session.jsonl",
            &[
                json!({"payload_type":"runtime.session.metadata","payload":{"record":{"workspace_root":cwd}}}),
                json!({"payload_type":"runtime.user_intent.accepted","payload":{"refill_blocks":[{"kind":"text","text":"task"}]}}),
                json!({"payload_type":"runtime.session","payload":{"event":{"kind":"started","prompt":"task"}}}),
                json!({"children":[{"record_json":event.to_string()}]}),
            ],
        );
        for source in ["mistral-vibe", "muse-code"] {
            assert!(list(&cfg, home, source).is_empty());
            let page = one(&cfg, &cwd, source);
            assert_eq!(page["messages"][0]["text"], "task");
            assert_eq!(page["messages"][1]["text"], "done");
            assert!(!page.to_string().contains("hidden"));
        }
    });
}

#[test]
fn goose_and_continue_require_project_and_visible_messages() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        history(
            home,
            ".continue/sessions/a.json",
            &[json!({
                "workspaceDirectory":cwd,
                "title":"Pending review",
                "history":[
                    {"message":{"role":"system","content":"hidden"}},
                    {"message":{"role":"user","content":"task"},"contextItems":["hidden"]},
                    {"message":{"role":"assistant","content":"done"}}
                ]
            })],
        );
        let path = home.join(".local/share/goose/sessions/sessions.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(r#"
            CREATE TABLE sessions(id TEXT,working_dir TEXT,updated_at TEXT,session_type TEXT,archived_at TEXT);
            CREATE TABLE messages(id INTEGER,session_id TEXT,role TEXT,created_timestamp INTEGER,content_json TEXT,metadata_json TEXT);
            INSERT INTO messages VALUES
              (1,'s','user',1,'[{"type":"text","text":"task"}]',NULL),
              (2,'s','assistant',2,'[{"type":"text","text":"hidden"}]','{"userVisible":false}'),
              (3,'s','assistant',3,'[{"type":"text","text":"done"},{"type":"toolRequest","text":"hidden"}]','{}');
        "#).unwrap();
        db.execute(
            "INSERT INTO sessions VALUES('s',?,datetime('now'),'user',NULL)",
            [cwd.to_str().unwrap()],
        )
        .unwrap();
        db.execute_batch("ALTER TABLE sessions ADD COLUMN name TEXT DEFAULT 'Pending review'")
            .unwrap();
        for source in ["goose", "continue"] {
            let page = one(&cfg, &cwd, source);
            assert_eq!(page["title"], "Pending review");
            assert_eq!(page["messages"][0]["text"], "task");
            assert_eq!(page["messages"][1]["text"], "done");
            assert!(!page.to_string().contains("hidden"));
            assert!(list(&cfg, home, source).is_empty());
        }
    });
}

#[test]
fn inherited_workbuddy_environment_does_not_alias_other_editions() {
    let home = Path::new("home");
    for folder in [".workbuddy", ".workbuddy-ai", ".codebuddy"] {
        for source in ["workbuddy", "workbuddy-ai", "codebuddy"] {
            assert_eq!(
                files::buddy_home(
                    home,
                    source,
                    Some(home.join(folder)),
                    Some(home.join(folder))
                ),
                home.join(format!(".{source}"))
            );
        }
    }
}

#[test]
fn large_logs_preserve_first_and_latest_requests_without_loading_tool_results() {
    with_temp_home(|home| {
        let (cwd, cfg) = fixture(home);
        let first = json!({"type":"message","role":"user","cwd":cwd,"content":"earliest"});
        let last = json!({"type":"message","role":"assistant","cwd":cwd,"content":"last <thinking>hidden</thinking> email: mock@example.invalid"});
        let path = home.join(".workbuddy/projects/p/task.jsonl");
        write(
            &path,
            &format!("{first}\n{}\n{last}\n{{", "x".repeat(9 * 1024 * 1024)),
        );
        let page = one(&cfg, &cwd, "workbuddy");
        assert_eq!(page["messages"][0]["text"], "earliest");
        assert_eq!(page["messages"][1]["text"], "last  email: [redacted]");
        assert_eq!(page["truncated"], true);
        let search = execute(&cfg, &cwd, &["search", "workbuddy", "last"]).unwrap();
        assert_eq!(search["limited"], true);
        assert_eq!(search["conversations"][0]["id"], page["id"]);
        let id = page["id"].as_str().unwrap();
        let foreign =
            json!({"type":"message","role":"user","cwd":home,"content":"other workspace"});
        write(&path, &format!("{first}\n{foreign}\n{last}"));
        assert!(execute(&cfg, &cwd, &["read", id]).is_err());
        assert!(
            execute(&cfg, &cwd, &["search", "workbuddy", "other"]).unwrap()["conversations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn installed_skill_points_at_local_profile_and_dispatches_workbuddy_commands() {
    with_temp_home(|home| {
        let (cwd, _) = fixture(home);
        let cfg = crate::config::default_config_path();
        assert!(cfg.starts_with(home));
        let mut config = crate::config::default_config();
        config.configure_session_skill = true;
        crate::config::write_config_to_path(&cfg, &config).unwrap();
        history(
            home,
            ".workbuddy/projects/repo/a.jsonl",
            &[json!({"type":"message","role":"user","cwd":cwd,"content":"task"})],
        );
        let text =
            super::super::builtin_skill_content(super::super::BuiltinSkill::Session).unwrap();
        let params: Value = serde_json::from_str(
            text.split_once("```json")
                .unwrap()
                .1
                .split_once("```")
                .unwrap()
                .0,
        )
        .unwrap();
        assert_eq!(
            params["executable"],
            json!(std::env::current_exe().unwrap())
        );
        assert_eq!(params["sources"], json!(&*SOURCES));
        assert_eq!(
            params["title"],
            json!(["session", "list", "SOURCE", "TITLE"])
        );
        if cfg!(debug_assertions) {
            assert_eq!(params["env"]["CONST_API_CLIENT_CONFIG_PATH"], json!(cfg));
        }
        let invoke = |command: &str, arg: &str| {
            let args = params[command].as_array().unwrap();
            assert_eq!(args[0], "session");
            execute(&cfg, &cwd, &[args[1].as_str().unwrap(), arg])
        };
        let items = invoke("list", "workbuddy").unwrap();
        let id = items["conversations"][0]["id"].as_str().unwrap();
        assert_eq!(invoke("read", id).unwrap()["messages"][0]["text"], "task");
        config.configure_session_skill = false;
        crate::config::write_config_to_path(&cfg, &config).unwrap();
        assert_eq!(invoke("read", id).unwrap()["messages"][0]["text"], "task");
    });
}
