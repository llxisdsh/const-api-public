use super::super::{
    agent_override, codex_home, terminal_agent_config_path, test_home_active,
    tool_home_override_or_default,
};
use super::{
    Project, Scan, Transcript, clean_title, home_dir,
    records::{Reader, content},
    sqlite::CodexThreads,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

const MAX_FILES: usize = 512;
const MAX_LINE: u64 = 2 * 1024 * 1024;
const MAX_DOCUMENT: u64 = 16 * 1024 * 1024;
const HEAD: u64 = 128 * 1024;
const TAIL: u64 = 6 * 1024 * 1024;

pub(super) fn regular(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

pub(super) fn modified(path: &Path) -> u64 {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |t| t.as_millis() as u64)
}

pub(super) fn buddy_home(
    home: &Path,
    source: &str,
    workbuddy: Option<PathBuf>,
    codebuddy: Option<PathBuf>,
) -> PathBuf {
    let default = home.join(format!(".{source}"));
    let dir = match source {
        "codebuddy" => codebuddy.filter(|p| Some(p) != workbuddy.as_ref()),
        "workbuddy-ai" => workbuddy.filter(|p| p.ends_with(".workbuddy-ai")),
        _ => workbuddy,
    };
    dir.filter(|p| {
        ![".workbuddy", ".workbuddy-ai", ".codebuddy"]
            .iter()
            .any(|name| p.ends_with(name) && &name[1..] != source)
    })
    .unwrap_or(default)
}

fn roots(source: &str) -> Result<Vec<(PathBuf, usize)>> {
    let dir = |key: &str, default: &str| tool_home_override_or_default(key, default);
    let home = home_dir();
    let only = match source {
        "codex" => (codex_home().join("sessions"), 3),
        "claude" => (dir("CLAUDE_CONFIG_DIR", ".claude").join("projects"), 1),
        "openclaude" => (
            dir("OPENCLAUDE_CONFIG_DIR", ".openclaude").join("projects"),
            1,
        ),
        // WorkBuddy's child shells also inherit CodeBuddy variables. Do not map
        // one installation to all three history sources when those variables exist.
        "codebuddy" | "workbuddy" | "workbuddy-ai" => {
            let root = buddy_home(
                &home,
                source,
                agent_override("WORKBUDDY_CONFIG_DIR"),
                agent_override("CODEBUDDY_CONFIG_DIR"),
            );
            (root.join("projects"), 1)
        }
        "qoder" | "qoder-cn" => (
            super::super::qoder_settings_path(source)?.with_file_name("projects"),
            1,
        ),
        "qwencode" => (dir("QWEN_HOME", ".qwen").join("projects"), 2),
        "copilot" => (dir("COPILOT_HOME", ".copilot").join("session-state"), 1),
        "gemini" => (home.join(".gemini/tmp"), 2),
        "pi" => (dir("PI_CODING_AGENT_DIR", ".pi/agent").join("sessions"), 1),
        "omp" | "prime-agent" => (
            terminal_agent_config_path(source)?.with_file_name("sessions"),
            1,
        ),
        "openclaw" => (dir("OPENCLAW_STATE_DIR", ".openclaw").join("agents"), 2),
        "droid" => {
            return Ok(vec![
                (home.join(".factory/sessions"), 1),
                (home.join(".factory/projects"), 1),
            ]);
        }
        "continue" => (
            agent_override("CONTINUE_GLOBAL_DIR")
                .unwrap_or_else(|| dir("CONTINUE_HOME", ".continue"))
                .join("sessions"),
            0,
        ),
        "mistral-vibe" => (dir("VIBE_HOME", ".vibe").join("logs/session"), 1),
        "muse-code" => (
            dir("XDG_DATA_HOME", ".local/share").join("muse/sessions"),
            4,
        ),
        "kimicode" => (dir("KIMI_CODE_HOME", ".kimi-code").join("sessions"), 4),
        "grok-build" => {
            let home = dir("GROK_HOME", ".grok");
            return Ok(vec![
                (home.join("sessions"), 2),
                (home.join("agent-host/projects"), 3),
                (home.join("agent-host-daemon/projects"), 3),
            ]);
        }
        "jcode" => (dir("JCODE_HOME", ".jcode").join("sessions"), 1),
        "cline" => {
            let base = agent_override("CLINE_DATA_DIR")
                .unwrap_or_else(|| dir("CLINE_DIR", ".cline").join("data"));
            (
                agent_override("CLINE_SESSION_DATA_DIR").unwrap_or_else(|| base.join("sessions")),
                1,
            )
        }
        "deepseek-harness" => (dir("DSH_HOME", ".dsh").join("sessions"), 2),
        _ => unreachable!("non-file session source"),
    };
    Ok(vec![only])
}

fn eligible(source: &str, path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let parent = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str());
    let jsonl = name.ends_with(".jsonl");
    match source {
        "codex" => name.starts_with("rollout-") && jsonl,
        "gemini" => parent == Some("chats") && (jsonl || name.ends_with(".json")),
        "qwencode" => parent == Some("chats") && jsonl,
        "jcode" => name.starts_with("session_") && name.ends_with(".json"),
        "cline" => {
            name.ends_with(".messages.json") && name.strip_suffix(".messages.json") == parent
        }
        "kimicode" => {
            name == "wire.jsonl"
                && path
                    .ancestors()
                    .nth(2)
                    .is_some_and(|p| p.ends_with("agents"))
        }
        "grok-build" => {
            name == "chat_history.jsonl"
                || (jsonl
                    && name.strip_suffix(".jsonl") == parent
                    && path
                        .ancestors()
                        .nth(2)
                        .is_some_and(|p| p.ends_with("agent-transcripts")))
        }
        "continue" => name.ends_with(".json") && name != "sessions.json",
        "mistral-vibe" => name == "messages.jsonl",
        "muse-code" => name == "session.jsonl",
        "copilot" => name == "events.jsonl",
        "openclaw" => jsonl && parent == Some("sessions"),
        "deepseek-harness" => name == "session.jsonl" || (name.starts_with("session.v") && jsonl),
        _ => jsonl && !name.starts_with("agent-"),
    }
}

