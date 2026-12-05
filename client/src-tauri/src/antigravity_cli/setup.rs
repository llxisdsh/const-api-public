use super::*;

const MIN_VERSION: semver::Version = semver::Version::new(1, 5, 19);

pub(super) fn supported_version(raw: &str) -> Result<semver::Version> {
    let version = semver::Version::parse(raw.trim().trim_start_matches('v')).ok()
        .context(native_text(
            "无法识别 agy 的版本。请运行 agy --version，确认已安装官方 Antigravity CLI。",
            "Could not read the agy version. Run agy --version and check that the official Antigravity CLI is installed.",
        ))?;
    ensure!(
        version >= MIN_VERSION,
        "agy {version}. {} {MIN_VERSION}{}",
        native_text("请将 Antigravity CLI 更新到", "Update Antigravity CLI to"),
        native_text(" 或更高版本后重试。", " or later and retry.")
    );
    Ok(version)
}

pub(super) fn acp_hint() -> &'static str {
    native_text(
        "当前 agy 未提供渠道所需的 ACP 登录功能。请更新官方 Antigravity CLI，再运行 agy acp --help 确认包含 --login。",
        "This agy installation does not provide the required ACP sign-in. Update the official Antigravity CLI and check that agy acp --help lists --login.",
    )
}

async fn read_inspection_pipe(pipe: impl tokio::io::AsyncRead + Unpin) -> Result<String> {
    const LIMIT: usize = 64 * 1024;
    let mut bytes = Vec::new();
    pipe.take(LIMIT as u64 + 1).read_to_end(&mut bytes).await?;
    ensure!(
        bytes.len() <= LIMIT,
        "{}",
        native_text(
            "命令返回了过多输出。请确认安装的是官方 Antigravity CLI。",
            "The command returned too much output. Check that the official Antigravity CLI is installed.",
        )
    );
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// Only local version/help output is inspected. Never use an interactive command
// or a channel credential to check the wizard's prerequisites.
async fn inspect_command(home: &Home, bin: &Path, args: &[&str]) -> Result<[String; 2]> {
    let mut child = home
        .command(bin, false)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context(cli_start_hint())?;
    let stdout = child.stdout.take().context("missing agy stdout")?;
    let stderr = child.stderr.take().context("missing agy stderr")?;
    let (stdout, stderr) =
        tokio::try_join!(read_inspection_pipe(stdout), read_inspection_pipe(stderr))
            .with_context(|| format!("agy {}", args.join(" ")))?;
    let status = child.wait().await?;
    ensure!(
        status.success(),
        "agy {} ({status}). {}",
        args.join(" "),
        if args == ["--version"] {
            cli_start_hint()
        } else {
            acp_hint()
        }
    );
    Ok([stdout, stderr])
}

#[tauri::command]
pub(crate) async fn check_antigravity_cli() -> Result<String, String> {
    let check = async {
        let bin = executable()?;
        let home = Home::new()?;
        let [output, _] = inspect_command(&home, &bin, &["--version"]).await?;
        let version = supported_version(&output)?;
        let help = inspect_command(&home, &bin, &["acp", "--help"]).await?;
        ensure!(
            help.iter()
                .flat_map(|pipe| pipe.split_ascii_whitespace())
                .any(|flag| flag == "--login"),
            "{}",
            acp_hint()
        );
        Ok::<_, anyhow::Error>(version.to_string())
    };
    tokio::time::timeout(Duration::from_secs(10), check).await
        .context(native_text(
            "本机 agy 检查超时。请在终端运行 agy --version 和 agy acp --help，然后重新检查。",
            "The local agy check timed out. Run agy --version and agy acp --help in a terminal, then check again.",
        )).and_then(|result| result).map_err(|error| format!("{error:#}"))
}
