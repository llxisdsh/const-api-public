//! Antigravity's installed CLI owns authentication and the connection to Google.
//! Confirmed continuations can resume their own isolated home and workspace.
mod catalog;
pub(crate) mod continuation;
pub(crate) mod history;
pub(crate) mod login;
pub(crate) mod message_text;
pub(crate) mod prompt;
pub(crate) mod setup;
mod structured;
#[cfg(test)]
mod tests;
pub(crate) mod tools;
#[cfg(test)]
tokio::task_local! { static TEST_CLI: tests::MockCli; }
#[cfg(test)]
pub(crate) use tests::platform_fixture_channel;

use crate::model::ChannelConfig;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use crate::native_i18n::text as native_text;
pub(crate) use catalog::{catalog, quota_windows};
const START_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_RPC_LINE: usize = crate::protocol::stream::MAX_STREAM_BYTES;

fn executable() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(cli) = tests::mock_cli() {
        return Ok(cli.node);
    }
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let mut dirs: Vec<_> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if cfg!(windows)
        && let Some(dir) = std::env::var_os("LOCALAPPDATA")
    {
        let dir = PathBuf::from(dir);
        dirs.push(dir.join("agy/bin"));
        dirs.push(dir.join("Programs/Antigravity/bin"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".gemini/bin"));
    }
    #[cfg(unix)]
    dirs.extend([
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
    ]);
    dirs.into_iter().filter(|d| d.is_absolute()).map(|d| d.join(name))
        .find(|p| p.is_file()).ok_or_else(|| anyhow!(native_text(
            "本机未找到 Antigravity CLI（agy）。请按官方指南安装，或将 agy 的目录加入 PATH 并重启 CONST API，然后重新检查。",
            "Antigravity CLI (agy) was not found. Install it using the official guide, or add its directory to PATH and restart CONST API, then check again.",
        )))
}

fn cli_start_hint() -> &'static str {
    native_text(
        "无法启动本机 Antigravity CLI。请在终端运行 agy --version，确认当前用户有执行权限。",
        "Could not start Antigravity CLI. Run agy --version in a terminal and check that your user can execute it.",
    )
}

struct Home {
    dir: Option<tempfile::TempDir>,
    home: PathBuf,
    workspace: PathBuf,
}

impl Home {
    fn new() -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("const-agy-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?;
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(home.join(".gemini/antigravity-cli"))?;
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(home.join("tmp"))?;
        std::fs::write(
            home.join(".gemini/antigravity-cli/settings.json"),
            serde_json::to_vec(&json!({
                "modelProvider":"","toolPermission":"request-review",
                "permissions":{"deny":["command(*)","read_file(*)","write_file(*)","read_url(*)","execute_url(*)"],
                    "allow":["mcp(consttools/*)"]}
            }))?,
        )?;
        Ok(Self {
            dir: Some(dir),
            home,
            workspace,
        })
    }

    fn token_file(&self) -> PathBuf {
        self.home
            .join(".gemini/antigravity-cli/antigravity-oauth-token")
    }