fn collect(root: &Path, depth: usize, source: &str, files: &mut Vec<(u64, PathBuf)>) -> Result<()> {
    let Some(meta) = root.symlink_metadata().ok() else {
        return Ok(());
    };
    if !meta.is_dir() {
        return Ok(());
    }
    for item in fs::read_dir(root)? {
        let item = item?;
        let kind = item.file_type()?;
        let path = item.path();
        if kind.is_dir() && depth > 0 {
            if matches!(
                item.file_name().to_str(),
                Some("cloud" | "subagents" | ".git")
            ) {
                continue;
            }
            collect(&path, depth - 1, source, files)?;
        } else if kind.is_file() && eligible(source, &path) {
            files.push((modified(&path), path));
        }
    }
    Ok(())
}

pub(super) fn scan(scan: &mut Scan<'_>, source: &str) -> Result<()> {
    let mut files = Vec::new();
    for (root, depth) in roots(source)? {
        ensure!(
            root.is_absolute(),
            "Only local absolute history roots are supported"
        );
        collect(&root, depth, source, &mut files)?;
    }
    if files.is_empty() {
        return Ok(());
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let (threads, names) = if source == "codex" {
        let names = codex_names(&mut scan.limited).unwrap_or_else(|_| {
            scan.limited = true;
            HashMap::new()
        });
        (CodexThreads::open()?, names)
    } else {
        (None, HashMap::new())
    };
    let kimi = if source == "kimicode" {
        Some(kimi_sessions(&scan.project)?)
    } else {
        None
    };
    scan.limited |= files.len() > MAX_FILES;
    let active_id = match source {
        "codex" if !test_home_active() => std::env::var("CODEX_THREAD_ID").ok(),
        "claude" if !test_home_active() => std::env::var("CLAUDE_CODE_SESSION_ID").ok(),
        _ => None,
    }
    .filter(|id| !id.is_empty());
    let previous = scan.rows.len();
    let mut bytes = 0;
    for (mtime, path) in files.into_iter().take(MAX_FILES) {
        let id = scan.project.id(source, &path, "");
        if !scan.wants(&id) {
            continue;
        }
        if (scan.query.recent_only() && scan.rows.len() >= previous + super::LIST_LIMIT)
            || bytes >= super::SOURCE_BYTES
        {
            scan.limited = true;
            break;
        }
        let preview = scan.query.preview();
        let history = if path.extension().is_some_and(|ext| ext == "json") {
            document(&scan.project, source, &path, &mut bytes)
        } else {
            let mut state = Reader::default();
            state.active_id = active_id.clone();
            if matches!(source, "kimicode" | "grok-build" | "mistral-vibe") {
                match matches_sidecar(
                    &scan.project,
                    &path,
                    kimi.as_ref(),
                    &mut bytes,
                    &mut state.history,
                ) {
                    Ok(true) => state.scoped = true,
                    Ok(false) => continue,
                    Err(_) => {
                        scan.limited = true;
                        continue;
                    }
                }
            }
            read_lines(
                &path,
                &mut state,
                preview,
                &mut bytes,
                &scan.project,
                source,
            )
            .and_then(|accepted| {
                if !accepted {
                    return Ok(None);
                }
                if let Some(key) = state.codex_id.take() {
                    if let Some(db) = &threads
                        && !db.apply(&scan.project, &path, &key, &mut state)?
                    {
                        return Ok(None);
                    }
                    if !state.paginated && state.history.title.is_none() {
                        state.history.title = names.get(&key).cloned();
                    }
                }
                if source == "copilot" {
                    state.history.title = copilot_title(&scan.project, &path, &mut bytes);
                }
                Ok(Some(state.finish()))
            })
        };
        match history {
            Ok(Some(history)) => {
                scan.add(id, mtime, history)?;
            }
            Ok(None) => {}
            Err(_) => scan.limited = true,
        }
    }
    Ok(())
}

// Legacy Codex renames are append-only and can change without touching the rollout.
fn codex_names(limited: &mut bool) -> Result<HashMap<String, String>> {
    let path = codex_home().join("session_index.jsonl");
    let mut names = HashMap::new();
    if !regular(&path) {
        return Ok(names);
    }
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size > MAX_DOCUMENT {
        *limited = true;
        file.seek(SeekFrom::Start(size - MAX_DOCUMENT))?;
    }
    let mut raw = Vec::new();
    file.take(MAX_DOCUMENT).read_to_end(&mut raw)?;
    for line in raw
        .split(|&c| c == b'\n')
        .skip(usize::from(size > MAX_DOCUMENT))
    {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let (Some(id), Some(name)) = (entry["id"].as_str(), entry["thread_name"].as_str()) {
            if let Some(name) = clean_title(name) {
                names.insert(id.to_owned(), name);
            } else {
                names.remove(id);
            }
        }
    }
    Ok(names)
}

fn copilot_title(project: &Project, path: &Path, bytes: &mut u64) -> Option<String> {
    let path = path.with_file_name("workspace.yaml");
    if !regular(&path) {
        return None;
    }
    let mut raw = Vec::new();
    File::open(path)
        .ok()?
        .take(HEAD + 1)
        .read_to_end(&mut raw)
        .ok()?;
    *bytes += raw.len() as u64;
    if raw.len() as u64 > HEAD {
        return None;
    }
    let doc = serde_yaml::from_slice::<Value>(&raw).ok()?;
    if !project.matches(doc["cwd"].as_str()?) {
        return None;
    }
    doc["name"]
        .as_str()
        .and_then(clean_title)
        .or_else(|| doc["summary"].as_str().and_then(clean_title))
}

// The index is a membership check only. Never use embedded paths to open a file.
type SessionIds = std::collections::HashSet<String>;
fn kimi_sessions(project: &Project) -> Result<SessionIds> {
    let path =
        tool_home_override_or_default("KIMI_CODE_HOME", ".kimi-code").join("session_index.jsonl");
    ensure!(regular(&path), "Missing Kimi session index");
    let mut raw = Vec::new();
    File::open(path)?
        .take(MAX_DOCUMENT + 1)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() as u64 <= MAX_DOCUMENT, "Kimi index too large");
    let mut ids = SessionIds::new();
    for line in raw.split(|&c| c == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(id) = row["sessionId"].as_str() {
            if row["workDir"]
                .as_str()
                .is_some_and(|dir| project.matches(dir))
            {
                ids.insert(id.to_owned());
            } else {
                ids.remove(id);
            }
        }
    }
    Ok(ids)
}

