use super::super::{agent_override, codex_active_sqlite_home, codex_home, sqlite_table_columns};
use super::{
    Project, Scan, Transcript, clean_title, files, home_dir,
    records::{self, Reader},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

fn database(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(250))?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(db)
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )?)
}

// Only select known display fields. Older databases may lack a title column entirely.
fn title_column(columns: &std::collections::HashSet<String>, field: &str) -> String {
    if columns.contains(field) {
        format!(
            "CASE WHEN typeof({field})='text' AND length(CAST({field} AS BLOB))<=4096 THEN {field} END"
        )
    } else {
        "NULL".to_owned()
    }
}

// Look up only IDs obtained from a project-matched rollout. The state index can
// disambiguate reverted segments but must never supply a path for us to open.
pub(super) struct CodexThreads {
    db: Connection,
    query: String,
}

impl CodexThreads {
    pub(super) fn open() -> Result<Option<Self>> {
        let path = codex_active_sqlite_home(&codex_home())?.join("state_5.sqlite");
        if !files::regular(&path) {
            return Ok(None);
        }
        let db = database(&path)?;
        let columns = sqlite_table_columns(&db, "threads")?;
        if !columns.contains("id") {
            return Ok(None);
        }
        let field = |key: &'static str| if columns.contains(key) { key } else { "NULL" };
        let query = format!(
            "SELECT {}, {}, {}, {}, {}, {} FROM threads WHERE id=?1",
            field("rollout_path"),
            field("cwd"),
            field("history_mode"),
            title_column(&columns, "name"),
            title_column(&columns, "title"),
            if columns.contains("first_user_message") && columns.contains("title") {
                "title IS first_user_message"
            } else {
                "0"
            },
        );
        Ok(Some(Self { db, query }))
    }

    pub(super) fn apply(
        &self,
        project: &Project,
        path: &Path,
        key: &str,
        reader: &mut Reader,
    ) -> Result<bool> {
        let row = self
            .db
            .prepare_cached(&self.query)?
            .query_row([key], |r| {
                let current = r.get_ref(0)?.as_str_or_null()?.is_none_or(|active| {
                    active.is_empty() || Path::new(active).file_name() == path.file_name()
                });
                let scoped = r
                    .get_ref(1)?
                    .as_str_or_null()?
                    .is_none_or(|cwd| cwd.is_empty() || project.matches(cwd));
                if let Some(mode) = r.get_ref(2)?.as_str_or_null()? {
                    reader.paginated = mode == "paginated";
                }
                let name = r.get_ref(3)?.as_str_or_null()?.and_then(clean_title);
                let title = if reader.paginated || r.get::<_, bool>(5)? {
                    name
                } else {
                    r.get_ref(4)?
                        .as_str_or_null()?
                        .and_then(clean_title)
                        .or(name)
                };
                if let Some(title) = title {
                    reader.history.title = Some(title);
                }
                Ok(current && scoped)
            })
            .optional()?;
        Ok(row.unwrap_or(true))
    }
}

pub(super) fn opencode(scan: &mut Scan<'_>, source: &str) -> Result<()> {
    let default = || {
        agent_override("XDG_DATA_HOME")
            .unwrap_or_else(|| home_dir().join(".local/share"))
            .join(source)
    };
    let root = if source == "mimocode" {
        agent_override("MIMOCODE_HOME")
            .map(|dir| dir.join("data"))
            .unwrap_or_else(default)
    } else {
        default()
    };
    let path = root.join(
        agent_override(&format!("{}_DB", source.to_ascii_uppercase()))
            .unwrap_or_else(|| format!("{source}.db").into()),
    );
    if !path.is_absolute() || !files::regular(&path) {
        return Ok(());
    }
    let db = database(&path)?;
    for (sessions, messages) in [("session_v2", "session_message"), ("session", "message")] {
        if !table(&db, sessions)? || !table(&db, messages)? {
            continue;
        }
        let columns = sqlite_table_columns(&db, sessions)?;
        let title = title_column(&columns, "title");
        let mut sql =
            format!("SELECT id, directory, time_updated, {title} FROM {sessions} WHERE 1=1");
        if columns.contains("parent_id") {
            sql.push_str(" AND parent_id IS NULL");
        }
        if columns.contains("time_archived") {
            sql.push_str(" AND time_archived IS NULL");
        }
        let messages = opencode_message_query(&db, sessions == "session_v2", source)?;
        conversations(scan, &db, &path, source, sessions, &sql, &messages)?;
        if scan.page.is_some() {
            break;
        }
    }
    Ok(())
}