    fn command(&self, bin: &Path, proxy: bool) -> Command {
        let mut cmd = Command::new(bin);
        cmd.env_clear()
            .current_dir(&self.workspace)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(test)]
        if let Some(cli) = tests::mock_cli() {
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/antigravity_cli/mock-agy.mjs"))
                .env("CONST_AGY_FIXTURE_TRACE", cli.trace);
        }
        for key in [
            "PATH",
            "SystemRoot",
            "WINDIR",
            "ComSpec",
            "PATHEXT",
            "LANG",
            "LC_ALL",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("TMP", self.home.join("tmp"))
            .env("TEMP", self.home.join("tmp"))
            .env("TMPDIR", self.home.join("tmp"))
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("APPDATA", self.home.join("AppData/Roaming"))
            .env("LOCALAPPDATA", self.home.join("AppData/Local"))
            // agy's headless file store is per home. The OS keyring is shared by all channels.
            .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        if proxy {
            for key in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
                "no_proxy",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            // Go's HTTP proxy selection uses environment variables. Desktop builds can
            // have only an OS HTTPS proxy configured (including on Windows).
            if std::env::var_os("HTTPS_PROXY")
                .or_else(|| std::env::var_os("https_proxy"))
                .is_none()
            {
                let matcher = hyper_util::client::proxy::matcher::Matcher::from_system();
                if let Some(p) = matcher.intercept(&http::Uri::from_static(
                    "https://cloudcode-pa.googleapis.com",
                )) && let Ok(mut url) = reqwest::Url::parse(&p.uri().to_string())
                {
                    if let Some((user, pass)) = p.raw_auth() {
                        let _ = url.set_username(user);
                        let _ = url.set_password(Some(pass));
                    }
                    cmd.env("HTTPS_PROXY", url.as_str());
                }
            }
        } else {
            cmd.env("NO_PROXY", "*");
        }
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // The working directory can still be held by an exiting worker on Windows.
        // Remove the credential independently, including when an RPC future is cancelled.
        let token = self.token_file();
        let _ = std::fs::remove_file(&token);
        let dir = self.dir.take().expect("owned agy home");
        #[cfg(windows)]
        let root = dir.path().to_owned();
        if let Err(error) = dir.close() {
            #[cfg(windows)]
            if error.kind() != std::io::ErrorKind::NotFound {
                let cleanup = std::thread::Builder::new()
                    .name("agy-home-cleanup".into())
                    .spawn(move || {
                        for delay in [50, 200, 750, 2000] {
                            std::thread::sleep(Duration::from_millis(delay));
                            let _ = std::fs::remove_file(&token);
                            match std::fs::remove_dir_all(&root) {
                                Ok(()) => return,
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                                Err(_) => {}
                            }
                        }
                        log::warn!("could not remove the temporary agy home after process exit");
                    });
                if cleanup.is_ok() {
                    return;
                }
            }
            log::warn!("could not remove temporary agy home: {:?}", error.kind());
        }
    }
}

struct Account {
    home: Home,
    path: PathBuf,
    initial_token: Value,
    token_parked: bool,
}

impl Account {
    fn load(path: PathBuf) -> Result<Self> {
        Ok(Self::for_session(path, None)?.0)
    }

    fn cli_credential(path: &Path) -> Result<Value> {
        let value = crate::detection::read_subscription_credential(path)?;
        ensure!(
            value
                .get("auth_method")
                .is_none_or(|method| method == "consumer"),
            "this channel requires an Antigravity consumer subscription sign-in"
        );
        let credential = crate::detection::normalize_antigravity_credential_value(&value)
            .context("invalid Antigravity channel credential")?;
        let refresh = credential["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Antigravity channel needs a new agy sign-in")?;
        let expiry = time::OffsetDateTime::from_unix_timestamp(
            crate::detection::token_expiry_unix(&credential).unwrap_or(0),
        )?
        .format(&time::format_description::well_known::Rfc3339)?;
        Ok(
            json!({"auth_method":"consumer","id_token_email":credential["email"].as_str().unwrap_or(""),
            "token":{"access_token":credential["access_token"].as_str().unwrap_or(""),
                "refresh_token":refresh,"token_type":"Bearer","expiry":expiry}}),
        )
    }

    fn for_session(
        path: PathBuf,
        saved: Option<continuation::Snapshot>,
    ) -> Result<(Self, Option<String>)> {
        let file = Self::cli_credential(&path)?;
        let refresh = file["token"]["refresh_token"]
            .as_str()
            .expect("validated agy credential");
        let (home, resume_id) = match saved {
            Some(saved) if saved.credential == <[u8; 32]>::from(Sha256::digest(refresh)) => {
                (saved.home, Some(saved.session_id))
            }
            _ => (Home::new()?, None),
        };
        crate::detection::write_subscription_credential_atomically(&home.token_file(), &file)?;
        Ok((
            Self {
                home,
                path,
                initial_token: file["token"].clone(),
                token_parked: false,
            },
            resume_id,
        ))
    }

