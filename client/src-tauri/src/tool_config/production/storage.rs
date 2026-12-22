fn const_api_state_path(filename: &str) -> PathBuf {
    crate::client_data_root().join(filename)
}

// Parser Display implementations can include the source line (and credentials).
// Only expose typed error metadata; leave existing domain-specific errors intact.
fn tool_config_file_error(stage: &str, path: &Path, error: anyhow::Error) -> anyhow::Error {
    let detail = if let Some(cause) = error.downcast_ref::<std::io::Error>() {
        match cause.raw_os_error() {
            Some(code) => format!("{:?} (OS {code})", cause.kind()),
            None => format!("{:?}", cause.kind()),
        }
    } else if let Some(cause) = error.downcast_ref::<toml_edit::TomlError>() {
        match cause.span() {
            Some(span) => format!("TOML (byte {})", span.start + 1),
            None => "TOML".to_string(),
        }
    } else if let Some(cause) = error.downcast_ref::<serde_json::Error>() {
        format!("JSON ({:?}, line {}, column {})", cause.classify(), cause.line(), cause.column())
    } else if let Some(rusqlite::Error::SqliteFailure(cause, _)) =
        error.downcast_ref::<rusqlite::Error>()
    {
        format!("SQLite {:?} ({})", cause.code, cause.extended_code)
    } else {
        return error;
    };
    anyhow!(serde_json::json!({
        "code": "tool_config_file_failed",
        "params": { "stage": stage, "path": path.display().to_string(), "detail": detail }
    }).to_string())
}

pub(crate) fn backup_if_exists(path: &Path, tool: &str, backups: &mut Vec<String>) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let filename = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("config");
    // Different configuration roots often contain the same filename (Claude
    // Desktop has two claude_desktop_config.json files). Include a stable path
    // fingerprint so retention and restore diagnostics cannot mix their backup
    // series.
    let path_fingerprint = sha256_hex(path.to_string_lossy().as_bytes());
    let series_filename = format!("{}-{filename}", &path_fingerprint[..12]);
    let directory = backup_root().join(tool);
    fs::create_dir_all(&directory)?;
    let retention = backup_retention_for_filename(&series_filename);
    // Keep pre-fingerprint backup series bounded as well. They cannot be
    // attributed to one of several same-named source paths safely, so retain
    // them as a separate legacy series rather than guessing.
    prune_backup_series(&directory, filename, retention)?;
    let existing = backup_series_files(&directory, &series_filename)?;
    if let Some((_, latest)) = existing.last() {
        if files_have_same_content(path, latest)? {
            prune_backup_series(&directory, &series_filename, retention)?;
            return Ok(());
        }
    }

    let mut stamp = chrono_like_stamp().parse::<u128>().unwrap_or_default();
    let mut backup = directory.join(format!("{stamp}-{series_filename}"));
    while backup.exists() {
        stamp = stamp.saturating_add(1);
        backup = directory.join(format!("{stamp}-{series_filename}"));
    }
    fs::copy(path, &backup)?;
    backups.push(backup.display().to_string());
    prune_backup_series(&directory, &series_filename, retention)?;
    Ok(())
}

fn backup_retention_for_filename(filename: &str) -> usize {
    let filename = filename.to_ascii_lowercase();
    if filename.ends_with(".db")
        || filename.ends_with(".sqlite")
        || filename.ends_with(".sqlite3")
        || filename.ends_with("-wal")
        || filename.ends_with("-shm")
    {
        DATABASE_BACKUP_RETENTION
    } else {
        CONFIG_BACKUP_RETENTION
    }
}

fn backup_name_parts(path: &Path) -> Option<(u128, String)> {
    let name = path.file_name()?.to_str()?;
    let (stamp, filename) = name.split_once('-')?;
    if filename.is_empty() || !stamp.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((stamp.parse().ok()?, filename.to_string()))
}