fn opencode_message_query(db: &Connection, v2: bool, source: &str) -> Result<String> {
    // v1 stores all visible text in part. v2 stores user text inline, assistant text
    // in content or as separately ordered session_part records.
    let mut sql = if v2 {
        let mut sql = String::from("SELECT type, data, seq, -1 AS ord FROM session_message
            WHERE session_id=?1 AND type IN ('user','assistant') AND length(CAST(data AS BLOB))<=2097152");
        if table(db, "session_part")? {
            sql.push_str(" UNION ALL SELECT m.type,p.data,m.seq,p.ordinal
                FROM session_message m JOIN session_part p ON m.id=p.message_id AND m.session_id=p.session_id
                WHERE m.session_id=?1 AND m.type='assistant' AND p.type='text' AND length(CAST(p.data AS BLOB))<=2097152");
        }
        sql
    } else {
        String::from(
            "SELECT json_extract(m.data,'$.role'),p.data,m.time_created,p.id
            FROM message m JOIN part p ON m.id=p.message_id AND p.session_id=m.session_id
            WHERE m.session_id=?1 AND json_valid(m.data) AND json_valid(p.data)
            AND json_extract(p.data,'$.type')='text' AND length(CAST(p.data AS BLOB))<=2097152",
        )
    };
    if source == "mimocode"
        && !v2
        && super::super::sqlite_table_columns(db, "message")?.contains("agent_id")
    {
        sql.push_str(" AND m.agent_id='main'");
    }
    Ok(sql)
}

// Session metadata comes first. Only query message content for matching projects.
// All callers project (session ID, absolute directory, updated time in ms, optional title).
fn conversations(
    scan: &mut Scan<'_>,
    db: &Connection,
    path: &Path,
    source: &str,
    namespace: &str,
    sql: &str,
    message_sql: &str,
) -> Result<()> {
    let preview = scan.query.preview();
    let mut stmt = db.prepare(&format!("{sql} ORDER BY 3 DESC LIMIT 2049"))?;
    let mut messages = db.prepare(&format!(
        "{message_sql} {}",
        if preview {
            "ORDER BY 3,4 LIMIT 32"
        } else {
            "ORDER BY 3 DESC,4 DESC LIMIT 501"
        }
    ))?;
    let mut rows = stmt.query([])?;
    let previous = scan.rows.len();
    let mut bytes = 0;
    let mut seen = 0;
    let mut matched = 0;
    while let Some(row) = rows.next()? {
        seen += 1;
        if seen > 2048
            || matched >= 128
            || (scan.query.recent_only() && scan.rows.len() >= previous + super::LIST_LIMIT)
            || bytes >= super::SOURCE_BYTES
        {
            scan.limited = true;
            break;
        }
        if !row
            .get_ref(1)?
            .as_str_or_null()?
            .is_some_and(|s| scan.project.matches(s))
        {
            continue;
        }
        let key = row.get_ref(0)?.as_str()?;
        let id = scan.project.id(source, path, &format!("{namespace}/{key}"));
        if !scan.wants(&id) {
            continue;
        }
        let mut history = Transcript::default();
        history.title = row.get_ref(3)?.as_str_or_null()?.and_then(clean_title);
        if !scan.query.accepts_title(history.title.as_deref()) {
            continue;
        }
        matched += 1;
        let mut parts = Vec::new();
        let mut session_bytes = 0;
        let mut records = messages.query([key])?;
        while let Some(record) = records.next()? {
            let Some(role) = record.get_ref(0)?.as_str_or_null()? else {
                continue;
            };
            let Some(raw) = record.get_ref(1)?.as_str_or_null()? else {
                continue;
            };
            session_bytes += raw.len();
            bytes += raw.len() as u64;
            if session_bytes > 8 * 1024 * 1024
                || bytes > super::SOURCE_BYTES
                || parts.len() == super::MAX_MESSAGES
            {
                history.truncated = true;
                break;
            }
            let text = if source == "t3-code" {
                raw.to_owned()
            } else if source == "goose" {
                let Ok(parts) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                records::content(&parts)
            } else if source == "hermes" {
                if let Some(parts) = raw.strip_prefix("\0json:") {
                    let Ok(parts) = serde_json::from_str::<Value>(parts) else {
                        continue;
                    };
                    records::content(&parts)
                } else {
                    raw.to_owned()
                }
            } else {
                let Ok(data) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                if data["synthetic"] == true || data["ignored"] == true || data["thought"] == true {
                    continue;
                }
                records::content(data.get("content").unwrap_or(&data["text"]))
            };
            if preview {
                history.push(role, &text);
                if history.first.is_some() {
                    break;
                }
            } else {
                parts.push((role.to_owned(), text));
            }
        }
        let omitted_start = !preview && history.truncated;
        for (role, text) in parts.into_iter().rev() {
            history.push(&role, &text)
        }
        if omitted_start {
            history.first = None;
        }
        scan.add(id, row.get::<_, i64>(2)?.max(0) as u64, history)?;
        if scan.page.is_some() {
            break;
        }
    }
    Ok(())
}

pub(super) fn hermes(scan: &mut Scan<'_>) -> Result<()> {
    let mut roots = vec![home_dir().join(".hermes")];
    #[cfg(windows)]
    if let Some(dir) = agent_override("LOCALAPPDATA") {
        roots.push(dir.join("hermes"));
    }
    if let Some(root) = agent_override("HERMES_HOME") {
        roots = vec![root];
    }
    for path in roots
        .into_iter()
        .map(|dir| dir.join("state.db"))
        .filter(|path| path.is_absolute() && files::regular(path))
    {
        let db = database(&path)?;
        let columns = super::super::sqlite_table_columns(&db, "sessions")?;
        let cfg = "json_extract(CASE WHEN json_valid(model_config) THEN model_config END,'$.cwd')";
        let cwd = match (columns.contains("cwd"), columns.contains("model_config")) {
            (true, true) => format!("COALESCE(NULLIF(cwd,''),{cfg})"),
            (true, false) => "cwd".to_string(),
            (false, true) => cfg.to_string(),
            _ => continue,
        };
        let time = if columns.contains("last_activity_at") {
            "COALESCE(last_activity_at,started_at)"
        } else {
            "started_at"
        };
        let title = title_column(&columns, "title");
        let mut sql =
            format!("SELECT id,{cwd},CAST({time}*1000 AS INTEGER),{title} FROM sessions WHERE 1=1");
        for (column, filter) in [
            ("hidden", "COALESCE(hidden,0)=0"),
            ("archived", "COALESCE(archived,0)=0"),
            ("parent_session_id", "parent_session_id IS NULL"),
            ("source", "source IS NOT 'tool'"),
        ] {
            if columns.contains(column) {
                sql.push_str(" AND ");
                sql.push_str(filter);
            }
        }
        let columns = super::super::sqlite_table_columns(&db, "messages")?;
        let mut messages = String::from(
            "SELECT role,content,timestamp,id FROM messages WHERE session_id=?1
            AND role IN ('user','assistant') AND length(CAST(content AS BLOB))<=2097152",
        );
        if columns.contains("active") {
            messages.push_str(" AND active=1");
        }
        if columns.contains("display_metadata") {
            messages.push_str(
                " AND (display_metadata IS NULL OR CASE WHEN json_valid(display_metadata)
                THEN COALESCE(json_extract(display_metadata,'$.model_only'),0)=0 ELSE 0 END)",
            );
        }
        conversations(scan, &db, &path, "hermes", "sessions", &sql, &messages)?;
        if scan.page.is_some() {
            break;
        }
    }
    Ok(())
}

pub(super) fn antigravity(scan: &mut Scan<'_>) -> Result<()> {
    let mut unavailable = false;
    for origin in ["antigravity", "antigravity-ide", "antigravity-cli"] {
        let root = home_dir().join(".gemini").join(origin);
        let path = root.join("conversation_summaries.db");
        if !files::regular(&path) {
            continue;
        }
        if read_antigravity(scan, &root, &path).is_err() {
            unavailable = true
        }
        if scan.page.is_some() {
            return Ok(());
        }
    }
    ensure!(
        !unavailable,
        "Cannot read one or more Antigravity session indexes"
    );
    Ok(())
}

fn read_antigravity(scan: &mut Scan<'_>, root: &Path, path: &Path) -> Result<()> {
    let db = database(path)?;
    let title = title_column(
        &sqlite_table_columns(&db, "conversation_summaries")?,
        "title",
    );
    let mut stmt = db.prepare(&format!(
        "SELECT conversation_id,workspace_uris,{title} FROM conversation_summaries
        WHERE length(workspace_uris)<=16384 AND length(conversation_id)<=128",
    ))?;
    let mut rows = stmt.query([])?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        let key = row.get_ref(0)?.as_str()?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            continue;
        }
        let id = scan.project.id("antigravity", path, key);
        if !scan.wants(&id) {
            continue;
        }
        let Ok(uris) = serde_json::from_str::<Vec<String>>(row.get_ref(1)?.as_str()?) else {
            continue;
        };
        let [uri] = uris.as_slice() else { continue };
        let Ok(uri) = reqwest::Url::parse(uri) else {
            continue;
        };
        if uri.scheme() != "file" || uri.host_str().is_some() {
            continue;
        }
        let Ok(dir) = uri.to_file_path() else {
            continue;
        };
        if !dir.to_str().is_some_and(|p| scan.project.matches(p)) {
            continue;
        }
        let title = row.get_ref(2)?.as_str_or_null()?.and_then(clean_title);
        if !scan.query.accepts_title(title.as_deref()) {
            continue;
        }
        let logs = root.join("brain").join(key).join(".system_generated/logs");
        let paths = transcripts(&logs)?;
        if let Some(last) = paths.last() {
            candidates.push((files::modified(last), id, paths, title))
        }
    }
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let preview = scan.query.preview();
    let mut bytes = 0;
    let previous = scan.rows.len();
    for (time, id, paths, title) in candidates {
        if (scan.query.recent_only() && scan.rows.len() >= previous + super::LIST_LIMIT)
            || bytes >= super::SOURCE_BYTES
        {
            scan.limited = true;
            break;
        }
        let mut reader = Reader::default();
        reader.scoped = true;
        reader.history.title = title;
        let mut valid = true;
        let start = paths.len().saturating_sub(24);
        reader.history.truncated = start > 0;
        for file in paths
            .iter()
            .take(usize::from(start > 0))
            .chain(paths.iter().skip(start))
        {
            if !files::read_lines(
                file,
                &mut reader,
                preview,
                &mut bytes,
                &scan.project,
                "antigravity",
            )? {
                valid = false;
                break;
            }
            if preview && reader.history.first.is_some() {
                break;
            }
        }
        if valid {
            scan.add(id, time, reader.finish())?
        }
    }
    Ok(())
}