fn matches_sidecar(
    project: &Project,
    path: &Path,
    kimi: Option<&SessionIds>,
    bytes: &mut u64,
    history: &mut Transcript,
) -> Result<bool> {
    if let Some(ids) = kimi {
        let dir = path
            .ancestors()
            .nth(3)
            .context("Missing Kimi session directory")?;
        if !dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|id| ids.contains(id))
        {
            return Ok(false);
        }
        let state = read_document(&dir.join("state.json"), bytes)?;
        history.title = state["title"].as_str().and_then(clean_title);
        let primary = state["agents"]
            .as_object()
            .and_then(|agents| {
                agents
                    .iter()
                    .find(|(_, a)| a["type"] == "main" && a["parentAgentId"].is_null())
            })
            .map_or("main", |(k, _)| k.as_str());
        return Ok(path
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            == Some(primary));
    }
    if path.ends_with("messages.jsonl") {
        let meta = read_document(&path.with_file_name("meta.json"), bytes)?;
        history.title = meta["title"].as_str().and_then(clean_title);
        return Ok(meta["environment"]["working_directory"]
            .as_str()
            .is_some_and(|dir| project.matches(dir)));
    }
    if path.ends_with("chat_history.jsonl") {
        let meta = read_document(&path.with_file_name("summary.json"), bytes)?;
        history.title = meta["generated_title"].as_str().and_then(clean_title);
        return Ok(meta["info"]["cwd"]
            .as_str()
            .is_some_and(|dir| project.matches(dir)));
    }
    let host = path
        .ancestors()
        .nth(5)
        .context("Missing Grok host directory")?;
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("Missing Grok ID")?;
    let dir = host.join("sessions").join(id);
    if !dir
        .ancestors()
        .take(2)
        .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
    {
        return Ok(false);
    }
    let meta = read_document(&dir.join("meta.json"), bytes)?;
    history.title = meta["title"].as_str().and_then(clean_title);
    Ok(meta["sessionId"] == id
        && matches!(meta["workspacePaths"].as_array().map(Vec::as_slice),
        Some([path]) if path.as_str().is_some_and(|s| project.matches(s))))
}