fn backup_series_files(directory: &Path, filename: &str) -> Result<Vec<(u128, PathBuf)>> {
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)
        .with_context(|| format!("read backup directory {}", directory.display()))?
    {
        let path = entry?.path();
        let Some((stamp, source_name)) = backup_name_parts(&path) else {
            continue;
        };
        if source_name == filename {
            files.push((stamp, path));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    Ok(files)
}

fn files_have_same_content(left: &Path, right: &Path) -> Result<bool> {
    if fs::metadata(left)?.len() != fs::metadata(right)?.len() {
        return Ok(false);
    }
    let mut left = fs::File::open(left)?;
    let mut right = fs::File::open(right)?;
    let mut left_buffer = [0_u8; 64 * 1024];
    let mut right_buffer = [0_u8; 64 * 1024];
    loop {
        let left_read = left.read(&mut left_buffer)?;
        let right_read = right.read(&mut right_buffer)?;
        if left_read != right_read || left_buffer[..left_read] != right_buffer[..right_read] {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
    }
}

fn prune_backup_series(directory: &Path, filename: &str, retention: usize) -> Result<()> {
    let files = backup_series_files(directory, filename)?;
    let remove_count = files.len().saturating_sub(retention);
    for (_, path) in files.into_iter().take(remove_count) {
        fs::remove_file(&path)
            .with_context(|| format!("remove expired backup {}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn cleanup_backup_retention() -> Result<()> {
    let root = backup_root();
    if !root.exists() {
        return Ok(());
    }
    for tool_entry in
        fs::read_dir(&root).with_context(|| format!("read backup root {}", root.display()))?
    {
        let tool_dir = tool_entry?.path();
        if !tool_dir.is_dir() {
            continue;
        }
        let mut filenames = HashSet::new();
        for entry in fs::read_dir(&tool_dir)? {
            if let Some((_, filename)) = backup_name_parts(&entry?.path()) {
                filenames.insert(filename);
            }
        }
        for filename in filenames {
            prune_backup_series(
                &tool_dir,
                &filename,
                backup_retention_for_filename(&filename),
            )?;
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn file_status_for(path: &Path, content: &[u8]) -> Result<ToolFileStatus> {
    let exists_before = path.exists();
    let before = if exists_before {
        Some(fs::read(path).with_context(|| format!("read {}", path.display()))?)
    } else {
        None
    };
    let before_sha256 = before.as_deref().map(sha256_hex).unwrap_or_default();
    let after_sha256 = sha256_hex(content);
    let already_configured = before.as_deref() == Some(content);
    Ok(ToolFileStatus {
        path: path.display().to_string(),
        exists_before,
        changed: !already_configured,
        already_configured,
        before_sha256,
        after_sha256,
    })
}

// Status checks compare structured configuration by meaning, not serialized bytes.
// Tools are free to reorder keys, retain comments, change indentation, or omit a
// trailing newline after launch. Plain text files retain exact-byte comparison.
fn observe_text(path: &Path, content: &str, result: &mut ToolApplyBuilder) -> Result<()> {
    result
        .file_statuses
        .push(semantic_file_status_for(path, content.as_bytes())?);
    Ok(())
}

fn observe_json(
    path: &Path,
    value: &serde_json::Value,
    result: &mut ToolApplyBuilder,
) -> Result<()> {
    let content = serde_json::to_string_pretty(value)? + "\n";
    observe_text(path, &content, result)
}

fn semantic_file_status_for(path: &Path, content: &[u8]) -> Result<ToolFileStatus> {
    let exists_before = path.exists();
    let before = if exists_before {
        Some(fs::read(path).with_context(|| format!("read {}", path.display()))?)
    } else {
        None
    };
    let before_sha256 = before.as_deref().map(sha256_hex).unwrap_or_default();
    let after_sha256 = sha256_hex(content);
    let format = tool_config_format(path);
    let already_configured = match before.as_deref() {
        Some(before) if is_deepseek_harness_patch_path(path) => {
            parse_tool_config_document_at(path, format, Some(before))?
                == parse_tool_config_document_at(path, format, Some(content))?
        }
        Some(before) if format != ToolConfigFormat::Text => {
            parse_tool_config_status_document(format, before).with_context(|| {
                format!("parse current tool configuration {}", path.display())
            })? == parse_tool_config_status_document(format, content).with_context(|| {
                format!("parse expected tool configuration {}", path.display())
            })?
        }
        Some(before) => before == content,
        None => false,
    };
    Ok(ToolFileStatus {
        path: path.display().to_string(),
        exists_before,
        changed: !already_configured,
        already_configured,
        before_sha256,
        after_sha256,
    })
}

fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| tool_config_file_error("write", path, err.into()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| tool_config_file_error("write", path, err.into()))?;
    temp.write_all(content)
        .map_err(|err| tool_config_file_error("write", path, err.into()))?;
    temp.flush()
        .map_err(|err| tool_config_file_error("write", path, err.into()))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| tool_config_file_error("write", path, err.into()))?;
    temp.persist(path)
        .map_err(|err| tool_config_file_error("replace", path, err.error.into()))?;
    Ok(())
}

fn restore_file_snapshot(path: &Path, content: Option<&[u8]>) -> Result<()> {
    match content {
        Some(content) => atomic_write(path, content),
        None if path.exists() => {
            fs::remove_file(path).with_context(|| format!("rollback {}", path.display()))
        }
        None => Ok(()),
    }
}

fn with_tool_config_file_transaction<T>(
    tool: &str,
    paths: &[PathBuf],
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if tool_config_preview_active() {
        // Preview performs no writes, so rollback would only introduce the
        // side effects this mode is designed to avoid.
        return operation();
    }
    let original_tool_ownership = {
        let _guard = tool_config_manifest_lock()
            .lock()
            .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned"))?;
        load_tool_config_manifest()?
            .files
            .into_iter()
            .filter(|(_, ownership)| ownership.tool == tool)
            .collect::<HashMap<_, _>>()
    };
    let mut unique_paths = Vec::new();
    for path in paths
        .iter()
        .cloned()
        .chain(original_tool_ownership.keys().map(PathBuf::from))
    {
        // Restoration also skips a skill replaced with a user's link or directory.
        if is_builtin_skill(&path) && skill_reserved_by_user(&path)? {
            continue;
        }
        if !unique_paths.iter().any(|existing| existing == &path) {
            unique_paths.push(path);
        }
    }
    let snapshots = unique_paths
        .iter()
        .map(|path| Ok((path.clone(), read_optional_file(path)?)))
        .collect::<Result<Vec<_>>>()?;

    match operation() {
        Ok(value) => Ok(value),
        Err(operation_error) => {
            let mut rollback_errors = Vec::new();
            for (path, content) in snapshots.iter().rev() {
                if let Err(error) = restore_file_snapshot(path, content.as_deref()) {
                    rollback_errors.push(format!("{}: {error}", path.display()));
                }
            }
            let manifest_rollback = (|| -> Result<()> {
                let _guard = tool_config_manifest_lock().lock().map_err(|_| {
                    anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned")
                })?;
                let mut manifest = load_tool_config_manifest()?;
                // Restore only this tool's ownership records. Other tools may
                // complete concurrently and their manifest entries must not be
                // replaced by this transaction's older snapshot.
                manifest
                    .files
                    .retain(|_, ownership| ownership.tool != tool);
                manifest.files.extend(original_tool_ownership);
                save_tool_config_manifest(&manifest)
            })();
            if let Err(error) = manifest_rollback {
                rollback_errors.push(format!("tool config manifest: {error}"));
            }
            if rollback_errors.is_empty() {
                Err(operation_error)
            } else {
                Err(anyhow!(
                    "{operation_error}; configuration rollback also failed: {}",
                    rollback_errors.join("; ")
                ))
            }
        }
    }
}

fn tool_config_manifest_path() -> PathBuf {
    crate::client_data_root().join(TOOL_CONFIG_MANIFEST)
}

fn tool_config_manifest_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn load_tool_config_manifest() -> Result<ToolConfigManifest> {
    let path = tool_config_manifest_path();
    if !path.exists() {
        return Ok(ToolConfigManifest {
            version: 2,
            ..Default::default()
        });
    }
    let raw = fs::read_to_string(&path)
        .map_err(|err| tool_config_file_error("read", &path, err.into()))?;
    let mut manifest = serde_json::from_str::<ToolConfigManifest>(&raw)
        .map_err(|err| tool_config_file_error("parse", &path, err.into()))?;
    manifest.version = 2;
    migrate_deepseek_harness_settings_ownership(&mut manifest);
    Ok(manifest)
}

fn save_tool_config_manifest(manifest: &ToolConfigManifest) -> Result<()> {
    let path = tool_config_manifest_path();
    let mut content = serde_json::to_vec_pretty(manifest)?;
    content.push(b'\n');
    let mut cache = tool_config_presence_cache()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_PRESENCE_LOCK_POISONED: presence lock poisoned"))?;
    atomic_write(&path, &content).with_context(|| format!("save {}", path.display()))?;
    *cache = None;
    Ok(())
}

struct ToolConfigPresenceIndex {
    stamp: (PathBuf, std::time::SystemTime, u64),
    files: HashMap<String, Vec<ToolConfigPresenceFile>>,
}

struct ToolConfigPresenceFile {
    fallback_protocol: Option<ToolProtocol>,
    path: PathBuf,
    format: ToolConfigFormat,
    applied_sha256: String,
    original_sha256: String,
    fields: Vec<ToolConfigPresenceField>,
}

struct ToolConfigPresenceField {
    path: Vec<ToolConfigFieldPath>,
    // Added logical entries remain owned when the tool adds runtime metadata.
    // Other fields must still match the applied value, not just exist.
    applied_sha256: Option<String>,
}

fn tool_config_presence_value_hash(
    format: ToolConfigFormat,
    value: &serde_json::Value,
) -> Result<String> {
    let normalized = match format {
        ToolConfigFormat::Toml => {
            let mut document = DocumentMut::new();
            document["value"] = toml_item_from_owned_value(value)?;
            toml_edit::de::from_str::<serde_json::Value>(&document.to_string())
                .context("parse TOML value for configuration presence")?
        }
        ToolConfigFormat::Env => env_text_to_status_json(&format!(
            "value={}",
            value.as_str().ok_or_else(|| anyhow!("invalid env manifest value"))?
        )),
        _ => return Ok(sha256_hex(&serde_json::to_vec(value)?)),
    };
    Ok(sha256_hex(&serde_json::to_vec(&normalized)?))
}

impl ToolConfigPresenceFile {
    fn is_present(&self) -> Result<bool> {
        if is_builtin_skill(&self.path) && skill_reserved_by_user(&self.path)? {
            return Ok(false);
        }
        let Some(content) = read_optional_file(&self.path)? else {
            return Ok(false);
        };
        // Also supports old manifests with only whole-file evidence.
        let content_hash = sha256_hex(&content);
        if content_hash == self.applied_sha256 {
            return Ok(true);
        }
        if self.fields.is_empty() {
            // Legacy records cannot prove which fields remain. Keep the dot
            // until the file is gone or positively matches its original state.
            return Ok(content_hash != self.original_sha256);
        }
        let document = parse_tool_config_document_at(&self.path, self.format, Some(&content))?;
        for field in &self.fields {
            let ToolConfigFieldValue::Value(value) = tool_config_field_value_at(&document, &field.path)
            else {
                continue;
            };
            if field.applied_sha256.is_none()
                || field.applied_sha256.as_ref()
                    == Some(&tool_config_presence_value_hash(self.format, &value)?)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn tool_config_presence_cache() -> &'static Mutex<Option<ToolConfigPresenceIndex>> {
    static CACHE: OnceLock<Mutex<Option<ToolConfigPresenceIndex>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn tool_has_owned_config_files(tool: &str) -> Result<bool> {
    with_tool_config_presence_files(tool, |files| {
        for file in files {
            if file
                .is_present()
                .with_context(|| format!("check configuration presence {}", file.path.display()))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

// Compare a root JSON field with this profile's last managed write. The presence
// index already caches these hashes without retaining credentials or file bodies.
fn owns_applied_json_string(tool: &str, path: &Path, key: &str, expected: &str) -> Result<bool> {
    let hash = sha256_hex(&serde_json::to_vec(expected)?);
    with_tool_config_presence_files(tool, |files| {
        let Some(file) = files.iter().find(|file| file.path == path && file.format == ToolConfigFormat::Json) else {
            return Ok(false);
        };
        Ok(file.fields.iter().any(|field| {
            matches!(field.path.as_slice(), [ToolConfigFieldPath::Key(name)] if name == key)
                && field.applied_sha256.as_deref() == Some(hash.as_str())
        }))
    })
}

fn with_tool_config_presence_files<T>(
    tool: &str,
    inspect: impl FnOnce(&[ToolConfigPresenceFile]) -> Result<T>,
) -> Result<T> {
    if !manifest_manages_tool(tool) {
        return inspect(&[]);
    }
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned"))?;
    let path = tool_config_manifest_path();
    let mut cache = tool_config_presence_cache()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_PRESENCE_LOCK_POISONED: presence lock poisoned"))?;
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            *cache = None;
            return inspect(&[]);
        }
        Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
    };
    let stamp = (path.clone(), metadata.modified()?, metadata.len());
    if cache.as_ref().is_none_or(|index| index.stamp != stamp) {
        // All cards share this small projection. Retain only identities and
        // value hashes, not credentials or backup contents; parse once per version.
        #[derive(Deserialize)]
        struct Entry {
            tool: String,
            #[serde(default)]
            fallback_protocol: Option<String>,
            #[serde(default)]
            format: ToolConfigFormat,
            #[serde(default)]
            fields: Vec<ToolConfigOwnedField>,
            applied_sha256: String,
            original_sha256: String,
        }
        #[derive(Deserialize)]
        struct Index {
            #[serde(default)]
            files: HashMap<String, Entry>,
        }
        let raw = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let index: Index =
            serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
        let mut files: HashMap<String, Vec<ToolConfigPresenceFile>> = HashMap::new();
        for (path, entry) in index.files {
            let legacy_whole_file = entry.fields.is_empty();
            let mut fields = Vec::new();
            for mut field in refine_tool_config_owned_fields(entry.fields) {
                // A personal search preference alone does not identify a CONST route.
                if entry.tool == "codex" && codex_catalog_search_field(&field) {
                    continue;
                }
                let ToolConfigFieldValue::Value(value) = &field.applied else {
                    // Removing an old conflict is not a remaining configuration.
                    continue;
                };
                let applied_sha256 = if owned_field_is_added_entry(&field) {
                    None
                } else {
                    Some(tool_config_presence_value_hash(entry.format, value)?)
                };
                if entry.format == ToolConfigFormat::Toml {
                    for segment in &mut field.path {
                        if let ToolConfigFieldPath::Named(name) = segment {
                            *name = named_entry_key(&serde_json::Value::String(name.clone()))
                                .ok_or_else(|| anyhow!("invalid TOML manifest entry name"))?;
                        }
                    }
                }
                fields.push(ToolConfigPresenceField {
                    path: field.path,
                    applied_sha256,
                });
            }
            if fields.is_empty() && !legacy_whole_file {
                continue;
            }
            files
                .entry(entry.tool)
                .or_default()
                .push(ToolConfigPresenceFile {
                    fallback_protocol: entry.fallback_protocol.as_deref().and_then(ToolProtocol::parse),
                    path: PathBuf::from(path),
                    format: entry.format,
                    applied_sha256: entry.applied_sha256,
                    original_sha256: entry.original_sha256,
                    fields,
                });
        }
        *cache = Some(ToolConfigPresenceIndex { stamp, files });
    }
    inspect(
        cache
            .as_ref()
            .unwrap()
            .files
            .get(tool)
            .map_or(&[], Vec::as_slice),
    )
}

pub(crate) fn attach_tool_config_presence(result: &mut ToolApplyResult) -> Result<()> {
    // Presence is deliberately weaker than readiness. A stale key or partial
    // write must not hide configuration that cancellation can still restore.
    let present = result.already_configured
        || result
            .details
            .get("has_managed_config")
            .is_some_and(|value| value == "true")
        || tool_has_owned_config_files(&result.tool)?;
    result
        .details
        .insert("has_managed_config".into(), present.to_string());
    Ok(())
}

fn manifest_manages_tool(tool: &str) -> bool {
    matches!(
        tool,
        "codex"
            | "claude"
            | "claude-desktop"
            | "claude-science"
            | "gemini"
            | "opencode"
            | "openclaw"
            | "hermes"
            | "vscode"
            | "workbuddy"
            | "workbuddy-ai"
            | "codebuddy"
            | "codebuddy-cn"
            | "qoder"
            | "qoder-cn"
            | "copilot"
            | "grok-build"
            | "minimax-code"
            | "muse-code"
            | "antigravity-cli"
            | "t3-code"
            | "omp" | "crush" | "kilo" | "droid" | "openclaude" | "continue" | "prime-agent" | "jcode"
            | "raven"
            | "pi"
            | "cline"
            | "reasonix"
            | "deepseek-harness"
            | "open-interpreter"
            | "anythingllm"
            | "goose"
            | "mistral-vibe"
            | "open-design"
            | "kimicode"
            | "mimocode"
            | "qwencode"
            | "openscience"
            | "vibe-trading"
            | "zcode"
    )
}

fn manifest_file_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    if path.exists() {
        fs::read(path)
            .map(Some)
            .with_context(|| format!("read {}", path.display()))
    } else {
        Ok(None)
    }
}

fn tool_config_format(path: &Path) -> ToolConfigFormat {
    if path.file_name().and_then(|name| name.to_str()) == Some(".env") {
        return ToolConfigFormat::Env;
    }
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "json" | "json5" | "jsonc" => ToolConfigFormat::Json,
        "toml" => ToolConfigFormat::Toml,
        "env" => ToolConfigFormat::Env,
        "yaml" | "yml" => ToolConfigFormat::Yaml,
        _ => ToolConfigFormat::Text,
    }
}

fn parse_tool_config_document(
    format: ToolConfigFormat,
    content: Option<&[u8]>,
) -> Result<serde_json::Value> {
    let Some(content) = content.filter(|content| !content.is_empty()) else {
        return Ok(serde_json::json!({}));
    };
    let raw = std::str::from_utf8(content).context("tool config is not valid UTF-8")?;
    match format {
        ToolConfigFormat::Json => {
            json5::from_str(raw).context("parse JSON tool config for ownership")
        }
        ToolConfigFormat::Toml => {
            let doc = raw
                .parse::<DocumentMut>()
                .context("parse TOML tool config for ownership")?;
            Ok(toml_table_to_owned_json(doc.as_table()))
        }
        ToolConfigFormat::Env => Ok(env_text_to_owned_json(raw)),
        ToolConfigFormat::Yaml if raw.trim().is_empty() => Ok(serde_json::json!({})),
        ToolConfigFormat::Yaml => {
            let yaml = serde_yaml::from_str::<serde_yaml::Value>(raw)
                .context("parse YAML tool config for ownership")?;
            serde_json::to_value(yaml).context("normalize YAML tool config for ownership")
        }
        ToolConfigFormat::Text => Ok(serde_json::Value::String(raw.to_string())),
    }
}

fn parse_tool_config_status_document(
    format: ToolConfigFormat,
    content: &[u8],
) -> Result<serde_json::Value> {
    if content.is_empty() {
        return Ok(serde_json::json!({}));
    }
    let raw = std::str::from_utf8(content).context("tool config is not valid UTF-8")?;
    match format {
        ToolConfigFormat::Toml => {
            toml_edit::de::from_str(raw).context("parse TOML tool config for status")
        }
        ToolConfigFormat::Env => Ok(env_text_to_status_json(raw)),
        _ => parse_tool_config_document(format, Some(content)),
    }
}

fn env_text_to_status_json(raw: &str) -> serde_json::Value {
    let mut values = serde_json::Map::new();
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            continue;
        }
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        values.insert(
            key.to_string(),
            serde_json::Value::String(value.to_string()),
        );
    }
    serde_json::Value::Object(values)
}

fn env_text_to_owned_json(raw: &str) -> serde_json::Value {
    let mut values = serde_json::Map::new();
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !key.is_empty()
            && key
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            values.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
    }
    serde_json::Value::Object(values)
}

fn toml_table_to_owned_json(table: &Table) -> serde_json::Value {
    let values = table
        .iter()
        .filter_map(|(key, item)| {
            toml_item_to_owned_json(item).map(|value| (key.to_string(), value))
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::Value::Object(values)
}

fn toml_item_to_owned_json(item: &Item) -> Option<serde_json::Value> {
    match item {
        Item::None => None,
        Item::Table(table) => Some(toml_table_to_owned_json(table)),
        Item::Value(value) => Some(serde_json::Value::String(format!(
            "{TOML_VALUE_PREFIX}{value}"
        ))),
        Item::ArrayOfTables(array) => Some(serde_json::Value::Array(
            array.iter().map(toml_table_to_owned_json).collect(),
        )),
    }
}

fn named_entry_key(value: &serde_json::Value) -> Option<String> {
    let name = value.as_str().filter(|name| !name.is_empty())?;
    if let Some(encoded) = name.strip_prefix(TOML_VALUE_PREFIX) {
        // TOML ownership keeps value spelling, but a named entry's identity
        // must not change when the tool rewrites single/double quotes.
        let value = encoded.trim().parse::<toml_edit::Value>().ok()?;
        return Some(format!("{TOML_VALUE_PREFIX}{}", toml_value(value.as_str()?)));
    }
    Some(name.to_string())
}

fn named_array_parts<'a>(
    collection: &str,
    value: Option<&'a serde_json::Value>,
) -> Option<(
    BTreeMap<ToolConfigFieldPath, &'a serde_json::Value>,
    Vec<&'a serde_json::Value>,
)> {
    let Some(value) = value else {
        return Some((BTreeMap::new(), Vec::new()));
    };
    let array = value.as_array()?;
    let mut named = BTreeMap::new();
    let mut unnamed = Vec::new();
    for entry in array {
        let name = collection_entry_identity(collection, entry);
        let Some(name) = name else {
            unnamed.push(entry);
            continue;
        };
        if named.insert(name, entry).is_some() {
            return None;
        }
    }
    Some((named, unnamed))
}

// Droid and OpenClaude identify rows by ID. Display names can be edited or
// shared, and an incomplete row still reserves its ID.
fn collection_entry_identity(collection: &str, entry: &Value) -> Option<ToolConfigFieldPath> {
    if matches!(collection, "customModels" | "providerProfiles") {
        let id = entry.get("id")?.as_str().filter(|s| !s.is_empty())?;
        return Some(ToolConfigFieldPath::Identified(BTreeMap::from([
            ("id".into(), id.to_owned()),
        ])));
    }
    tool_config_array_entry_identity(entry)
}

fn tool_config_array_entry_identity(entry: &serde_json::Value) -> Option<ToolConfigFieldPath> {
    // Muse's catalog uses wire IDs under the fixed meta transport. Track rows
    // individually so cancellation preserves user-added models in this array.
    if let (Some(provider), Some(model)) = (
        entry.get("provider_id").and_then(serde_json::Value::as_str).filter(|v| !v.is_empty()),
        entry.get("model_id").and_then(serde_json::Value::as_str).filter(|v| !v.is_empty()),
    ) {
        return Some(ToolConfigFieldPath::Identified(BTreeMap::from([
            ("provider_id".to_string(), provider.to_string()),
            ("model_id".to_string(), model.to_string()),
        ])));
    }
    if let Some(name) = entry.get("name").and_then(named_entry_key) {
        return Some(ToolConfigFieldPath::Named(name));
    }
    // ZCode's versioned provider/model rules use stable IDs, not display names.
    let provider = entry
        .get("providerId")?
        .as_str()
        .filter(|id| !id.is_empty())?;
    let mut identity = BTreeMap::from([("providerId".to_string(), provider.to_string())]);
    if let Some(model) = entry.get("modelId") {
        identity.insert(
            "modelId".to_string(),
            model.as_str().filter(|id| !id.is_empty())?.to_string(),
        );
    }
    Some(ToolConfigFieldPath::Identified(identity))
}

fn tool_config_array_entry_matches(
    entry: &serde_json::Value,
    identity: &ToolConfigFieldPath,
) -> bool {
    match identity {
        ToolConfigFieldPath::Named(name) => {
            entry.get("name").and_then(named_entry_key).as_ref() == Some(name)
        }
        ToolConfigFieldPath::Identified(fields) => fields.iter().all(|(key, value)| {
            entry.get(key).and_then(serde_json::Value::as_str) == Some(value.as_str())
        }),
        ToolConfigFieldPath::Key(_) => false,
    }
}

fn named_array_entry<'a>(
    value: Option<&'a serde_json::Value>,
    name: &str,
) -> Option<&'a serde_json::Value> {
    value?
        .as_array()?
        .iter()
        .find(|entry| entry.get("name").and_then(named_entry_key).as_deref() == Some(name))
}

fn tool_config_logical_entry_path(path: &[ToolConfigFieldPath]) -> bool {
    if matches!(
        path.last(),
        Some(ToolConfigFieldPath::Named(_) | ToolConfigFieldPath::Identified(_))
    ) {
        return true;
    }
    let [.., ToolConfigFieldPath::Key(collection), ToolConfigFieldPath::Key(id)] = path else {
        return false;
    };
    match collection.as_str() {
        "provider" | "providers" | "model_providers" | "modelProviders" | "custom_provider" => {
            matches!(id.as_str(), "const-api" | "CONST_API" | "const_api")
        }
        "model" | "models" => {
            id.starts_with("const-api/") || id.starts_with("CONST_API/")
                || path[..path.len() - 2].windows(2).any(|parent| {
                    matches!(parent, [ToolConfigFieldPath::Key(collection), ToolConfigFieldPath::Key(provider)]
                        if matches!(collection.as_str(), "provider" | "providers" | "model_providers" | "modelProviders" | "custom_provider")
                        && matches!(provider.as_str(), "const-api" | "CONST_API" | "const_api"))
                })
        }
        _ => false,
    }
}

fn collect_tool_config_owned_fields(
    original: Option<&serde_json::Value>,
    applied: Option<&serde_json::Value>,
    path: &mut Vec<ToolConfigFieldPath>,
    fields: &mut Vec<ToolConfigOwnedField>,
) {
    if original == applied {
        return;
    }
    // A provider/model entry created by CONST API is owned as one logical item.
    // Tools may append runtime metadata to that item later; cancellation can
    // still remove it by its namespace/name without touching siblings. Existing
    // entries continue to use field-level restoration, never blanket deletion.
    if tool_config_logical_entry_path(path) && (original.is_none() || applied.is_none()) {
        fields.push(ToolConfigOwnedField {
            path: path.clone(),
            original: original
                .cloned()
                .map(ToolConfigFieldValue::Value)
                .unwrap_or(ToolConfigFieldValue::Missing),
            applied: applied
                .cloned()
                .map(ToolConfigFieldValue::Value)
                .unwrap_or(ToolConfigFieldValue::Missing),
        });
        return;
    }
    let original_object = original.and_then(serde_json::Value::as_object);
    let applied_object = applied.and_then(serde_json::Value::as_object);
    if (original.is_none() || original_object.is_some())
        && (applied.is_none() || applied_object.is_some())
        // An added/removed empty object is itself a change. There are no child
        // fields to record, so let it fall through to the leaf ownership rule.
        && !(original.is_none() && applied_object.is_some_and(serde_json::Map::is_empty))
        && !(applied.is_none() && original_object.is_some_and(serde_json::Map::is_empty))
    {
        let mut keys = BTreeSet::new();
        if let Some(object) = original_object {
            keys.extend(object.keys().cloned());
        }
        if let Some(object) = applied_object {
            keys.extend(object.keys().cloned());
        }
        for key in keys {
            path.push(ToolConfigFieldPath::Key(key.clone()));
            collect_tool_config_owned_fields(
                original_object.and_then(|object| object.get(&key)),
                applied_object.and_then(|object| object.get(&key)),
                path,
                fields,
            );
            path.pop();
        }
        return;
    }

    // An empty array added by a tool is itself an owned field. Without this
    // leaf, the named-array walk has no entries to record and cancellation
    // would leave the newly-created container behind.
    if (original.is_none()
        && applied.is_some_and(|value| value.as_array().is_some_and(Vec::is_empty)))
        || (applied.is_none()
            && original.is_some_and(|value| value.as_array().is_some_and(Vec::is_empty)))
    {
        fields.push(ToolConfigOwnedField {
            path: path.clone(),
            original: original
                .cloned()
                .map(ToolConfigFieldValue::Value)
                .unwrap_or(ToolConfigFieldValue::Missing),
            applied: applied
                .cloned()
                .map(ToolConfigFieldValue::Value)
                .unwrap_or(ToolConfigFieldValue::Missing),
        });
        return;
    }

    let collection = match path.as_slice() {
        [ToolConfigFieldPath::Key(key)] => key.as_str(),
        _ => "",
    };
    if let (Some((original_named, original_unnamed)), Some((applied_named, applied_unnamed))) =
        (named_array_parts(collection, original), named_array_parts(collection, applied))
    {
        // Structured tool configs often mix named provider entries with
        // legacy/anonymous entries. The anonymous slice belongs to the tool;
        // when it is unchanged, track only the named entries CONST API
        // actually touched instead of claiming the entire array.
        if original_unnamed != applied_unnamed {
            fields.push(ToolConfigOwnedField {
                path: path.clone(),
                original: original
                    .cloned()
                    .map(ToolConfigFieldValue::Value)
                    .unwrap_or(ToolConfigFieldValue::Missing),
                applied: applied
                    .cloned()
                    .map(ToolConfigFieldValue::Value)
                    .unwrap_or(ToolConfigFieldValue::Missing),
            });
            return;
        }
        let names = original_named
            .keys()
            .chain(applied_named.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        for name in names {
            path.push(name.clone());
            collect_tool_config_owned_fields(
                original_named.get(&name).copied(),
                applied_named.get(&name).copied(),
                path,
                fields,
            );
            path.pop();
        }
        return;
    }

    fields.push(ToolConfigOwnedField {
        path: path.clone(),
        original: original
            .cloned()
            .map(ToolConfigFieldValue::Value)
            .unwrap_or(ToolConfigFieldValue::Missing),
        applied: applied
            .cloned()
            .map(ToolConfigFieldValue::Value)
            .unwrap_or(ToolConfigFieldValue::Missing),
    });
}

fn owned_field_json_value(value: &ToolConfigFieldValue) -> Option<&serde_json::Value> {
    match value {
        ToolConfigFieldValue::Missing => None,
        ToolConfigFieldValue::Value(value) => Some(value),
    }
}

fn owned_field_is_added_entry(field: &ToolConfigOwnedField) -> bool {
    matches!(field.original, ToolConfigFieldValue::Missing)
        && tool_config_logical_entry_path(&field.path)
}

fn refine_tool_config_owned_fields(
    fields: Vec<ToolConfigOwnedField>,
) -> Vec<ToolConfigOwnedField> {
    let mut refined = Vec::new();
    for field in fields {
        let mut path = field.path.clone();
        collect_tool_config_owned_fields(
            owned_field_json_value(&field.original),
            owned_field_json_value(&field.applied),
            &mut path,
            &mut refined,
        );
    }
    refined
}

fn tool_config_owned_fields(
    format: ToolConfigFormat,
    original: Option<&[u8]>,
    applied: &[u8],
) -> Result<Vec<ToolConfigOwnedField>> {
    if original == Some(applied) {
        return Ok(Vec::new());
    }
    if format == ToolConfigFormat::Text {
        return Ok(vec![ToolConfigOwnedField {
            path: Vec::new(),
            original: original
                .map(|content| {
                    ToolConfigFieldValue::Value(serde_json::Value::String(
                        String::from_utf8_lossy(content).into_owned(),
                    ))
                })
                .unwrap_or(ToolConfigFieldValue::Missing),
            applied: ToolConfigFieldValue::Value(serde_json::Value::String(
                String::from_utf8_lossy(applied).into_owned(),
            )),
        }]);
    }
    let original = parse_tool_config_document(format, original)?;
    let applied = parse_tool_config_document(format, Some(applied))?;
    let mut fields = Vec::new();
    collect_tool_config_owned_fields(
        Some(&original),
        Some(&applied),
        &mut Vec::new(),
        &mut fields,
    );
    Ok(fields)
}

fn tool_config_field_value_at(
    root: &serde_json::Value,
    path: &[ToolConfigFieldPath],
) -> ToolConfigFieldValue {
    let mut current = root;
    for segment in path {
        current = match segment {
            ToolConfigFieldPath::Key(key) => match current.get(key) {
                Some(value) => value,
                None => return ToolConfigFieldValue::Missing,
            },
            ToolConfigFieldPath::Named(name) => match named_array_entry(Some(current), name) {
                Some(value) => value,
                None => return ToolConfigFieldValue::Missing,
            },
            identity @ ToolConfigFieldPath::Identified(_) => {
                match current.as_array().and_then(|array| {
                    array
                        .iter()
                        .find(|entry| tool_config_array_entry_matches(entry, identity))
                }) {
                    Some(value) => value,
                    None => return ToolConfigFieldValue::Missing,
                }
            }
        };
    }
    ToolConfigFieldValue::Value(current.clone())
}

fn set_tool_config_field_value(
    root: &mut serde_json::Value,
    path: &[ToolConfigFieldPath],
    value: &ToolConfigFieldValue,
) {
    if path.is_empty() {
        if let ToolConfigFieldValue::Value(value) = value {
            *root = value.clone();
        }
        return;
    }
    match &path[0] {
        ToolConfigFieldPath::Key(key) => {
            let Some(object) = root.as_object_mut() else {
                return;
            };
            if path.len() == 1 {
                match value {
                    ToolConfigFieldValue::Missing => {
                        object.remove(key);
                    }
                    ToolConfigFieldValue::Value(value) => {
                        object.insert(key.clone(), value.clone());
                    }
                }
                return;
            }
            if !object.contains_key(key) {
                if matches!(value, ToolConfigFieldValue::Missing) {
                    return;
                }
                let container = if matches!(
                    path.get(1),
                    Some(ToolConfigFieldPath::Named(_) | ToolConfigFieldPath::Identified(_))
                ) {
                    serde_json::json!([])
                } else {
                    serde_json::json!({})
                };
                object.insert(key.clone(), container);
            }
            if let Some(next) = object.get_mut(key) {
                set_tool_config_field_value(next, &path[1..], value);
            }
        }
        identity @ (ToolConfigFieldPath::Named(_) | ToolConfigFieldPath::Identified(_)) => {
            let Some(array) = root.as_array_mut() else {
                return;
            };
            let position = array
                .iter()
                .position(|entry| tool_config_array_entry_matches(entry, identity));
            if path.len() == 1 {
                match (position, value) {
                    (Some(position), ToolConfigFieldValue::Missing) => {
                        array.remove(position);
                    }
                    (Some(position), ToolConfigFieldValue::Value(value)) => {
                        array[position] = value.clone();
                    }
                    (None, ToolConfigFieldValue::Value(value)) => array.push(value.clone()),
                    (None, ToolConfigFieldValue::Missing) => {}
                }
                return;
            }
            let position = match position {
                Some(position) => position,
                None if matches!(value, ToolConfigFieldValue::Missing) => return,
                None => {
                    array.push(match identity {
                        ToolConfigFieldPath::Named(name) => serde_json::json!({"name": name}),
                        ToolConfigFieldPath::Identified(fields) => serde_json::json!(fields),
                        ToolConfigFieldPath::Key(_) => unreachable!(),
                    });
                    array.len() - 1
                }
            };
            set_tool_config_field_value(&mut array[position], &path[1..], value);
        }
    }
}

fn cleanup_created_empty_json_containers(
    value: &mut serde_json::Value,
    original: Option<&serde_json::Value>,
) {
    match value {
        serde_json::Value::Object(object) => {
            let keys = object.keys().cloned().collect::<Vec<_>>();
            for key in keys {
                let original_value = original
                    .and_then(serde_json::Value::as_object)
                    .and_then(|object| object.get(&key));
                let Some(child) = object.get_mut(&key) else {
                    continue;
                };
                cleanup_created_empty_json_containers(child, original_value);
                let remove = match child {
                    serde_json::Value::Object(child) => child.is_empty(),
                    serde_json::Value::Array(child) => child.is_empty(),
                    _ => false,
                } && original_value.is_none();
                if remove {
                    object.remove(&key);
                }
            }
        }
        serde_json::Value::Array(array) => {
            for entry in array.iter_mut() {
                let original_entry = tool_config_array_entry_identity(entry).and_then(|identity| {
                    original
                        .and_then(serde_json::Value::as_array)
                        .and_then(|array| {
                            array
                                .iter()
                                .find(|entry| tool_config_array_entry_matches(entry, &identity))
                        })
                });
                // Newly owned ID entries were removed as whole logical items.
                // An unmatched survivor belongs to the user, including empty
                // configuration objects that the native schema may require.
                if original_entry.is_none()
                    && matches!(
                        tool_config_array_entry_identity(entry),
                        Some(ToolConfigFieldPath::Identified(_))
                    )
                {
                    continue;
                }
                cleanup_created_empty_json_containers(entry, original_entry);
            }
            array.retain(|entry| {
                let Some(identity) = tool_config_array_entry_identity(entry) else {
                    return true;
                };
                matches!(identity, ToolConfigFieldPath::Identified(_))
                    || entry.as_object().is_none_or(|object| object.len() != 1)
                    || original
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|array| {
                            array
                                .iter()
                                .any(|entry| tool_config_array_entry_matches(entry, &identity))
                        })
            });
        }
        _ => {}
    }
}

fn tool_config_document_is_empty(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => object.values().all(tool_config_document_is_empty),
        serde_json::Value::Array(array) => array.iter().all(tool_config_document_is_empty),
        serde_json::Value::String(value) => value.is_empty(),
        serde_json::Value::Null => true,
        _ => false,
    }
}

fn toml_item_from_owned_value(value: &serde_json::Value) -> Result<Item> {
    if let Some(object) = value.as_object() {
        let mut table = Table::new();
        for (key, value) in object {
            table[key] = toml_item_from_owned_value(value)?;
        }
        return Ok(Item::Table(table));
    }
    if let Some(entries) = value.as_array() {
        let mut array = toml_edit::ArrayOfTables::new();
        for entry in entries {
            let Item::Table(table) = toml_item_from_owned_value(entry)? else {
                return Err(anyhow!("invalid TOML manifest array entry"));
            };
            array.push(table);
        }
        return Ok(Item::ArrayOfTables(array));
    }
    let encoded = value
        .as_str()
        .and_then(|value| value.strip_prefix(TOML_VALUE_PREFIX))
        .ok_or_else(|| anyhow!("invalid TOML manifest field value"))?;
    let assignment = if encoded.starts_with([' ', '\t']) {
        format!("value={encoded}\n")
    } else {
        format!("value = {encoded}\n")
    };
    let mut doc = assignment
        .parse::<DocumentMut>()
        .context("parse TOML manifest field value")?;
    doc.as_table_mut()
        .remove("value")
        .ok_or_else(|| anyhow!("TOML manifest field value is missing"))
}

fn toml_field_value_at(doc: &DocumentMut, path: &[ToolConfigFieldPath]) -> ToolConfigFieldValue {
    fn lookup(table: &Table, path: &[ToolConfigFieldPath]) -> Option<serde_json::Value> {
        let Some((ToolConfigFieldPath::Key(key), tail)) = path.split_first() else {
            return None;
        };
        let item = table.get(key)?;
        if tail.is_empty() {
            return toml_item_to_owned_json(item);
        }
        if let Some((ToolConfigFieldPath::Named(name), tail)) = tail.split_first() {
            let table = item.as_array_of_tables()?.iter().find(|table| {
                table.get("name")
                    .and_then(toml_item_to_owned_json)
                    .as_ref()
                    .and_then(named_entry_key)
                    .as_deref() == Some(name)
            })?;
            return if tail.is_empty() {
                Some(toml_table_to_owned_json(table))
            } else {
                lookup(table, tail)
            };
        }
        lookup(item.as_table()?, tail)
    }
    lookup(doc.as_table(), path)
        .map(ToolConfigFieldValue::Value)
        .unwrap_or(ToolConfigFieldValue::Missing)
}

fn toml_field_values_match(
    current: &ToolConfigFieldValue,
    expected: &ToolConfigFieldValue,
) -> Result<bool> {
    if current == expected {
        return Ok(true);
    }
    // The manifest keeps original TOML spelling so it can restore it, but quote,
    // whitespace and numeric formatting changes do not relinquish field ownership.
    let decode = |field: &ToolConfigFieldValue| -> Result<Option<serde_json::Value>> {
        let ToolConfigFieldValue::Value(value) = field else {
            return Ok(None);
        };
        let mut document = DocumentMut::new();
        document["value"] = toml_item_from_owned_value(value)?;
        toml_edit::de::from_str(&document.to_string())
            .map(Some)
            .context("parse TOML value for managed-field comparison")
    };
    Ok(match (decode(current)?, decode(expected)?) {
        (Some(current), Some(expected)) => current == expected,
        _ => false,
    })
}

fn set_toml_field_value(
    table: &mut Table,
    path: &[ToolConfigFieldPath],
    value: &ToolConfigFieldValue,
) -> Result<()> {
    let Some(ToolConfigFieldPath::Key(key)) = path.first() else {
        return Ok(());
    };
    if path.len() == 1 {
        match value {
            ToolConfigFieldValue::Missing => {
                table.remove(key);
            }
            ToolConfigFieldValue::Value(value) => {
                table[key] = toml_item_from_owned_value(value)?;
            }
        }
        return Ok(());
    }
    if !table.contains_key(key) {
        if matches!(value, ToolConfigFieldValue::Missing) {
            return Ok(());
        }
        table[key] = if matches!(path.get(1), Some(ToolConfigFieldPath::Named(_))) {
            Item::ArrayOfTables(toml_edit::ArrayOfTables::new())
        } else {
            Item::Table(Table::new())
        };
    }
    if let Some(ToolConfigFieldPath::Named(name)) = path.get(1) {
        let Some(array) = table.get_mut(key).and_then(Item::as_array_of_tables_mut) else {
            return Ok(());
        };
        let position = array.iter().position(|table| {
            table.get("name")
                .and_then(toml_item_to_owned_json)
                .as_ref()
                .and_then(named_entry_key)
                .as_deref() == Some(name)
        });
        if path.len() == 2 {
            if let ToolConfigFieldValue::Value(value) = value {
                let Item::Table(restored) = toml_item_from_owned_value(value)? else {
                    return Err(anyhow!("invalid TOML manifest named entry"));
                };
                if let Some(position) = position {
                    *array.get_mut(position).expect("located array entry") = restored;
                } else {
                    array.push(restored);
                }
            } else if let Some(position) = position {
                array.remove(position);
            }
            return Ok(());
        }
        let position = match position {
            Some(position) => position,
            None if matches!(value, ToolConfigFieldValue::Missing) => return Ok(()),
            None => {
                let mut entry = Table::new();
                entry["name"] = toml_item_from_owned_value(&serde_json::Value::String(name.clone()))?;
                array.push(entry);
                array.len() - 1
            }
        };
        return set_toml_field_value(
            array.get_mut(position).expect("located array entry"),
            &path[2..],
            value,
        );
    }
    let Some(next) = table.get_mut(key).and_then(Item::as_table_mut) else {
        return Ok(());
    };
    set_toml_field_value(next, &path[1..], value)
}

fn cleanup_created_empty_toml_tables(table: &mut Table, original: Option<&Table>) {
    let keys = table
        .iter()
        .map(|(key, _)| key.to_string())
        .collect::<Vec<_>>();
    for key in keys {
        let original_item = original.and_then(|table| table.get(&key));
        let original_table = original_item.and_then(Item::as_table);
        let remove = table
            .get_mut(&key)
            .and_then(Item::as_table_mut)
            .map(|child| {
                cleanup_created_empty_toml_tables(child, original_table);
                child.is_empty() && original_item.is_none()
            })
            .unwrap_or(false);
        if remove {
            table.remove(&key);
        }
    }
}

fn set_env_field_value(raw: &str, key: &str, value: &ToolConfigFieldValue) -> String {
    let replacement = match value {
        ToolConfigFieldValue::Missing => None,
        ToolConfigFieldValue::Value(value) => value.as_str(),
    };
    let mut lines = Vec::new();
    let mut replaced = false;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let matches = trimmed
            .split_once('=')
            .map(|(line_key, _)| line_key.trim() == key)
            .unwrap_or(false);
        if !matches {
            lines.push(line.to_string());
            continue;
        }
        if let Some(replacement) = replacement {
            if !replaced {
                lines.push(format!("{key}={replacement}"));
                replaced = true;
            }
        }
    }
    if !replaced {
        if let Some(replacement) = replacement {
            lines.push(format!("{key}={replacement}"));
        }
    }
    let mut content = lines.join("\n");
    if !content.is_empty() && (raw.ends_with('\n') || !content.ends_with('\n')) {
        content.push('\n');
    }
    content
}

fn ownership_original_bytes(ownership: &ToolConfigOwnership) -> Result<Option<Vec<u8>>> {
    if !ownership.original_exists {
        return Ok(None);
    }
    let encoded = ownership
        .original_content_base64
        .as_deref()
        .ok_or_else(|| {
            anyhow!(
                "tool config manifest is missing original content for {}",
                ownership.tool
            )
        })?;
    let content = BASE64
        .decode(encoded)
        .with_context(|| format!("decode {} original config", ownership.tool))?;
    if sha256_hex(&content) != ownership.original_sha256 {
        return Err(anyhow!(
            "tool config manifest original hash mismatch for {}",
            ownership.tool
        ));
    }
    Ok(Some(content))
}

fn ownership_applied_bytes(ownership: &ToolConfigOwnership) -> Result<Option<Vec<u8>>> {
    let Some(encoded) = ownership.applied_content_base64.as_deref() else {
        return Ok(None);
    };
    let content = BASE64
        .decode(encoded)
        .with_context(|| format!("decode {} applied config", ownership.tool))?;
    if sha256_hex(&content) != ownership.applied_sha256 {
        return Err(anyhow!(
            "tool config manifest applied hash mismatch for {}",
            ownership.tool
        ));
    }
    Ok(Some(content))
}

fn normalize_tool_config_ownership_fields(
    path: &Path,
    ownership: &mut ToolConfigOwnership,
    fallback_applied: Option<&[u8]>,
) -> Result<()> {
    if ownership.format == ToolConfigFormat::Toml {
        for field in &mut ownership.fields {
            for segment in &mut field.path {
                if let ToolConfigFieldPath::Named(name) = segment {
                    *name = named_entry_key(&serde_json::Value::String(name.clone()))
                        .ok_or_else(|| anyhow!("invalid TOML manifest entry name"))?;
                }
            }
        }
    }
    if ownership.fields.is_empty() {
        let original = ownership_original_bytes(ownership)?;
        let applied = ownership_applied_bytes(ownership)?
            .or_else(|| fallback_applied.map(<[u8]>::to_vec));
        if let Some(applied) = applied {
            ownership.fields =
                tool_config_owned_fields(ownership.format, original.as_deref(), &applied)?;
        }
    } else {
        ownership.fields =
            refine_tool_config_owned_fields(std::mem::take(&mut ownership.fields));
    }
    // Dev and Release share Codex's config. Once its managed catalog is detached,
    // this profile's old receipt cannot claim later edits to the search preference.
    if ownership.tool == "codex" && ownership.format == ToolConfigFormat::Toml
        && ownership.fields.iter().any(codex_catalog_search_field)
    {
        let doc = read_text_or_empty(path)?.parse::<DocumentMut>()
            .with_context(|| format!("parse {} for Codex catalog ownership", path.display()))?;
        if !uses_codex_managed_catalog(&doc, &path.with_file_name(CODEX_MANAGED_CATALOG_FILE)) {
            ownership.fields.retain(|field| !codex_catalog_search_field(field));
            ownership.whole_file_restore_safe = false;
        }
    }
    // Older manifests recorded new provider objects leaf by leaf. Coalesce only
    // when those records prove ownership of the entire applied entry; never
    // infer ownership merely from a provider's name or from the live file.
    let mut candidates = Vec::new();
    for field in &ownership.fields {
        for length in 1..field.path.len() {
            let prefix = &field.path[..length];
            if tool_config_logical_entry_path(prefix) && !candidates.iter().any(|p| p == prefix) {
                candidates.push(prefix.to_vec());
            }
        }
    }
    if candidates.is_empty() {
        return Ok(());
    }
    let original = ownership_original_bytes(ownership)?;
    let Some(applied) = ownership_applied_bytes(ownership)? else {
        return Ok(());
    };
    let original = parse_tool_config_document(ownership.format, original.as_deref())?;
    let applied = parse_tool_config_document(ownership.format, Some(&applied))?;
    for path in candidates {
        if tool_config_field_value_at(&original, &path) != ToolConfigFieldValue::Missing {
            continue;
        }
        let children = ownership.fields.iter().filter(|f| f.path.starts_with(&path)).collect::<Vec<_>>();
        if children.is_empty() || children.iter().any(|f| f.original != ToolConfigFieldValue::Missing) {
            continue;
        }
        let mut recorded = serde_json::json!({});
        for child in children {
            set_tool_config_field_value(&mut recorded, &child.path[path.len()..], &child.applied);
        }
        let applied = tool_config_field_value_at(&applied, &path);
        if applied != ToolConfigFieldValue::Value(recorded) {
            continue;
        }
        ownership.fields.retain(|f| !f.path.starts_with(&path));
        ownership.fields.push(ToolConfigOwnedField {
            path,
            original: ToolConfigFieldValue::Missing,
            applied,
        });
    }
    Ok(())
}

fn restore_managed_json_fields_for_reapply(
    tool: &str,
    path: &Path,
    document: &mut serde_json::Value,
    field_paths: &[&[&str]],
) -> Result<()> {
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned"))?;
    let manifest = load_tool_config_manifest()?;
    let Some(mut ownership) = manifest.files.get(&manifest_file_key(path)).cloned() else {
        return Ok(());
    };
    if ownership.tool != tool || ownership.format != ToolConfigFormat::Json {
        return Ok(());
    }
    normalize_tool_config_ownership_fields(path, &mut ownership, None)?;
    for field_path in field_paths {
        let field_path = field_path
            .iter()
            .map(|key| ToolConfigFieldPath::Key((*key).to_string()))
            .collect::<Vec<_>>();
        // Named entries in an owned list may each have their own baseline.
        for field in ownership.fields.iter().filter(|field| field.path.starts_with(&field_path)) {
            if tool_config_field_value_at(document, &field.path) == field.applied {
                set_tool_config_field_value(document, &field.path, &field.original);
            }
        }
    }
    Ok(())
}

fn restore_managed_toml_fields_for_reapply(
    tool: &str,
    path: &Path,
    raw: &str,
    field_paths: &[&[&str]],
) -> Result<String> {
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned"))?;
    let manifest = load_tool_config_manifest()?;
    let Some(mut ownership) = manifest.files.get(&manifest_file_key(path)).cloned() else {
        return Ok(raw.to_string());
    };
    if ownership.tool != tool || ownership.format != ToolConfigFormat::Toml {
        return Ok(raw.to_string());
    }
    normalize_tool_config_ownership_fields(path, &mut ownership, None)?;
    let mut document = if raw.trim().is_empty() {
        DocumentMut::new()
    } else {
        raw.parse::<DocumentMut>()
            .map_err(|err| tool_config_file_error("parse", path, err.into()))?
    };
    for field_path in field_paths {
        let field_path = field_path
            .iter()
            .map(|key| ToolConfigFieldPath::Key((*key).to_string()))
            .collect::<Vec<_>>();
        let Some(field) = ownership
            .fields
            .iter()
            .find(|field| field.path == field_path)
        else {
            continue;
        };
        // Restore only a value that still matches the last CONST API write.
        // A later user/tool edit is intentionally left untouched.
        if toml_field_values_match(&toml_field_value_at(&document, &field_path), &field.applied)? {
            set_toml_field_value(document.as_table_mut(), &field_path, &field.original)?;
        }
    }
    Ok(document.to_string())
}

fn release_managed_fields_after_reapply(
    tool: &str,
    path: &Path,
    field_paths: &[&[&str]],
) -> Result<()> {
    if tool_config_preview_active() {
        return Ok(());
    }
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned"))?;
    let mut manifest = load_tool_config_manifest()?;
    let key = manifest_file_key(path);
    let current = read_optional_file(path)?;
    let remove_entry = {
        let Some(ownership) = manifest.files.get_mut(&key) else {
            return Ok(());
        };
        if ownership.tool != tool || ownership.format != tool_config_format(path) {
            return Ok(());
        }
        let previous_len = ownership.fields.len();
        normalize_tool_config_ownership_fields(path, ownership, None)?;
        let current_document = parse_tool_config_document(ownership.format, current.as_deref())?;
        let retired_paths = field_paths
            .iter()
            .map(|field_path| {
                field_path
                    .iter()
                    .map(|key| ToolConfigFieldPath::Key((*key).to_string()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let values_match = |left: &ToolConfigFieldValue, right: &ToolConfigFieldValue| -> bool {
            if ownership.format == ToolConfigFormat::Toml {
                toml_field_values_match(left, right).unwrap_or(left == right)
            } else {
                left == right
            }
        };
        ownership.fields.retain(|field| {
            if !retired_paths.contains(&field.path) {
                return true;
            }
            // Release only ownership carried in from an older apply. If this
            // apply changed a previously unmanaged value, keep ownership so
            // cancellation can still restore it.
            let current_value = tool_config_field_value_at(&current_document, &field.path);
            !(values_match(&field.original, &field.applied)
                || !values_match(&current_value, &field.applied))
        });
        if ownership.fields.len() == previous_len {
            return Ok(());
        }
        ownership.fields.is_empty()
    };
    if remove_entry {
        manifest.files.remove(&key);
    }
    save_tool_config_manifest(&manifest)
}

fn remember_tool_config_write(
    tool: &str,
    path: &Path,
    content: &[u8],
    write: &ToolApplyBuilder,
) -> Result<()> {
    if !manifest_manages_tool(tool) {
        return Ok(());
    }
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock is poisoned"))?;
    let mut manifest = load_tool_config_manifest()?;
    let key = manifest_file_key(path);
    let current = read_optional_file(path)?;
    let format = tool_config_format(path);
    let applied_sha256 = sha256_hex(content);
    let fallback_protocol = write.fallback_protocol.map(|protocol| protocol.as_str().to_string());
    if let Some(ownership) = manifest.files.get_mut(&key) {
        if ownership.tool != tool {
            return Err(anyhow!(
                "{} is already owned by another CONST API tool config: {}",
                path.display(),
                ownership.tool
            ));
        }
        let current_sha256 = current.as_deref().map(sha256_hex).unwrap_or_default();
        // Applying configuration is an explicit overwrite operation. External
        // edits are useful input to the merge, not a reason to reject the
        // operation. Writers build `content` from the current document and
        // change only their own fields, so unrelated tool/user data survives.
        normalize_tool_config_ownership_fields(path, ownership, Some(content))?;
        normalize_deepseek_harness_credential_ownership(ownership, current.as_deref())?;
        let current_document = parse_tool_config_document_at(path, format, current.as_deref())?;
        let applied_document = parse_tool_config_document_at(path, format, Some(content))?;
        let mut changed_fields = Vec::new();
        collect_tool_config_owned_fields(
            Some(&current_document),
            Some(&applied_document),
            &mut Vec::new(),
            &mut changed_fields,
        );
        for changed in changed_fields {
            if let Some(parent) = ownership.fields.iter_mut().find(|field| {
                owned_field_is_added_entry(field) && changed.path.starts_with(&field.path)
            }) {
                parent.applied = tool_config_field_value_at(&applied_document, &parent.path);
                continue;
            }
            if let Some(existing) = ownership
                .fields
                .iter_mut()
                .find(|field| field.path == changed.path)
            {
                existing.applied = changed.applied;
            } else {
                ownership.fields.push(changed);
            }
        }
        if current_sha256 != ownership.applied_sha256 && current_sha256 != ownership.original_sha256
        {
            ownership.whole_file_restore_safe = false;
        }
        ownership.format = format;
        ownership.fallback_protocol = fallback_protocol;
        ownership.applied_content_base64 = Some(BASE64.encode(content));
        ownership.applied_sha256 = applied_sha256;
    } else {
        let migrated = write.migrated.as_ref().filter(|_| current.is_none());
        let fields = if is_deepseek_harness_patch_path(path) || migrated.is_some() {
            let original = parse_tool_config_document_at(path, format, current.as_deref())?;
            let applied = parse_tool_config_document_at(path, format, Some(content))?;
            let mut fields = Vec::new();
            collect_tool_config_owned_fields(
                Some(migrated.unwrap_or(&original)),
                Some(&applied),
                &mut Vec::new(),
                &mut fields,
            );
            fields
        } else {
            tool_config_owned_fields(format, current.as_deref(), content)?
        };
        if fields.is_empty() {
            return Ok(());
        }
        let original_sha256 = current.as_deref().map(sha256_hex).unwrap_or_default();
        manifest.files.insert(
            key,
            ToolConfigOwnership {
                tool: tool.to_string(),
                fallback_protocol,
                format,
                fields,
                original_exists: current.is_some(),
                original_content_base64: current.as_deref().map(|bytes| BASE64.encode(bytes)),
                original_sha256,
                applied_content_base64: Some(BASE64.encode(content)),
                applied_sha256,
                whole_file_restore_safe: true,
            },
        );
    }
    save_tool_config_manifest(&manifest)
}

fn restore_structured_tool_config_fields(
    path: &Path,
    current: Option<&[u8]>,
    ownership: &ToolConfigOwnership,
) -> Result<(Option<Vec<u8>>, usize)> {
    let raw = current
        .map(String::from_utf8_lossy)
        .map(|value| value.into_owned())
        .unwrap_or_default();
    let mut preserved = 0usize;
    match ownership.format {
        ToolConfigFormat::Toml => {
            let mut doc = if raw.trim().is_empty() {
                DocumentMut::new()
            } else {
                raw.parse::<DocumentMut>()
                    .with_context(|| format!("parse {} during field restore", path.display()))?
            };
            let mut changed = false;
            for field in &ownership.fields {
                let current_value = toml_field_value_at(&doc, &field.path);
                if owned_field_is_added_entry(field)
                    || toml_field_values_match(&current_value, &field.applied)?
                {
                    set_toml_field_value(doc.as_table_mut(), &field.path, &field.original)?;
                    changed = true;
                } else if !toml_field_values_match(&current_value, &field.original)? {
                    preserved += 1;
                }
            }
            if !changed {
                return Ok((current.map(<[u8]>::to_vec), preserved));
            }
            let original = ownership_original_bytes(ownership)?;
            let original_doc = original
                .as_deref()
                .map(String::from_utf8_lossy)
                .filter(|raw| !raw.trim().is_empty())
                .map(|raw| raw.parse::<DocumentMut>())
                .transpose()
                .with_context(|| {
                    format!("parse original {} during field restore", path.display())
                })?;
            cleanup_created_empty_toml_tables(
                doc.as_table_mut(),
                original_doc.as_ref().map(DocumentMut::as_table),
            );
            let content = doc.to_string();
            if !ownership.original_exists && content.trim().is_empty() {
                Ok((None, preserved))
            } else {
                Ok((Some(content.into_bytes()), preserved))
            }
        }
        ToolConfigFormat::Env => {
            let mut content = raw;
            let mut changed = false;
            for field in &ownership.fields {
                let [ToolConfigFieldPath::Key(key)] = field.path.as_slice() else {
                    preserved += 1;
                    continue;
                };
                let document = env_text_to_owned_json(&content);
                let current_value =
                    tool_config_field_value_at(&document, &[ToolConfigFieldPath::Key(key.clone())]);
                if current_value == field.applied {
                    content = set_env_field_value(&content, key, &field.original);
                    changed = true;
                } else if current_value != field.original {
                    preserved += 1;
                }
            }
            if !changed {
                return Ok((current.map(<[u8]>::to_vec), preserved));
            }
            if !ownership.original_exists && content.trim().is_empty() {
                Ok((None, preserved))
            } else {
                Ok((Some(content.into_bytes()), preserved))
            }
        }
        ToolConfigFormat::Json | ToolConfigFormat::Yaml | ToolConfigFormat::Text => {
            let mut document = parse_tool_config_document_at(path, ownership.format, current)?;
            if let Some(collection) = shared_agent_collection(&ownership.tool)
                && let Some(rows) = document.get(collection).and_then(Value::as_array)
            {
                unique_agent_row_identities(path, collection, rows)?;
            }
            // A user who switched the nested endpoint still needs the OpenAI plugin selected.
            let keep_image_provider =
                ownership.tool == "hermes" && hermes_switched_openai_endpoint(&document);
            let mut added_hermes_endpoint = None;
            let mut changed = false;
            for field in &ownership.fields {
                if ownership.tool == "hermes"
                    && matches!(field.original, ToolConfigFieldValue::Missing)
                    && matches!(
                        field.path.as_slice(),
                        [ToolConfigFieldPath::Key(section), ToolConfigFieldPath::Named(name)]
                        if section == "custom_providers" && name == CODEX_CONST_API_PROVIDER_ID
                    )
                {
                    // Restore the image binding before removing its named endpoint.
                    added_hermes_endpoint = Some(field);
                    continue;
                }
                if keep_image_provider
                    && matches!(
                        field.path.as_slice(),
                        [ToolConfigFieldPath::Key(section), ToolConfigFieldPath::Key(key)]
                        if section == "image_gen" && key == "provider"
                    )
                {
                    preserved += 1;
                    continue;
                }
                let current_value = tool_config_field_value_at(&document, &field.path);
                // VS Code permits independent model URLs and credentials inside one provider.
                // Its adapter removes matching models after this field-level cleanup.
                if ownership.tool == "vscode"
                    && owned_field_is_added_entry(field)
                    && matches!(field.path.as_slice(), [ToolConfigFieldPath::Named(name)] if name == CONST_API_DISPLAY_NAME)
                    && current_value != field.applied
                {
                    continue;
                }
                if current_value == field.applied || owned_field_is_added_entry(field) {
                    set_tool_config_field_value(&mut document, &field.path, &field.original);
                    changed = true;
                } else if current_value != field.original {
                    preserved += 1;
                }
            }
            if let Some(field) = added_hermes_endpoint {
                if document
                    .pointer("/image_gen/openai/provider")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(hermes_const_image_name)
                {
                    preserved += 1;
                } else {
                    set_tool_config_field_value(&mut document, &field.path, &field.original);
                    changed = true;
                }
            }
            if !changed {
                return Ok((current.map(<[u8]>::to_vec), preserved));
            }
            let original = ownership_original_bytes(ownership)?;
            let original_document =
                parse_tool_config_document_at(path, ownership.format, original.as_deref())?;
            if let Some(collection) = shared_agent_collection(&ownership.tool) {
                // These adapters own whole rows, never children of surviving user
                // rows. Empty option objects in those rows can be meaningful.
                if let Some(root) = document.as_object_mut()
                    && original_document.get(collection).is_none()
                    && root.get(collection).and_then(Value::as_array).is_some_and(Vec::is_empty)
                {
                    root.remove(collection);
                }
            } else {
                cleanup_created_empty_json_containers(&mut document, Some(&original_document));
            }
            if is_deepseek_harness_patch_path(path) {
                let settings = serde_yaml::from_value(serde_yaml::to_value(document)?)?;
                let content = render_deepseek_harness_patch(&raw, &settings)?;
                return Ok((Some(content.into_bytes()), preserved));
            }
            if !ownership.original_exists && tool_config_document_is_empty(&document) {
                return Ok((None, preserved));
            }
            // Other models/rules added to a Continue file we created need its header.
            if ownership.tool == "continue" && tool_config_document_is_empty(&original_document)
                && !tool_config_document_is_empty(&document)
            {
                ensure_continue_metadata(&mut document, path)?;
            }
            let content = match ownership.format {
                ToolConfigFormat::Json => serde_json::to_string_pretty(&document)? + "\n",
                ToolConfigFormat::Yaml => serde_yaml::to_string(&document)?,
                ToolConfigFormat::Text => document.as_str().unwrap_or_default().to_string(),
                format => {
                    return Err(anyhow!(
                        "unsupported restorable tool config format: {format:?}"
                    ));
                }
            };
            Ok((Some(content.into_bytes()), preserved))
        }
    }
}

fn restore_tool_config_from_manifest(tool: &str) -> Result<ToolApplyResult> {
    restore_tool_config_from_manifest_matching(tool, |_| true)
}

#[derive(Default)]
struct CodexPeerReceipt {
    web_search: Option<ToolConfigOwnedField>,
    api_key_hash: Option<String>,
    created_catalog_hash: Option<String>,
}

// Only an explicit native reset consults the other standard profile. Its
// receipts identify shared files and settings without transferring ownership.
fn other_profile_codex_receipt(dir: &Path) -> Option<CodexPeerReceipt> {
    let home = home_dir();
    let active = crate::client_data_root();
    let peer = if active == home.join(".const-api") {
        home.join(".const-api-dev")
    } else if active == home.join(".const-api-dev") {
        home.join(".const-api")
    } else {
        return None;
    };
    #[derive(Deserialize)]
    struct Index<'a> {
        #[serde(borrow)]
        files: HashMap<String, &'a serde_json::value::RawValue>,
    }
    #[derive(Deserialize)]
    struct Fields {
        tool: String,
        format: ToolConfigFormat,
        fields: Vec<ToolConfigOwnedField>,
    }
    #[derive(Deserialize)]
    struct FileStamp {
        tool: String,
        original_exists: bool,
        applied_sha256: String,
    }
    let bytes = fs::read(peer.join(TOOL_CONFIG_MANIFEST)).ok()?;
    let index: Index<'_> = serde_json::from_slice(&bytes).ok()?;
    let entry = |path: &Path| {
        index
            .files
            .get(&manifest_file_key(path))
            .map(|raw| raw.get())
    };
    let field = |file: &str, key: &str| {
        let path = dir.join(file);
        let record: Fields = serde_json::from_str(entry(&path)?).ok()?;
        if record.tool != "codex" || record.format != tool_config_format(&path) {
            return None;
        }
        record
            .fields
            .into_iter()
            .find(|f| matches!(f.path.as_slice(), [ToolConfigFieldPath::Key(name)] if name == key))
    };
    let web_search = field("config.toml", "web_search").filter(|field| {
        let ToolConfigFieldValue::Value(applied) = &field.applied else {
            return false;
        };
        toml_item_from_owned_value(applied).is_ok_and(|item| item.as_str() == Some("disabled"))
            && match &field.original {
                ToolConfigFieldValue::Missing => true,
                ToolConfigFieldValue::Value(v) => {
                    toml_item_from_owned_value(v).is_ok_and(|item| item.as_str().is_some())
                }
            }
    });
    let api_key_hash = field("auth.json", "OPENAI_API_KEY").and_then(|field| {
        owned_field_json_value(&field.applied)?
            .as_str()
            .map(|key| sha256_hex(key.as_bytes()))
    });
    let created_catalog_hash = entry(&codex_managed_catalog_path())
        .and_then(|raw| serde_json::from_str::<FileStamp>(raw).ok())
        .filter(|stamp| stamp.tool == "codex" && !stamp.original_exists)
        .map(|stamp| stamp.applied_sha256);
    Some(CodexPeerReceipt {
        web_search,
        api_key_hash,
        created_catalog_hash,
    })
}

fn restore_tool_config_from_manifest_matching(
    tool: &str,
    matches_path: impl Fn(&Path) -> bool,
) -> Result<ToolApplyResult> {
    restore_tool_config_files(tool, matches_path, restore_owned_tool_file)
}

// A provider file may already contain the configured connection when it first
// comes under management, or predate receipts entirely. Apply the adapter's
// same identity check to that baseline and to a live file without a receipt.
fn remove_tool_config_with_json_cleanup(
    tool: &str,
    config: &Path,
    keep_file: Option<&Path>,
    cleanup: impl Fn(&mut serde_json::Value, Option<&serde_json::Value>) -> Result<bool>,
) -> Result<ToolApplyResult> {
    remove_tool_config_with_file_cleanup(tool, config, keep_file, |bytes, live| {
        let mut root = parse_tool_config_document_at(config, ToolConfigFormat::Json, Some(bytes))?;
        let live = live
            .map(|bytes| parse_tool_config_document_at(config, ToolConfigFormat::Json, Some(bytes)))
            .transpose()?;
        if cleanup(&mut root, live.as_ref())? {
            Ok(Some(json_text(&root)?.into_bytes()))
        } else {
            Ok(None)
        }
    })
}

fn remove_tool_config_with_file_cleanup(
    tool: &str,
    config: &Path,
    keep_file: Option<&Path>,
    clean: impl Fn(&[u8], Option<&[u8]>) -> Result<Option<Vec<u8>>>,
) -> Result<ToolApplyResult> {
    let mut result = restore_tool_config_files(
        tool,
        |_| true,
        |path, current, ownership, matches_applied| {
            if Some(path) == keep_file {
                return Ok((current.map(<[u8]>::to_vec), usize::from(current.is_some())));
            }
            if path != config {
                return restore_owned_tool_file(path, current, ownership, matches_applied);
            }
            // A differently configured live provider may reuse our original name.
            // Leave that file to its current owner when our connection has gone.
            if !matches_applied
                && let Some(live) = current
                && clean(live, None)?.is_none()
                && let Some(applied) = ownership_applied_bytes(ownership)?
                // Compare the receipt against the live binding: the local key
                // may have rotated since this tool was last configured.
                && clean(&applied, Some(live))?.is_some()
            {
                return Ok((Some(live.to_vec()), 1));
            }
            let (restored, preserved) =
                restore_owned_tool_file(path, current, ownership, matches_applied)?;
            // Check individual historical entries against the actual live document.
            // Another provider may still be present alongside this connection.
            if let Some(bytes) = restored.as_deref()
                && let Some(cleaned) = clean(bytes, current.filter(|live| *live != bytes))?
            {
                Ok(((!cleaned.is_empty()).then_some(cleaned), preserved))
            } else {
                Ok((restored, preserved))
            }
        },
    )?;
    if !result
        .file_statuses
        .iter()
        .any(|status| Path::new(&status.path) == config)
        && let Some(before) = read_optional_file(config)?
        && let Some(after) = clean(&before, None)?
    {
        let after = (!after.is_empty()).then_some(after);
        record_post_restore_cleanup(&mut result, config, before, after, tool)?;
    }
    Ok(result)
}

fn restore_owned_tool_file(
    path: &Path,
    current: Option<&[u8]>,
    ownership: &ToolConfigOwnership,
    matches_applied: bool,
) -> Result<(Option<Vec<u8>>, usize)> {
    // Removing a connection must never recreate a file already removed by the
    // user or the tool. Its receipt can be released without reconstructing it.
    if current.is_none() {
        return Ok((None, 0));
    }
    if is_builtin_skill(path) && !matches_applied {
        // Markdown is a whole user-editable document, including its encoding.
        return Ok((current.map(<[u8]>::to_vec), usize::from(current.is_some())));
    }
    if ownership.fields.is_empty() {
        let original = ownership_original_bytes(ownership)?;
        if matches_applied || original.as_deref() == current {
            return Ok((original, 0));
        }
        // Very old manifests lack field ownership. Preserve external edits and
        // let the adapter clean up entries it can still identify.
        return Ok((current.map(<[u8]>::to_vec), 1));
    }
    if ownership.whole_file_restore_safe && matches_applied {
        return Ok((ownership_original_bytes(ownership)?, 0));
    }
    restore_structured_tool_config_fields(path, current, ownership)
}

fn restore_tool_config_files(
    tool: &str,
    matches_path: impl Fn(&Path) -> bool,
    restore: impl Fn(&Path, Option<&[u8]>, &ToolConfigOwnership, bool) -> Result<(Option<Vec<u8>>, usize)>,
) -> Result<ToolApplyResult> {
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock is poisoned"))?;
    let mut manifest = load_tool_config_manifest()?;
    let mut owned = manifest
        .files
        .iter()
        .filter(|(path, ownership)| ownership.tool == tool && matches_path(Path::new(path)))
        .map(|(key, ownership)| (key.clone(), PathBuf::from(key), ownership.clone()))
        .collect::<Vec<_>>();
    for (_, path, ownership) in &mut owned {
        normalize_tool_config_ownership_fields(path, ownership, None)?;
    }
    let owned_count = owned.len();
    let mut current_files = Vec::with_capacity(owned.len());
    let mut reserved_skills = 0;
    for (key, path, ownership) in &mut owned {
        if is_builtin_skill(path) && skill_reserved_by_user(path)? {
            manifest.files.remove(key);
            reserved_skills += 1;
            continue;
        }
        let current = read_optional_file(path)?;
        normalize_deepseek_harness_credential_ownership(ownership, current.as_deref())?;
        let matches_applied = current
            .as_deref()
            .map(sha256_hex)
            .map(|hash| hash == ownership.applied_sha256)
            .unwrap_or(false);
        let (restored, preserved) = restore(path, current.as_deref(), ownership, matches_applied)?;
        current_files.push((key.clone(), path.clone(), restored, current, preserved));
    }

    let mut result = ToolApplyBuilder::default();
    let mut preserved_fields = reserved_skills;
    for (key, path, restored, current, preserved) in current_files {
        preserved_fields += preserved;
        let changed = restored.as_deref() != current.as_deref();
        let status = ToolFileStatus {
            path: path.display().to_string(),
            exists_before: current.is_some(),
            changed,
            already_configured: !changed,
            before_sha256: current.as_deref().map(sha256_hex).unwrap_or_default(),
            after_sha256: restored.as_deref().map(sha256_hex).unwrap_or_default(),
        };
        if changed && !tool_config_preview_active() {
            if current.is_some() {
                backup_if_exists(&path, tool, &mut result.backups)?;
            }
            match restored {
                Some(content) => atomic_write(&path, &content)?,
                None if path.exists() => {
                    fs::remove_file(&path).with_context(|| format!("delete {}", path.display()))?
                }
                None => {}
            }
            result.files.push(path.display().to_string());
        }
        result.file_statuses.push(status);
        manifest.files.remove(&key);
    }
    if owned_count > 0 && !tool_config_preview_active() {
        save_tool_config_manifest(&manifest)?;
    }
    let mut finished = result.finish(tool);
    finished.details.insert(
        "manifest_entries_restored".to_string(),
        owned_count.to_string(),
    );
    finished.details.insert(
        "manifest_fields_preserved".to_string(),
        preserved_fields.to_string(),
    );
    Ok(finished)
}

fn record_post_restore_cleanup(
    result: &mut ToolApplyResult,
    path: &Path,
    before: Vec<u8>,
    after: Option<Vec<u8>>,
    tool: &str,
) -> Result<()> {
    if after.as_deref() == Some(before.as_slice()) {
        return Ok(());
    }
    if tool_config_preview_active() {
        result.file_statuses.push(ToolFileStatus {
            path: path.display().to_string(),
            exists_before: true,
            changed: true,
            already_configured: false,
            before_sha256: sha256_hex(&before),
            after_sha256: after.as_deref().map(sha256_hex).unwrap_or_default(),
        });
        result.already_configured = false;
        return Ok(());
    }
    backup_if_exists(path, tool, &mut result.backups)?;
    match after.as_deref() {
        Some(content) => atomic_write(path, content)?,
        None if path.exists() => fs::remove_file(path)?,
        None => {}
    }
    result.files.push(path.display().to_string());
    result.file_statuses.push(ToolFileStatus {
        path: path.display().to_string(),
        exists_before: true,
        changed: true,
        already_configured: false,
        before_sha256: sha256_hex(&before),
        after_sha256: after.as_deref().map(sha256_hex).unwrap_or_default(),
    });
    result.already_configured = false;
    Ok(())
}

fn record_native_route_update(
    result: &mut ToolApplyResult,
    path: &Path,
    after: Option<Vec<u8>>,
    tool: &str,
) -> Result<()> {
    let before = read_optional_file(path)?;
    match before {
        Some(before) => record_post_restore_cleanup(result, path, before, after, tool),
        None => {
            let Some(content) = after else {
                return Ok(());
            };
            if tool_config_preview_active() {
                result.file_statuses.push(ToolFileStatus {
                    path: path.display().to_string(),
                    exists_before: false,
                    changed: true,
                    already_configured: false,
                    before_sha256: String::new(),
                    after_sha256: sha256_hex(&content),
                });
                result.already_configured = false;
                return Ok(());
            }
            atomic_write(path, &content)?;
            result.files.push(path.display().to_string());
            result.file_statuses.push(ToolFileStatus {
                path: path.display().to_string(),
                exists_before: false,
                changed: true,
                already_configured: false,
                before_sha256: String::new(),
                after_sha256: sha256_hex(&content),
            });
            result.already_configured = false;
            Ok(())
        }
    }
}

fn cleanup_codex_provider_aliases(
    result: &mut ToolApplyResult,
    base_url: &str,
    api_key: &str,
) -> Result<()> {
    let path = codex_home().join("config.toml");
    if !path.exists() {
        return Ok(());
    }
    let before = fs::read(&path)?;
    let raw = String::from_utf8_lossy(&before);
    let mut doc = raw.parse::<DocumentMut>().with_context(|| {
        format!(
            "parse Codex config during provider cleanup {}",
            path.display()
        )
    })?;
    let mut changed = false;
    let owned_provider_ids = doc
        .get("model_providers")
        .and_then(Item::as_table)
        .map(|providers| {
            [CODEX_CONST_API_PROVIDER_ID, LEGACY_CONST_API_PROVIDER_ID]
                .into_iter()
                .filter(|provider_id| {
                    providers
                        .get(provider_id)
                        .and_then(Item::as_table)
                        .map(|provider| {
                            codex_provider_table_matches_const_api(provider, base_url, api_key)
                        })
                        .unwrap_or(false)
                })
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    if doc
        .get("model_provider")
        .and_then(Item::as_str)
        .map(|value| owned_provider_ids.contains(value))
        .unwrap_or(false)
    {
        doc.as_table_mut().remove("model_provider");
        changed = true;
    }
    if let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) {
        for provider_id in [CODEX_CONST_API_PROVIDER_ID, LEGACY_CONST_API_PROVIDER_ID] {
            if owned_provider_ids.contains(provider_id) {
                providers.remove(provider_id);
                changed = true;
            }
        }
        if providers.is_empty() {
            doc.as_table_mut().remove("model_providers");
        }
    }
    if !changed {
        return Ok(());
    }
    let content = doc.to_string().into_bytes();
    record_post_restore_cleanup(result, &path, before, Some(content), "codex")
}

// Models can be selected from inside the tool after configuration. Release those
// defaults only when the provider they actually referenced has just been removed.
fn remove_provider_tool_config(
    tool: &str,
    path: &Path,
    cleanup: impl Fn(&mut serde_json::Value, Option<&serde_json::Value>) -> Result<bool>,
) -> Result<ToolApplyResult> {
    let (providers, ids): (_, &[&str]) = match tool {
        "opencode" => (
            "/provider",
            &[CODEX_CONST_API_PROVIDER_ID, LEGACY_CONST_API_PROVIDER_ID],
        ),
        "openclaw" => (
            "/models/providers",
            &[CODEX_CONST_API_PROVIDER_ID, LEGACY_CONST_API_PROVIDER_ID],
        ),
        "mimocode" | "openscience" => ("/provider", &[ADDITIONAL_CONST_API_PROVIDER_ID]),
        "pi" => return remove_tool_config_with_json_cleanup(tool, path, None, cleanup),
        _ => return Err(anyhow!("unknown provider configuration: {tool}")),
    };
    remove_tool_config_with_json_cleanup(tool, path, None, |root, live| {
        let has = |doc: &serde_json::Value, id: &str| {
            doc.pointer(providers)
                .and_then(|entries| entries.get(id))
                .is_some()
        };
        let previous: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| has(root, id) || live.is_some_and(|doc| has(doc, id)))
            .collect();
        let mut changed = cleanup(root, live)?;
        for id in previous {
            if !has(root, id) {
                changed |= clear_removed_provider_model_defaults(root, tool, id);
            }
        }
        Ok(changed)
    })
}

fn clear_removed_provider_model_defaults(
    root: &mut serde_json::Value,
    tool: &str,
    id: &str,
) -> bool {
    let uses_provider = |value: &serde_json::Value| {
        value
            .as_str()
            .and_then(|model| model.split_once('/'))
            .is_some_and(|(provider, _)| provider == id)
    };
    if tool != "openclaw" {
        let Some(settings) = root.as_object_mut() else {
            return false;
        };
        let previous_len = settings.len();
        settings.retain(|key, value| {
            !matches!(key.as_str(), "model" | "small_model") || !uses_provider(value)
        });
        return settings.len() != previous_len;
    }
    let Some(defaults) = root
        .pointer_mut("/agents/defaults")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    if defaults.get("model").is_some_and(uses_provider) {
        defaults.remove("model");
        return true;
    }
    let Some(model) = defaults
        .get_mut("model")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    if model.get("primary").is_some_and(uses_provider) {
        model.remove("primary");
        changed = true;
    }
    if let Some(fallbacks) = model
        .get_mut("fallbacks")
        .and_then(serde_json::Value::as_array_mut)
    {
        let count = fallbacks.len();
        fallbacks.retain(|item| !uses_provider(item));
        if count != fallbacks.len() {
            if fallbacks.is_empty() {
                model.remove("fallbacks");
            }
            changed = true;
        }
    }
    if changed && model.is_empty() {
        defaults.remove("model");
    }
    changed
}

fn cleanup_hermes_provider_aliases(
    result: &mut ToolApplyResult,
    root_url: &str,
    api_key: &str,
) -> Result<()> {
    for path in hermes_config_paths() {
        if !path.exists() {
            continue;
        }
        let before = fs::read(&path)?;
        let value = serde_yaml::from_slice::<serde_yaml::Value>(&before)?;
        let mut root = value.as_mapping().cloned().unwrap_or_default();
        // A pre-existing or subsequently chosen native image binding still
        // depends on this named credential after the manifest restore.
        let keep_image_endpoint = root
            .get("image_gen")
            .and_then(|image| image["openai"]["provider"].as_str())
            .is_some_and(hermes_const_image_name);
        let original = root.clone();
        let model_key = yaml_key("model");
        if let Some(model) = root
            .get_mut(&model_key)
            .and_then(serde_yaml::Value::as_mapping_mut)
        {
            let provider_is_const = model
                .get(yaml_key("provider"))
                .and_then(serde_yaml::Value::as_str)
                .map(|provider| {
                    provider == HERMES_CONST_API_PROVIDER_ID
                        || provider == HERMES_LEGACY_CONST_API_PROVIDER_ID
                })
                .unwrap_or(false);
            let local = model
                .get(yaml_key("base_url"))
                .and_then(serde_yaml::Value::as_str)
                .map(is_const_api_local_tool_url)
                .unwrap_or(false);
            let owned_key = model
                .get(yaml_key("api_key"))
                .and_then(serde_yaml::Value::as_str)
                .map(|value| value == api_key || value == LOCAL_PLACEHOLDER_KEY)
                .unwrap_or(false);
            if provider_is_const && (local || owned_key) {
                for key in ["provider", "base_url", "api_key", "api_mode"] {
                    model.remove(yaml_key(key));
                }
            }
            if model.is_empty() {
                root.remove(&model_key);
            }
        }
        if !keep_image_endpoint
            && let Some(providers) = root
                .get_mut(yaml_key("custom_providers"))
                .and_then(serde_yaml::Value::as_sequence_mut)
        {
            providers.retain(|value| {
                let Some(provider) = value.as_mapping() else {
                    return true;
                };
                let known_name = provider
                    .get(yaml_key("name"))
                    .and_then(serde_yaml::Value::as_str)
                    .map(|name| {
                        name == CODEX_CONST_API_PROVIDER_ID || name == LEGACY_CONST_API_PROVIDER_ID
                    })
                    .unwrap_or(false);
                let local = provider
                    .get(yaml_key("base_url"))
                    .and_then(serde_yaml::Value::as_str)
                    .map(is_const_api_local_tool_url)
                    .unwrap_or(false);
                let owned_key = provider
                    .get(yaml_key("api_key"))
                    .and_then(serde_yaml::Value::as_str)
                    .map(|value| value == api_key || value == LOCAL_PLACEHOLDER_KEY)
                    .unwrap_or(false);
                !(known_name && (local || owned_key))
            });
            if providers.is_empty() {
                root.remove(yaml_key("custom_providers"));
            }
        }
        if !keep_image_endpoint {
            remove_hermes_const_api_provider_dict(&mut root);
        }
        if root == original {
            continue;
        }
        let after = serde_yaml::to_string(&serde_yaml::Value::Mapping(root))?.into_bytes();
        record_post_restore_cleanup(result, &path, before, Some(after), "hermes")?;
    }
    let _ = root_url;
    Ok(())
}

fn write_text_with_backup(
    path: &Path,
    content: &str,
    tool: &str,
    result: &mut ToolApplyBuilder,
) -> Result<()> {
    if tool_config_preview_active() {
        return observe_text(path, content, result);
    }
    let after = content.as_bytes();
    // Match the preview: a formatting-only change to a Desktop profile or a
    // Codex auth.json must not back up or rewrite the tool's credentials.
    if matches!(tool, "codex" | "claude-desktop") {
        let mut status = semantic_file_status_for(path, after)
            .map_err(|err| tool_config_file_error("parse", path, err))?;
        if status.already_configured {
            status.after_sha256.clone_from(&status.before_sha256);
            result.file_statuses.push(status);
            return Ok(());
        }
    }
    let status = file_status_for(path, after)
        .map_err(|err| tool_config_file_error("read", path, err))?;
    remember_tool_config_write(tool, path, after, result)?;
    if status.already_configured {
        result.file_statuses.push(status);
        return Ok(());
    }
    if status.exists_before {
        backup_if_exists(path, tool, &mut result.backups)
            .map_err(|err| tool_config_file_error("backup", path, err))?;
    }
    atomic_write(path, after)?;
    result.files.push(path.display().to_string());
    result.file_statuses.push(status);
    Ok(())
}

pub(crate) fn read_text_or_empty(path: &Path) -> Result<String> {
    if path.exists() {
        fs::read_to_string(path)
            .map_err(|err| tool_config_file_error("read", path, err.into()))
    } else {
        Ok(String::new())
    }
}

pub(crate) fn read_json_or_default(
    path: &Path,
    default: serde_json::Value,
) -> Result<serde_json::Value> {
    if !path.exists() {
        return Ok(default);
    }
    let raw = fs::read_to_string(path)
        .map_err(|err| tool_config_file_error("read", path, err.into()))?;
    serde_json::from_str(&raw)
        .map_err(|err| tool_config_file_error("parse", path, err.into()))
}

pub(crate) fn read_json5_or_default(
    path: &Path,
    default: serde_json::Value,
) -> Result<serde_json::Value> {
    if !path.exists() {
        return Ok(default);
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    json5::from_str(&raw).with_context(|| format!("parse json5 {}", path.display()))
}