fn transcripts(logs: &Path) -> Result<Vec<PathBuf>> {
    if !logs.is_dir() {
        return Ok(Vec::new());
    }
    // Check every directory from brain down. Never follow a linked transcript collection.
    if logs
        .ancestors()
        .take(4)
        .any(|p| !p.symlink_metadata().is_ok_and(|m| m.is_dir()))
    {
        return Ok(Vec::new());
    }
    for kind in ["transcript_full", "transcript"] {
        let chunks = logs.join("chunks").join(kind);
        if chunks
            .ancestors()
            .take(2)
            .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        {
            let mut files = Vec::new();
            for item in fs::read_dir(chunks)? {
                let item = item?;
                if item.file_type()?.is_file()
                    && item.path().extension().is_some_and(|s| s == "jsonl")
                {
                    files.push(item.path());
                }
            }
            if !files.is_empty() {
                files.sort_by_cached_key(|p| {
                    let s = p.file_stem().unwrap_or_default().to_string_lossy();
                    s.rsplit(|c: char| !c.is_ascii_digit())
                        .next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .unwrap_or(0)
                });
                return Ok(files);
            }
        }
        let file = logs.join(format!("{kind}.jsonl"));
        if files::regular(&file) {
            return Ok(vec![file]);
        }
    }
    Ok(Vec::new())
}

