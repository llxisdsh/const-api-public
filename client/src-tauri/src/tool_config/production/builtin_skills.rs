#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BuiltinSkill {
    Media,
    Session,
    Search,
}

impl BuiltinSkill {
    fn file(self) -> &'static str {
        match self {
            Self::Media => "skills/const-api-image/SKILL.md",
            Self::Session => "skills/const-api-session/SKILL.md",
            Self::Search => "skills/const-api-search/SKILL.md",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Media => "image_skill",
            Self::Session => "session_skill",
            Self::Search => "search_skill",
        }
    }
}

fn is_builtin_skill(path: &Path) -> bool {
    [BuiltinSkill::Media, BuiltinSkill::Session, BuiltinSkill::Search]
        .into_iter()
        .any(|skill| path.ends_with(skill.file()))
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct BuiltinSkills {
    pub(crate) media: bool,
    pub(crate) session: bool,
    pub(crate) search: bool,
}

static BUILTIN_SKILL_TOOLS: std::sync::LazyLock<BTreeMap<String, BuiltinSkills>> =
    std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../../../builtin-skill-tools.json"))
            .expect("valid bundled skill tool defaults")
    });

pub(crate) fn default_media_skill_tools() -> Vec<String> {
    BUILTIN_SKILL_TOOLS
        .iter()
        .filter(|(_, v)| v.media)
        .map(|(id, _)| id.clone())
        .collect()
}

pub(crate) fn default_session_skill_tools() -> Vec<String> {
    BUILTIN_SKILL_TOOLS
        .iter()
        .filter(|(_, v)| v.session)
        .map(|(id, _)| id.clone())
        .collect()
}

pub(crate) fn default_search_skill_tools() -> Vec<String> {
    BUILTIN_SKILL_TOOLS
        .iter()
        .filter(|(_, v)| v.search)
        .map(|(id, _)| id.clone())
        .collect()
}

impl BuiltinSkills {
    pub(crate) fn for_tool(cfg: &ClientConfig, tool: &str) -> Self {
        Self {
            media: cfg.configure_image_skill && cfg.media_skill_tools.iter().any(|id| id == tool),
            session: cfg.configure_session_skill
                && cfg.session_skill_tools.iter().any(|id| id == tool),
            search: cfg.configure_search_skill
                && cfg.search_skill_tools.iter().any(|id| id == tool),
        }
    }
}

#[tauri::command]
pub(crate) fn save_skill_tools(
    state: tauri::State<'_, crate::AppState>,
    skill: BuiltinSkill,
    tools: Vec<String>,
) -> Result<Vec<String>, String> {
    if tools.iter().any(|id| !BUILTIN_SKILL_TOOLS.contains_key(id)) {
        return Err("Unknown skill tool".into());
    }
    let tools: Vec<_> = tools
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (_, saved) = crate::commit_config_update(&state.config_path, &state.proxy_config, |cfg| {
        let selection = match skill {
            BuiltinSkill::Media => &mut cfg.media_skill_tools,
            BuiltinSkill::Session => &mut cfg.session_skill_tools,
            BuiltinSkill::Search => &mut cfg.search_skill_tools,
        };
        *selection = tools;
        Ok(selection.clone())
    })
    .map_err(|err| err.to_string())?;
    Ok(saved)
}

// Do not install in ~/.agents/skills: removing one tool's configuration would
// remove the shared capability from every other configured tool.
fn builtin_skill_paths(skill: BuiltinSkill, tool: &str) -> Result<Vec<PathBuf>> {
    if tool == "hermes" {
        return Ok(hermes_config_paths()
            .into_iter()
            .map(|path| path.with_file_name(skill.file()))
            .collect());
    }
    let root = match tool {
        "codex" => codex_home(),
        "claude" => home_dir().join(".claude"),
        "gemini" => home_dir().join(".gemini"),
        "workbuddy" | "workbuddy-ai" | "codebuddy" => {
            workbuddy_models_path(tool).with_file_name("")
        }
        "opencode" => {
            match nonempty_env_path("OPENCODE_CONFIG_DIR").filter(|_| !test_home_active()) {
                Some(dir) => resolve_tool_path_override(dir)?,
                None => xdg_tool_config_root().join("opencode"),
            }
        }
        "antigravity-cli" => home_dir().join(".gemini/antigravity-cli"),
        "copilot" => tool_home_override_or_default("COPILOT_HOME", ".copilot"),
        "cline" => home_dir().join(".cline"),
        "openclaw" => tool_home_override_or_default("OPENCLAW_STATE_DIR", ".openclaw"),
        "omp" | "prime-agent" | "droid" | "crush" => {
            terminal_agent_config_path(tool)?.with_file_name("")
        }
        "muse-code" => muse_code_paths().0.with_file_name(""),
        "t3-code" => t3_claude_home(),
        "goose" => goose_config_root(),
        "continue" => tool_home_override_or_default("CONTINUE_HOME", ".continue"),
        "openclaude" => tool_home_override_or_default("OPENCLAUDE_CONFIG_DIR", ".openclaude"),
        "jcode" => jcode_paths()?.0.with_file_name(""),
        "kilo" => home_dir().join(".kilo"),
        "pi" => tool_home_override_or_default("PI_CODING_AGENT_DIR", ".pi/agent"),
        "mistral-vibe" => tool_home_override_or_default("VIBE_HOME", ".vibe"),
        "grok-build" => tool_home_override_or_default("GROK_HOME", ".grok"),
        "qwencode" => tool_home_override_or_default("QWEN_HOME", ".qwen"),
        "kimicode" => tool_home_override_or_default("KIMI_CODE_HOME", ".kimi-code"),
        "deepseek-harness" => tool_home_override_or_default("DSH_HOME", ".dsh"),
        "mimocode" => mimocode_config_path()?.with_file_name(""),
        "reasonix" => reasonix_home_path(),
        "qoder" | "qoder-cn" => qoder_settings_path(tool)?.with_file_name(""),
        _ => return Err(anyhow!("No private skill directory for {tool}")),
    };
    Ok(vec![root.join(skill.file())])
}