    // Only apply a rotation to the credential this process started with. A late
    // request must never replace a newer login or restore a deleted credential.
    fn save_rotation(&mut self) -> Result<()> {
        let path = self.home.token_file();
        if self.token_parked && !path.try_exists()? {
            return Ok(());
        }
        let file = crate::detection::read_subscription_credential(&path)?;
        let token = &file["token"];
        if token == &self.initial_token {
            return Ok(());
        }
        let refresh = token["refresh_token"]
            .as_str()
            .filter(|v| !v.is_empty())
            .context("agy returned an incomplete credential")?;
        let access = token["access_token"]
            .as_str()
            .filter(|v| !v.is_empty())
            .context("agy returned an incomplete credential")?;
        let expires = time::OffsetDateTime::parse(
            token["expiry"]
                .as_str()
                .context("agy token expiry missing")?,
            &time::format_description::well_known::Rfc3339,
        )?
        .unix_timestamp();
        let saved = crate::detection::read_subscription_credential(&self.path)?;
        let mut current = crate::detection::normalize_antigravity_credential_value(&saved)
            .context("Antigravity credential format changed")?;
        if current["refresh_token"] == self.initial_token["refresh_token"]
            && current["access_token"].as_str().unwrap_or("")
                == self.initial_token["access_token"].as_str().unwrap_or("")
        {
            current["access_token"] = access.into();
            current["refresh_token"] = refresh.into();
            current["expires_at_unix"] = expires.into();
            current["expired"] = token["expiry"].clone();
            current["expires_at"] = token["expiry"].clone();
            crate::detection::write_subscription_credential_atomically(&self.path, &current)?;
        }
        self.initial_token = token.clone();
        Ok(())
    }

    fn remove_cli_token(&mut self) -> Result<()> {
        match std::fs::remove_file(self.home.token_file()) {
            Ok(()) => {}
            Err(e) if self.token_parked && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("could not remove the agy session credential"),
        }
        self.token_parked = true;
        Ok(())
    }
}

pub(crate) struct RpcError {
    pub(crate) status: u16,
    detail: String,
    resume_unavailable: bool,
}

// Only returned by local capability checks, before any session/prompt.
#[derive(Debug)]
pub(crate) struct Unsupported(pub(crate) String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}
impl std::fmt::Debug for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::error::Error for RpcError {}

fn rpc_error(value: &Value) -> anyhow::Error {
    let code = value["code"].as_i64().unwrap_or(-32603);
    let msg = value["message"].as_str().unwrap_or("").to_ascii_lowercase();
    let (status, detail) = if code == -32000 || msg.contains("unauthenticated") {
        (401, "authenticate this channel with agy")
    } else if msg.contains("permission_denied") || msg.contains("code 403") {
        (403, "the account was refused access")
    } else if msg.contains("resource_exhausted") || msg.contains("code 429") {
        (429, "the upstream returned a resource limit")
    } else if code == -32602 || msg.contains("invalid_argument") {
        (400, "the requested model or input was rejected")
    } else {
        (502, "the CLI rejected the operation")
    };
    RpcError {
        status,
        resume_unavailable: !matches!(status, 401 | 403 | 429)
            && (matches!(code, -32601 | -32602 | -32002)
                || msg.contains("session not found")
                || msg.contains("conversation not found")
                || msg.starts_with("failed to read session ")
                || msg.contains("unknown session")),
        detail: format!("Antigravity ACP ({code}): {detail}"),
    }
    .into()
}

pub(crate) struct Session {
    #[cfg(windows)]
    _job: crate::tool_config::WindowsHelperJob,
    #[cfg(unix)]
    _group: SessionProcessGroup,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    account: Account,
    pub(crate) id: String,
    pub(crate) info: Value,
    pub(crate) images: bool,
    resumable: bool,
    can_list_sessions: bool,
    pub(crate) mode: SessionMode,
    pub(crate) prompt_dispatched: bool,
    tools: Vec<String>,
    next_id: u64,
    line: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    New,
    Restored,
    Live,
}

impl SessionMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Restored => "resume",
            Self::Live => "live",
        }
    }
}

pub(crate) enum Frame {
    Update(Value),
    Done(Value),
}

#[cfg(unix)]
struct SessionProcessGroup(i32);

#[cfg(unix)]
impl Drop for SessionProcessGroup {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // The ACP parent leads a new group. Its per-session workers must also
        // exit if the downstream drops this future while the prompt is running.
        unsafe {
            kill(-self.0, 9);
        }
    }
}

