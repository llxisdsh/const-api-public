use super::*;
use crate::model::SubscriptionOAuthSession;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tokio::{
    io::AsyncRead,
    sync::{mpsc, oneshot},
};

struct Login {
    code: oneshot::Sender<String>,
    result: oneshot::Receiver<Result<Value>>,
    proxy: bool,
}

static PENDING: LazyLock<Mutex<HashMap<String, Login>>> = LazyLock::new(Default::default);

async fn read_link(reader: impl AsyncRead + Unpin, links: mpsc::Sender<String>) {
    let mut reader = BufReader::new(reader);
    // The CLI can write the sign-in URL to either pipe. Bound diagnostics and
    // drain them without logging codes, query strings, or token exchanges.
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut reader).take(16384).read_until(b'\n', &mut line).await {
            Err(_) | Ok(0) => return,
            _ => {}
        }
        let text = String::from_utf8_lossy(&line);
        if let Some(offset) = text.find("https://accounts.google.com/") {
            let url = text[offset..]
                .split(|c: char| {
                    c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>')
                })
                .next()
                .unwrap_or("");
            if let Ok(url) = reqwest::Url::parse(url)
                && url.host_str() == Some("accounts.google.com")
            {
                let _ = links.send(url.into()).await;
                break;
            }
        }
    }
    drop(links);
    let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
}

pub(crate) async fn start(proxy: bool) -> Result<SubscriptionOAuthSession> {
    let home = Home::new()?;
    let mut child = home
        .command(&executable()?, proxy)
        .args(["acp", "--login"])
        .stderr(Stdio::piped())
        .spawn()
        .context(cli_start_hint())?;
    let (links, mut urls) = mpsc::channel(2);
    tokio::spawn(read_link(
        child.stdout.take().context("missing agy stdout")?,
        links.clone(),
    ));
    tokio::spawn(read_link(
        child.stderr.take().context("missing agy stderr")?,
        links,
    ));
    let url = tokio::time::timeout(START_TIMEOUT, urls.recv())
        .await
        .context(native_text(
            "等待 agy 生成 Google 授权链接超时。请检查此渠道的网络和系统代理选项，再重新生成链接。",
            "Timed out waiting for the Google sign-in link from agy. Check the channel’s network and system proxy setting, then generate a new link.",
        )).and_then(|url| url.context(native_text(
            "agy acp --login 已退出，未生成 Google 授权链接。请在终端运行 agy acp --help，确认包含 --login，再重新生成链接。",
            "agy acp --login exited without a Google sign-in link. Run agy acp --help, check for --login, then generate a new link.",
        )));
    let url = match url {
        Ok(url) => url,
        Err(error) => {
            let _ = child.kill().await;
            return Err(error);
        }
    };
    let state = format!("agy-{}", uuid::Uuid::new_v4().simple());
    let (code_tx, code_rx) = oneshot::channel::<String>();
    let (result_tx, result_rx) = oneshot::channel();
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).insert(
        state.clone(),
        Login {
            code: code_tx,
            result: result_rx,
            proxy,
        },
    );
    let key = state.clone();
    tokio::spawn(async move {
        let result: Result<Value> = async {
            let code = tokio::time::timeout(Duration::from_secs(15*60), code_rx).await
                .context("agy sign-in expired")?.context("agy sign-in cancelled")?;
            tokio::time::timeout(Duration::from_secs(60), async {
                let mut stdin = child.stdin.take().context("missing agy sign-in stdin")?;
                async {
                    stdin.write_all(code.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.shutdown().await
                }.await.context(ended_hint())?;
                drop(stdin);
                let status = child.wait().await?;
                ensure!(status.success(), "{} ({status})", native_text(
                    "agy 未能完成 Google 授权。请重新生成链接，并粘贴新授权页显示的完整授权码。",
                    "agy could not complete Google sign-in. Generate a new link and paste the full code from that page.",
                ));
                crate::detection::read_subscription_credential(&home.token_file())
                    .context(native_text("agy 已退出，但未能读取此渠道的登录凭证。请重新生成链接并授权。",
                        "agy exited without a readable sign-in for this channel. Generate a new link and sign in again."))
            }).await.context(native_text(
                "agy 交换授权码超时。请检查 Google 网络连接和系统代理选项，再重新生成链接。",
                "agy timed out exchanging the code. Check connectivity to Google and the system proxy setting, then generate a new link.",
            ))?
        }.await;
        if result.is_err() {
            let _ = child.kill().await;
        }
        let _ = result_tx.send(result);
        PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    });
    Ok(SubscriptionOAuthSession {
        provider: "antigravity".into(),
        auth_url: url,
        state,
        code_verifier: String::new(),
        redirect_uri: String::new(),
        callback_hint: "agy acp --login".into(),
        auto_callback: false,
    })
}

pub(crate) fn cancel(state: &str) {
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(state);
}

fn ended_hint() -> &'static str {
    native_text(
        "此次 agy 授权已过期或已结束。请重新生成链接，并使用新授权页的授权码。",
        "This agy sign-in expired or ended. Generate a new link and use the code from the new authorization page.",
    )
}

pub(crate) async fn finish(state: &str, code: &str) -> Result<ChannelConfig> {
    let code = code.trim();
    ensure!(
        !code.is_empty()
            && code.len() <= 16384
            && !code.chars().any(|c| c.is_control() || c.is_whitespace())
            && !code.contains("://"),
        "{}",
        native_text(
            "请粘贴 Google 授权页显示的完整授权码。浏览器地址不能用作 agy 授权码。",
            "Paste the full code shown on the Google authorization page. A browser URL cannot be used as the agy sign-in code."
        )
    );
    let login = PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(state)
        .context(ended_hint())?;
    login
        .code
        .send(code.into())
        .map_err(|_| anyhow!(ended_hint()))?;
    let token = login.result.await.context(ended_hint())??;
    let mut channel =
        crate::detection::prepare_subscription_token_and_import("antigravity", token)?;
    channel.v2.use_system_proxy = login.proxy;
    Ok(channel)
}