// Read T3's current UI projection only. Native provider logs and the event journal
// can contain superseded messages, tool payloads, or entire prompt snapshots.
pub(super) fn t3(scan: &mut Scan<'_>) -> Result<()> {
    let path = super::super::t3_settings_path().with_file_name("statev2.sqlite");
    if !path.is_absolute() || !files::regular(&path) {
        return Ok(());
    }
    let db = database(&path)?;
    let mut sql = String::from("SELECT t.thread_id,
        COALESCE(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root),
        CAST(unixepoch(t.updated_at,'subsec')*1000 AS INTEGER),
        CASE WHEN json_type(t.payload_json,'$.title')='text' THEN json_extract(t.payload_json,'$.title') END
        FROM orchestration_v2_projection_threads t JOIN projection_projects p ON t.project_id=p.project_id
        WHERE t.deleted_at IS NULL AND t.archived_at IS NULL AND p.deleted_at IS NULL
        AND json_valid(t.payload_json)
        AND json_extract(t.payload_json,'$.delegatedFrom') IS NULL
        AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'");
    if super::super::sqlite_table_columns(&db, "projection_projects")?.contains("archived_at") {
        sql.push_str(" AND p.archived_at IS NULL");
    }
    let messages = "SELECT role, json_extract(payload_json,'$.text'), created_at, message_id
        FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND role IN ('user','assistant')
        AND streaming=0 AND length(CAST(payload_json AS BLOB))<=2097152 AND json_valid(payload_json)
        AND json_extract(payload_json,'$.workflowScript') IS NOT 1
        AND json_extract(payload_json,'$.senderThreadId') IS NULL
        AND json_extract(payload_json,'$.idleCompaction') IS NULL
        AND json_extract(payload_json,'$.notification') IS NULL";
    conversations(scan, &db, &path, "t3-code", "thread", &sql, messages)
}

pub(super) fn goose(scan: &mut Scan<'_>) -> Result<()> {
    let root = agent_override("GOOSE_PATH_ROOT")
        .filter(|p| p.is_absolute())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| {
            #[cfg(windows)]
            if let Some(path) = agent_override("APPDATA") {
                return path.join("Block/goose/data");
            }
            agent_override("XDG_DATA_HOME")
                .unwrap_or_else(|| home_dir().join(".local/share"))
                .join("goose")
        });
    let path = root.join("sessions/sessions.db");
    if !path.is_absolute() || !files::regular(&path) {
        return Ok(());
    }
    let db = database(&path)?;
    let columns = sqlite_table_columns(&db, "sessions")?;
    let title = title_column(&columns, "name");
    let mut sql =
        format!("SELECT id,working_dir,unixepoch(updated_at)*1000,{title} FROM sessions WHERE 1=1");
    if columns.contains("session_type") {
        sql.push_str(" AND session_type='user'");
    }
    if columns.contains("archived_at") {
        sql.push_str(" AND archived_at IS NULL");
    }
    let mut messages = String::from("SELECT role,content_json,created_timestamp,id FROM messages
        WHERE session_id=?1 AND role IN ('user','assistant') AND length(CAST(content_json AS BLOB))<=2097152");
    if super::super::sqlite_table_columns(&db, "messages")?.contains("metadata_json") {
        messages.push_str(
            " AND (metadata_json IS NULL OR CASE WHEN json_valid(metadata_json)
            THEN COALESCE(json_extract(metadata_json,'$.userVisible'),1)!=0 ELSE 0 END)",
        );
    }
    conversations(scan, &db, &path, "goose", "sessions", &sql, &messages)
}