impl Session {
    pub(crate) async fn open(
        channel: &ChannelConfig,
        bridge: Option<&tools::ToolBridge>,
        requires_tool: bool,
    ) -> Result<Self> {
        Self::open_or_resume(channel, bridge, requires_tool, None).await
    }

    pub(crate) async fn open_or_resume(
        channel: &ChannelConfig,
        bridge: Option<&tools::ToolBridge>,
        requires_tool: bool,
        saved: Option<continuation::Snapshot>,
    ) -> Result<Self> {
        let path = crate::detection::managed_subscription_credential_path(channel)?;
        let lock = crate::detection::subscription_refresh_lock(&path)?;
        let guard = lock.lock().await;
        let (account, resume_id) = Account::for_session(path, saved)?;
        let bin = executable()?;
        let mut command = account.home.command(&bin, channel.v2.use_system_proxy);
        let workspace = &account.home.workspace;
        let agent_dir = workspace.join(".agents");
        std::fs::create_dir_all(&agent_dir)?;
        let mut rules = String::from(
            "Answer the supplied conversation. Only use the caller's tools from consttools.\n",
        );
        if requires_tool {
            rules.push_str("Call a declared client function on this turn.\n");
        }
        std::fs::write(workspace.join("AGENTS.md"), rules)?;
        command.env("CONST_AGY_GATE_EXE", std::env::current_exe()?);
        let gate_command = if cfg!(windows) {
            // Paths stay in environment variables, outside the batch source.
            let wrapper = agent_dir.join("tool-gate.cmd");
            std::fs::write(&wrapper,b"@echo off\r\nsetlocal DisableDelayedExpansion\r\n\"%CONST_AGY_GATE_EXE%\" --internal-agy-tool-gate\r\n")?;
            command.env("CONST_AGY_GATE_CMD", wrapper);
            "\"%CONST_AGY_GATE_CMD%\""
        } else {
            "exec \"$CONST_AGY_GATE_EXE\" --internal-agy-tool-gate"
        };
        let gate = json!([{"matcher":"*","hooks":[{"type":"command","command":gate_command,"timeout":10}]}]);
        let hooks = json!({"PreToolUse":gate});
        std::fs::write(
            agent_dir.join("hooks.json"),
            serde_json::to_vec(&json!({"const-api":hooks}))?,
        )?;
        command
            .args(["acp", "--include-default-customizations=false"])
            .arg("--gemini-dir")
            .arg(account.home.home.join(".gemini"));
        if bridge.is_some() {
            command.arg("--process-per-session");
        }
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().context(cli_start_hint())?;
        #[cfg(windows)]
        let job = crate::tool_config::WindowsHelperJob::for_process(
            child.raw_handle().context("missing agy process handle")?,
        )?;
        #[cfg(unix)]
        let group = SessionProcessGroup(i32::try_from(
            child.id().context("missing agy process id")?,
        )?);
        let input = child.stdin.take().context("missing agy stdin")?;
        let output = BufReader::new(child.stdout.take().context("missing agy stdout")?);
        let mut session = Self {
            #[cfg(windows)]
            _job: job,
            #[cfg(unix)]
            _group: group,
            child,
            input,
            output,
            account,
            id: String::new(),
            info: Value::Null,
            images: false,
            resumable: false,
            can_list_sessions: false,
            mode: SessionMode::New,
            prompt_dispatched: false,
            tools: bridge.map(|b| b.names.clone()).unwrap_or_default(),
            next_id: 0,
            line: Vec::new(),
        };
        let handshake = session.initialize(bridge, resume_id).await;
        let rotation = session.account.save_rotation();
        drop(guard);
        if let Err(error) = handshake.and(rotation) {
            let _ = session.finish().await;
            return Err(error);
        }
        Ok(session)
    }