#[tauri::command]
pub(crate) fn builtin_skill_content(skill: BuiltinSkill) -> Result<String, String> {
    skill_content_for_tool(skill, None)
}

fn skill_content_for_tool(skill: BuiltinSkill, tool: Option<&str>) -> Result<String, String> {
    let (template, invocation) = match skill {
        BuiltinSkill::Media => (
            include_str!("../const-api-image/SKILL.md"),
            crate::image_cli::image_skill_invocation()?,
        ),
        BuiltinSkill::Session => (
            include_str!("../const-api-session/SKILL.md"),
            session_cli::invocation()?,
        ),
        BuiltinSkill::Search => (
            include_str!("../const-api-search/SKILL.md"),
            crate::web_search::invocation(tool)?,
        ),
    };
    Ok(format!(
        "{}\n\n```json\n{invocation}\n```\n",
        template.trim_end().replace("\r\n", "\n")
    ))
}

pub(crate) fn sync_builtin_skills(
    result: &mut ToolApplyResult,
    skills: BuiltinSkills,
) -> Result<()> {
    sync_builtin_skill(BuiltinSkill::Media, result, skills.media)?;
    sync_builtin_skill(BuiltinSkill::Session, result, skills.session)?;
    sync_builtin_skill(BuiltinSkill::Search, result, skills.search)
}

fn skill_reserved_by_user(path: &Path) -> Result<bool> {
    // Inspect parents before children: either directory may point into a shared
    // collection, or the user may already have a regular file at that name.
    let skill = path.parent().context("missing skill directory")?;
    let root = skill.parent().context("missing skills root")?;
    for (entry, directory) in [(root, true), (skill, true), (path, false)] {
        match fs::symlink_metadata(entry) {
            Ok(meta) if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) => {
                return Ok(true);
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("inspect {}", entry.display())),
        }
    }
    Ok(false)
}

/// Shared by the explicit configure operation and its read-only preview.
fn sync_builtin_skill(
    skill: BuiltinSkill,
    result: &mut ToolApplyResult,
    enabled: bool,
) -> Result<()> {
    let tool = result.tool.as_str();
    if !BUILTIN_SKILL_TOOLS.contains_key(tool) {
        return Ok(());
    }
    let owned = with_tool_config_presence_files(tool, |files| {
        Ok(files
            .iter()
            .filter(|file| file.path.ends_with(skill.file()))
            .map(|file| (file.path.clone(), file.applied_sha256.clone()))
            .collect::<Vec<_>>())
    })?;
    let mut change = if enabled {
        let mut builder = ToolApplyBuilder::default();
        let content = skill_content_for_tool(skill, Some(tool)).map_err(anyhow::Error::msg)?;
        for path in builtin_skill_paths(skill, tool)? {
            let owned_here = owned.iter().find(|(file, _)| file == &path);
            let reserved = skill_reserved_by_user(&path)?
                || (path.try_exists()?
                    && match owned_here {
                        Some((_, hash)) => sha256_hex(&fs::read(&path)?) != *hash,
                        None => true,
                    });
            if reserved {
                result
                    .details
                    .insert(skill.detail().into(), "user_managed".into());
                continue;
            }
            write_text_with_backup(&path, &content, tool, &mut builder)?;
        }
        builder.finish(tool)
    } else {
        if owned.is_empty() {
            return Ok(());
        }
        // A deleted or user-edited file can still have an ownership record to clear.
        result.already_configured = false;
        restore_tool_config_from_manifest_matching(tool, |file| file.ends_with(skill.file()))?
    };
    result.already_configured &= change.file_statuses.iter().all(|status| !status.changed);
    result.files.append(&mut change.files);
    result.backups.append(&mut change.backups);
    result.file_statuses.append(&mut change.file_statuses);
    Ok(())
}
