use super::*;
use crate::model::QuotaWindow;
use serde_json::Map;

fn select<'a>(info: &'a Value, category: &str) -> Option<&'a Value> {
    info["configOptions"].as_array()?.iter().find(|entry| {
        entry["type"] == "select" && (entry["category"] == category || entry["id"] == category)
    })
}

fn options(rows: &Value, output: &mut Map<String, Value>) {
    for row in rows.as_array().into_iter().flatten() {
        if let Some(id) = row["value"].as_str().filter(|id| !id.is_empty()) {
            output.insert(
                id.into(),
                row.get("name").cloned().unwrap_or_else(|| id.into()),
            );
        } else if row["options"].is_array() {
            options(&row["options"], output);
        }
    }
}

fn offered(info: &Value) -> Result<Map<String, Value>> {
    let mut ids = Map::new();
    if let Some(option) = select(info, "model") {
        options(&option["options"], &mut ids);
    }
    for row in info
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(id) = row["modelId"].as_str().filter(|id| !id.is_empty()) {
            ids.entry(id)
                .or_insert_with(|| row.get("name").cloned().unwrap_or_else(|| id.into()));
        }
    }
    ensure!(
        !ids.is_empty(),
        "{}",
        native_text(
            "agy 已连接，但此账号未返回可用模型。请确认 Google 授权使用了有 Antigravity 订阅的账号，再重新检测。",
            "agy connected but returned no models for this account. Check which Google account has the Antigravity subscription, then run detection again.",
        )
    );
    Ok(ids)
}

pub(crate) async fn catalog(channel: &ChannelConfig) -> Result<Map<String, Value>> {
    let session = Session::open(channel, None, false).await?;
    let models = offered(&session.info);
    session.finish().await?;
    models
}

pub(crate) struct SelectedModel {
    pub(crate) id: String,
    pub(crate) hide_thoughts: bool,
    pub(crate) disable_adjustment: Option<String>,
}

// Option values belong to the selected model and can change after set_model.
// Return the wire spelling, including when the menu nests its options in groups.
fn disabled_thought_choice(info: &Value) -> Option<(String, bool)> {
    let mut choices = Map::new();
    options(&select(info, "thought_level")?["options"], &mut choices);
    for (exact, levels) in [
        (true, &["disabled", "none", "off"][..]),
        (
            false,
            &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"][..],
        ),
    ] {
        for level in levels {
            if let Some(value) = choices.keys().find(|key| key.eq_ignore_ascii_case(level)) {
                return Some((value.clone(), exact));
            }
        }
    }
    None
}