    async fn initialize(
        &mut self,
        bridge: Option<&tools::ToolBridge>,
        resume_id: Option<String>,
    ) -> Result<()> {
        let init = self.call("initialize", json!({
            "protocolVersion": 1,
            "clientInfo": {"name": "const-api", "version": env!("CARGO_PKG_VERSION")},
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}
        })).await?;
        ensure!(
            init["protocolVersion"] == 1,
            "{}",
            native_text(
                "当前 agy 未提供所需的 ACP 协议版本 1。请更新官方 Antigravity CLI 后重新检测。",
                "This agy installation does not provide ACP protocol version 1. Update the official Antigravity CLI and run detection again."
            )
        );
        setup::supported_version(
            init.pointer("/agentInfo/version")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )?;
        let capabilities = &init["agentCapabilities"];
        ensure!(
            bridge.is_none() || capabilities["mcpCapabilities"]["http"] == true,
            "this agy CLI does not support HTTP MCP client tools"
        );
        self.images = capabilities["promptCapabilities"]["image"] == true;
        self.resumable = capabilities
            .pointer("/sessionCapabilities/resume")
            .or_else(|| capabilities.pointer("/session_capabilities/resume"))
            .is_some_and(|cap| cap.is_object() || cap.as_bool() == Some(true));
        self.can_list_sessions = capabilities
            .pointer("/sessionCapabilities/list")
            .or_else(|| capabilities.pointer("/session_capabilities/list"))
            .is_some_and(|cap| cap.is_object() || cap.as_bool() == Some(true));
        let servers: Vec<_> = bridge
            .into_iter()
            .map(tools::ToolBridge::descriptor)
            .collect();
        let params = json!({"cwd":self.account.home.workspace, "mcpServers":servers});
        if let Some(id) = resume_id.filter(|_| self.resumable) {
            let mut resume = params.clone();
            resume["sessionId"] = id.clone().into();
            match self.call("session/resume", resume).await {
                Ok(info) => {
                    ensure!(
                        info.is_object() && info.get("sessionId").is_none_or(|v| v == &id),
                        "agy returned a different or invalid resumed session"
                    );
                    self.id = id;
                    self.info = info;
                    self.mode = SessionMode::Restored;
                    return Ok(());
                }
                // An explicit pre-prompt refusal to restore local state can
                // recover with a new session and the caller's full history.
                Err(e)
                    if e.downcast_ref::<RpcError>()
                        .is_some_and(|e| e.resume_unavailable) => {}
                Err(e) => return Err(e),
            }
        }
        let info = self.call("session/new", params).await?;
        self.id = info["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("agy did not open an ACP session")?
            .into();
        self.info = info;
        Ok(())
    }

    async fn write(&mut self, msg: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(b'\n');
        self.input
            .write_all(&bytes)
            .await
            .context("write to agy ACP")?;
        self.input.flush().await?;
        Ok(())
    }

    pub(crate) async fn begin(&mut self, method: &str, params: Value) -> Result<u64> {
        if method == "session/prompt" {
            crate::upstream_transport::claim_inference_probe_attempt()?;
            self.prompt_dispatched = true;
        }
        self.next_id += 1;
        self.write(json!({"jsonrpc":"2.0","id":self.next_id,"method":method,"params":params}))
            .await?;
        Ok(self.next_id)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        tokio::time::timeout(START_TIMEOUT, async {
            let id = self.begin(method, params).await?;
            self.reply(id).await
        })
        .await
        .with_context(|| format!("agy {method}. {}", native_text(
            "等待 ACP 回复超时。请确认 agy acp --help 可用，并检查此渠道的网络和系统代理选项。",
            "Timed out waiting for an ACP reply. Check agy acp --help and the channel’s network and system proxy setting.",
        )))?
    }

    pub(crate) async fn reply(&mut self, id: u64) -> Result<Value> {
        loop {
            if let Frame::Done(result) = self.next(id).await? {
                return Ok(result);
            }
        }
    }

    pub(crate) async fn next(&mut self, id: u64) -> Result<Frame> {
        loop {
            let msg = self.read_message().await?;
            if let Some(frame) = self.dispatch(msg, id).await? {
                return Ok(frame);
            }
        }
    }

    // read_until preserves partial lines across a cancellation tick. Dispatch
    // completes separately so the tick cannot interrupt a JSON-RPC reply write.
    async fn read_message(&mut self) -> Result<Value> {
        self.read_message_or_eof().await?.with_context(|| native_text(
            "agy 在 ACP 请求完成前退出。请运行 agy acp --help 确认命令可用，再检查此渠道的账号和代理设置后重试。",
            "agy exited before completing the ACP request. Run agy acp --help, then check this channel’s account and proxy settings before retrying.",
        ))
    }