fn read_document(path: &Path, bytes: &mut u64) -> Result<Value> {
    ensure!(regular(path), "Expected a regular session document");
    let mut raw = Vec::new();
    File::open(path)?
        .take(MAX_DOCUMENT + 1)
        .read_to_end(&mut raw)?;
    *bytes += raw.len() as u64;
    ensure!(
        raw.len() as u64 <= MAX_DOCUMENT,
        "Session document too large"
    );
    Ok(serde_json::from_slice(&raw)?)
}

fn document(
    project: &Project,
    source: &str,
    path: &Path,
    bytes: &mut u64,
) -> Result<Option<Transcript>> {
    let mut state = Reader::default();
    if source == "cline" {
        let meta = read_document(&path.with_extension("").with_extension("json"), bytes)?;
        if !meta["cwd"]
            .as_str()
            .or(meta["workspace_root"].as_str())
            .is_some_and(|s| project.matches(s))
        {
            return Ok(None);
        }
        state.history.title = meta["title"].as_str().and_then(clean_title);
    }
    let doc = read_document(path, bytes)?;
    match source {
        "continue" => {
            if !doc["workspaceDirectory"]
                .as_str()
                .is_some_and(|dir| project.matches(dir))
            {
                return Ok(None);
            }
            let mut history = Transcript::default();
            history.title = doc["title"].as_str().and_then(clean_title);
            for item in doc["history"]
                .as_array()
                .context("Missing Continue history")?
            {
                let msg = &item["message"];
                history.push(
                    msg["role"].as_str().unwrap_or_default(),
                    &content(&msg["content"]),
                );
            }
            return Ok(Some(history));
        }
        "gemini" if doc["projectHash"] != project.hash => return Ok(None),
        "jcode"
            if !doc["working_dir"]
                .as_str()
                .or(doc["working_directory"].as_str())
                .is_some_and(|p| project.matches(p)) =>
        {
            return Ok(None);
        }
        _ => {}
    }
    if source == "gemini" {
        state.history.title = doc["summary"].as_str().and_then(clean_title);
    } else if source == "jcode" {
        state.history.title = doc["custom_title"]
            .as_str()
            .and_then(clean_title)
            .or_else(|| doc["title"].as_str().and_then(clean_title));
    }
    state.scoped = true;
    for msg in doc["messages"].as_array().context("Missing messages")? {
        if source == "gemini" {
            if !state.consume(project, source, msg, false) {
                return Ok(None);
            }
        } else if !matches!(
            msg["display_role"].as_str(),
            Some("system" | "background_task")
        ) {
            state.history.push(
                msg["role"].as_str().unwrap_or_default(),
                &content(&msg["content"]),
            );
        }
    }
    Ok(Some(state.finish()))
}