impl Session {
    pub(crate) async fn choose_model(
        &mut self,
        request: &crate::antigravity_models::AcpModelRequest<'_>,
    ) -> Result<SelectedModel> {
        let model = request.id;
        let effort = request.effort.as_deref();
        let ids = offered(&self.info)?;
        let mut target = model.to_owned();
        let mut level = effort.filter(|level| *level != "auto");
        let mut disable_adjustment = None;
        // If the CLI exposes a specific depth as a model ID prefer that exact
        // route. Otherwise select the family and consult its refreshed effort menu.
        if request.selector != model && ids.contains_key(request.selector) {
            target = request.selector.to_owned();
            level = None;
        } else if let Some(effort) = level
            && ids.contains_key(&format!("{model}-{effort}"))
        {
            target = format!("{model}-{effort}");
            level = None;
        }
        ensure!(
            ids.contains_key(&target),
            Unsupported(format!(
                "model {target} is unavailable to this agy ACP session"
            ))
        );
        if let Some((_, fixed)) = target.rsplit_once('-')
            && matches!(
                fixed,
                "high" | "medium" | "low" | "xhigh" | "max" | "minimal"
            )
            && let Some(requested) = level
        {
            if requested == "disabled" {
                disable_adjustment = Some(format!(
                    "agy keeps this model's fixed {fixed} reasoning level; thought summaries are omitted"
                ));
            } else {
                ensure!(
                    fixed == requested,
                    Unsupported(format!(
                        "model {target} has a fixed {fixed} reasoning level"
                    ))
                );
            }
            level = None;
        }
        let mut config_values = Map::new();
        if let Some(config) = select(&self.info, "model") {
            options(&config["options"], &mut config_values);
        }
        if config_values.contains_key(&target) {
            self.set_option("model", &target).await?;
        } else if select(&self.info, "model")
            .and_then(|option| option["currentValue"].as_str())
            .or_else(|| {
                self.info
                    .pointer("/models/currentModelId")
                    .and_then(Value::as_str)
            })
            != Some(target.as_str())
        {
            // Legacy peers can publish the selected model's menu before an
            // empty RPC reply. Forget the old menu before sending the request.
            self.info["configOptions"] = Value::Null;
            let result = self
                .call(
                    "session/set_model",
                    json!({"sessionId":self.id,"modelId":target}),
                )
                .await?;
            if let Some(options) = result.get("configOptions") {
                self.info["configOptions"] = options.clone();
            }
            self.info["models"]["currentModelId"] = target.clone().into();
        }
        if level == Some("disabled") {
            if let Some((wire_value, exact)) = disabled_thought_choice(&self.info) {
                self.set_option("thought_level", &wire_value).await?;
                if !exact {
                    disable_adjustment = Some(format!(
                        "agy offers no off setting; used its lowest offered level ({wire_value}) and omitted thought summaries"
                    ));
                }
            } else {
                disable_adjustment = Some("agy offers no applicable thought level; kept the model default and omitted thought summaries".into());
            }
        } else if let Some(level) = level {
            self.set_option("thought_level", level).await?;
        }
        if request.disabled
            && let Some(pinned) = effort.filter(|e| *e != "disabled")
        {
            disable_adjustment = Some(format!(
                "the explicit model selector keeps {pinned} reasoning; thought summaries are omitted"
            ));
        }
        Ok(SelectedModel {
            id: target,
            hide_thoughts: request.disabled || request.omit_thoughts,
            disable_adjustment,
        })
    }

    async fn set_option(&mut self, category: &str, value: &str) -> Result<()> {
        let config = select(&self.info, category).ok_or_else(|| {
            Unsupported(format!("agy offers no {category} setting for this model"))
        })?;
        let mut choices = Map::new();
        options(&config["options"], &mut choices);
        ensure!(
            choices.contains_key(value),
            Unsupported(format!(
                "agy does not offer {category}={value} for this model"
            ))
        );
        if config["currentValue"] != value {
            let result = self
                .call(
                    "session/set_config_option",
                    json!({"sessionId":self.id,"configId":config["id"],"value":value}),
                )
                .await?;
            ensure!(
                select(&result, category).is_some_and(|updated| updated["currentValue"] == value),
                "agy did not apply the selected {category}"
            );
            self.info["configOptions"] = result["configOptions"].clone();
        }
        Ok(())
    }
}