    async fn read_message_or_eof(&mut self) -> Result<Option<Value>> {
        let remaining = MAX_RPC_LINE + 1 - self.line.len();
        let n = (&mut self.output)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.line)
            .await?;
        if n == 0 && self.line.is_empty() {
            return Ok(None);
        }
        ensure!(
            self.line.len() <= MAX_RPC_LINE && self.line.ends_with(b"\n"),
            "invalid or oversized ACP frame"
        );
        let msg: Value = serde_json::from_slice(&self.line).context("invalid JSON from agy ACP")?;
        self.line.clear();
        ensure!(msg["jsonrpc"] == "2.0", "invalid ACP envelope");
        Ok(Some(msg))
    }

    async fn dispatch(&mut self, mut msg: Value, id: u64) -> Result<Option<Frame>> {
        if let Some(method) = msg["method"].as_str() {
            if let Some(request_id) = msg.get("id") {
                let reply = match method {
                    "session/request_permission" => {
                        json!({"result":tools::permission(&msg["params"], &self.id, &self.tools)})
                    }
                    _ => {
                        json!({"error":{"code":-32601,"message":"Client capability unavailable"}})
                    }
                };
                let mut reply = reply;
                reply["jsonrpc"] = "2.0".into();
                reply["id"] = request_id.clone();
                self.write(reply).await?;
            } else if method == "session/update"
                && msg["params"]["sessionId"].as_str() == Some(&self.id)
            {
                let update = msg["params"]["update"].take();
                if update["sessionUpdate"] == "config_option_update" {
                    // The live process can change its selected model/effort during
                    // a turn. A malformed menu must not poison the next checkout.
                    if !self.apply_config_options(&update) {
                        self.resumable = false;
                    }
                } else {
                    return Ok(Some(Frame::Update(update)));
                }
            }
            return Ok(None);
        }
        ensure!(
            msg["id"].as_u64() == Some(id),
            "unexpected agy ACP response id"
        );
        if let Some(error) = msg.get("error") {
            return Err(rpc_error(error));
        }
        if let Some(result) = msg.get_mut("result") {
            return Ok(Some(Frame::Done(result.take())));
        }
        bail!("missing agy ACP response");
    }

    pub(crate) async fn cancel(&mut self) -> Result<()> {
        self.write(
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.id}}),
        )
        .await
    }

    pub(crate) async fn finish(self) -> Result<()> {
        self.close(false).await.map(drop)
    }

    async fn park_token(&mut self) -> Result<()> {
        self.prompt_dispatched = false;
        self.line = Vec::new();
        let lock = crate::detection::subscription_refresh_lock(&self.account.path)?;
        let _guard = lock.lock().await;
        self.account.save_rotation()?;
        self.account.remove_cli_token()
    }

    async fn reactivate(&mut self, channel: &ChannelConfig) -> Result<bool> {
        let path = crate::detection::managed_subscription_credential_path(channel)?;
        if path != self.account.path || self.child.try_wait()?.is_some() {
            return Ok(false);
        }
        let lock = crate::detection::subscription_refresh_lock(&path)?;
        {
            let _guard = lock.lock().await;
            self.account.save_rotation()?;
            let file = Account::cli_credential(&path)?;
            if ["access_token", "refresh_token"]
                .iter()
                .any(|key| file["token"][*key] != self.account.initial_token[*key])
            {
                return Ok(false);
            }
            crate::detection::write_subscription_credential_atomically(
                &self.account.home.token_file(),
                &file,
            )?;
            self.account.initial_token = file["token"].clone();
            self.account.token_parked = false;
        }
        // An exiting process can still accept a pipe write. A read-only local
        // RPC fences off the previous turn before we risk sending billable input.
        match tokio::time::timeout(Duration::from_secs(2), self.confirm_session()).await {
            Ok(result) => {
                if !result? {
                    return Ok(false);
                }
            }
            Err(_) => {
                // No prompt was sent. Stop the unresponsive process immediately
                // instead of waiting a second grace period or restoring its files.
                self.resumable = false;
                self.child.start_kill()?;
                return Ok(false);
            }
        }
        self.mode = SessionMode::Live;
        Ok(true)
    }

    async fn confirm_session(&mut self) -> Result<bool> {
        let id = self
            .begin("session/list", json!({"cwd": self.account.home.workspace}))
            .await?;
        loop {
            let msg = match self.read_message_or_eof().await {
                Ok(Some(msg)) => msg,
                Ok(None) => return Ok(false),
                Err(error) => {
                    self.resumable = false;
                    return Err(error);
                }
            };
            if msg.get("method").is_some() {
                if !self.accept_idle_update(&msg) {
                    // Its private history may now extend past the confirmed
                    // transcript, even if the CLI still has the directory.
                    self.resumable = false;
                    return Ok(false);
                }
                continue;
            }
            if msg["id"].as_u64() != Some(id) {
                self.resumable = false;
                return Ok(false);
            }
            let result = &msg["result"];
            if let Some(rows) = result["sessions"].as_array() {
                if rows.iter().any(|row| row["sessionId"] == self.id) {
                    return Ok(true);
                }
                // A rule-out needs the complete list. A paginated response or
                // a refused list still leaves disk restore available.
                if result["nextCursor"].as_str().is_none_or(str::is_empty) {
                    self.resumable = false;
                }
            }
            return Ok(false);
        }
    }

    fn apply_config_options(&mut self, update: &Value) -> bool {
        let Some(options) = update.get("configOptions").filter(|v| v.is_array()) else {
            return false;
        };
        self.info["configOptions"] = options.clone();
        true
    }

    fn accept_idle_update(&mut self, msg: &Value) -> bool {
        if msg["method"] != "session/update"
            || msg.get("id").is_some()
            || msg["params"]["sessionId"] != self.id
        {
            return false;
        }
        match msg
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
        {
            Some("config_option_update") => self.apply_config_options(&msg["params"]["update"]),
            Some(
                "available_commands_update"
                | "usage_update"
                | "session_info_update"
                | "current_mode_update",
            ) => true,
            _ => false,
        }
    }

    // ACP can publish metadata after a completed turn. Consume it while idle
    // so late output or a permission request is never attributed to a new turn.
    // A closed pipe may still have a usable on-disk session.
    async fn monitor_idle(&mut self) -> bool {
        loop {
            match self.read_message_or_eof().await {
                Ok(Some(msg)) if self.accept_idle_update(&msg) => {}
                Ok(None) => return true,
                _ => return false,
            }
        }
    }

    // Prompt completion is authoritative. A failed cleanup discards the
    // workspace (Home::drop also retries credential removal on Windows).
    pub(crate) async fn close_after_turn(self, keep: bool) -> Option<continuation::Snapshot> {
        self.close(keep).await.unwrap_or_else(|error| {
            // Report the stage only. Underlying filesystem/credential errors
            // can contain private paths or provider data.
            log::warn!("[const-api][agy] continuation discarded: {error}");
            None
        })
    }

    pub(crate) async fn close(mut self, keep: bool) -> Result<Option<continuation::Snapshot>> {
        drop(self.input);
        let stopped = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        #[cfg(windows)]
        drop(self._job);
        #[cfg(unix)]
        drop(self._group);
        match stopped {
            Ok(status) => {
                status.context("could not wait for the agy process")?;
            }
            Err(_) => {
                self.resumable = false;
                if let Err(error) = self.child.kill().await
                    && self.child.try_wait().ok().flatten().is_none()
                {
                    return Err(error).context("could not stop the agy process");
                }
            }
        }
        let lock = crate::detection::subscription_refresh_lock(&self.account.path)
            .context("could not lock the agy credential")?;
        let _guard = lock.lock().await;
        self.account
            .save_rotation()
            .context("could not save agy credential rotation")?;
        if !keep || !self.resumable {
            return Ok(None);
        }
        self.account.remove_cli_token()?;
        let refresh = self.account.initial_token["refresh_token"]
            .as_str()
            .context("missing agy refresh credential")?;
        let credential = Sha256::digest(refresh).into();
        Ok(Some(continuation::Snapshot {
            home: self.account.home,
            session_id: self.id,
            credential,
        }))
    }
}