// Inspect the metadata and first prompt, then seek to the tail of large logs.
// Bound allocations even when one tool result is a multi-megabyte single JSON line.
pub(super) fn read_lines(
    path: &Path,
    state: &mut Reader,
    preview: bool,
    bytes: &mut u64,
    project: &Project,
    source: &str,
) -> Result<bool> {
    ensure!(regular(path), "Expected a regular transcript");
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut pos = 0;
    let mut jumped = false;
    // Appended names can follow a large tool result. Keep list reads to a short
    // head and tail even for very large transcripts.
    let appended_titles = matches!(
        source,
        "claude"
            | "openclaude"
            | "qoder"
            | "qoder-cn"
            | "qwencode"
            | "workbuddy"
            | "workbuddy-ai"
            | "codebuddy"
            | "pi"
            | "omp"
            | "prime-agent"
            | "openclaw"
            | "gemini"
            | "deepseek-harness"
    );
    let tail = if preview && appended_titles {
        HEAD
    } else {
        TAIL
    };
    while pos < size {
        if *bytes >= super::SOURCE_BYTES {
            state.history.truncated = true;
            break;
        }
        if !jumped && pos >= HEAD {
            if !state.scoped {
                return Ok(false);
            }
            if size - pos > tail {
                state.history.truncated = true;
                reader.seek(SeekFrom::Start(size - tail))?;
                let skipped = reader.by_ref().take(tail).skip_until(b'\n')? as u64;
                *bytes += skipped;
                pos = size - tail + skipped;
                jumped = true;
                continue;
            }
        }
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE.min(size - pos))
            .read_until(b'\n', &mut line)? as u64;
        if n == 0 {
            break;
        }
        *bytes += n;
        pos += n;
        if n == MAX_LINE && !line.ends_with(b"\n") {
            state.history.truncated = true;
            // Jump directly over huge tool results. Otherwise skip only the rest of this line.
            if !jumped && size - pos > tail {
                continue;
            }
            let skipped = reader.by_ref().take(size - pos).skip_until(b'\n')? as u64;
            *bytes += skipped;
            pos += skipped;
            continue;
        }
        // A live append can end halfway through a record.
        let Ok(row) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if !state.consume(project, source, &row, preview) {
            return Ok(false);
        }
        if preview && !appended_titles && state.has_request() {
            break;
        }
    }
    Ok(state.scoped)
}