pub(crate) async fn quota_windows(
    channel: &ChannelConfig,
    catalog: &Value,
) -> Result<Vec<QuotaWindow>> {
    let path = crate::detection::managed_subscription_credential_path(channel)?;
    let lock = crate::detection::subscription_refresh_lock(&path)?;
    let _guard = lock.lock().await;
    let mut account = Account::load(path)?;
    let mut child = account
        .home
        .command(&executable()?, channel.v2.use_system_proxy)
        .args([
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            "25s",
        ])
        .stdin(Stdio::null())
        .spawn()
        .context(cli_start_hint())?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing agy usage output")?
        .take(MAX_RPC_LINE as u64 + 1);
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(START_TIMEOUT, async {
        stdout.read_to_end(&mut bytes).await?;
        ensure!(bytes.len() <= MAX_RPC_LINE, "agy usage report too large");
        ensure!(
            child.wait().await?.success(),
            "{}", native_text("agy /usage 未能读取账号额度。请检查此渠道的登录状态和系统代理选项后重试。",
                "agy /usage could not read account usage. Check the channel’s sign-in and system proxy setting, then retry.")
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context(native_text("agy /usage 查询额度超时。请检查网络和系统代理选项后重试。",
        "agy /usage timed out. Check connectivity and the system proxy setting, then retry."))
    .and_then(|r| r);
    if result.is_err() {
        let _ = child.kill().await;
    }
    let rotation = account.save_rotation();
    result?;
    rotation?;
    parse_quota(
        &serde_json::from_slice(&bytes).context("invalid agy /usage output")?,
        catalog,
    )
}

fn parse_quota(report: &Value, catalog: &Value) -> Result<Vec<QuotaWindow>> {
    ensure!(
        report["status"] == "SUCCESS" && report["command"]["name"] == "usage",
        "agy did not return an account usage report"
    );
    let groups = report
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .context("agy usage groups unavailable")?;
    let catalog = catalog.as_object().context("invalid agy model catalog")?;
    let mut windows = Vec::new();
    for group in groups {
        let pool = group["displayName"]
            .as_str()
            .or_else(|| group["display_name"].as_str())
            .or_else(|| group["name"].as_str())
            .unwrap_or("Quota");
        let description = group["description"].as_str().unwrap_or("");
        let list = description
            .strip_prefix("Models within this group:")
            .unwrap_or(pool.trim_end_matches(" models"));
        let names: Vec<_> = list
            .split(',')
            .flat_map(|s| s.split(" and "))
            .map(|s| s.trim().trim_end_matches('.'))
            .collect();
        let model_ids: Vec<_> = catalog
            .iter()
            .filter(|(id, name)| {
                let name = name.as_str().unwrap_or(id);
                let family = name
                    .rsplit_once(" (")
                    .filter(|(_, level)| {
                        matches!(
                            level.to_ascii_lowercase().as_str(),
                            "high)" | "medium)" | "low)" | "xhigh)" | "max)" | "minimal)"
                        )
                    })
                    .map_or(name, |v| v.0);
                names.iter().any(|n| {
                    n.eq_ignore_ascii_case(id)
                        || n.eq_ignore_ascii_case(name)
                        || n.eq_ignore_ascii_case(family)
                })
            })
            .map(|(id, _)| id)
            .collect();
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            if bucket["disabled"] == true {
                continue;
            }
            let Some(id) = bucket["bucketId"]
                .as_str()
                .or(bucket["bucket_id"].as_str())
                .or(bucket["id"].as_str())
            else {
                continue;
            };
            let remaining = &bucket["remaining"];
            let fraction = bucket["remainingFraction"]
                .as_f64()
                .or(bucket["remaining_fraction"].as_f64())
                .or(remaining["remainingFraction"].as_f64())
                .or(remaining["remaining_fraction"].as_f64())
                .or_else(|| {
                    (remaining["case"] == "remainingFraction")
                        .then(|| remaining["value"].as_f64())
                        .flatten()
                });
            let Some(ratio) = fraction.filter(|v| (0.0..=1.0).contains(v)) else {
                continue;
            };
            let reset = bucket.get("resetTime").or_else(|| bucket.get("reset_time"));
            let window = QuotaWindow {
                source: "antigravity_agy_usage".into(),
                window: format!("{pool}:{id}"),
                remaining_ratio: ratio,
                used_percent: (1.0 - ratio) * 100.0,
                reset_at_unix: reset
                    .and_then(|v| crate::detection::token_expiry_unix(&json!({"expires_at":v})))
                    .unwrap_or_default(),
                checked_at_unix: crate::now_unix(),
                ..Default::default()
            };
            if model_ids.is_empty() {
                windows.push(window);
            } else {
                windows.extend(model_ids.iter().map(|id| QuotaWindow {
                    model: Some((*id).clone()),
                    ..window.clone()
                }));
            }
        }
    }
    ensure!(
        !windows.is_empty(),
        "agy reported no measured quota buckets"
    );
    Ok(windows)
}
