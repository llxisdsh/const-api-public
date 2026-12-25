//! User-selected tool routing, applied on the consumer before ordinary model selection.
//! Desktop keeps its picker and bindings together in its managed gateway profile.
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::BTreeMap;

pub(crate) type ModelMap = BTreeMap<String, String>;
pub(crate) const DESKTOP_MOUNT: &str = "/tools/claude-desktop";
pub(crate) const HEADER: &str = "x-const-tool-model-map";
pub(crate) const SLOTS: [(&str, &str); 5] = [
    ("main", "const-claude-main"),
    ("sonnet", "const-claude-sonnet"),
    ("opus", "const-claude-opus"),
    ("fable", "const-claude-fable"),
    ("haiku", "const-claude-haiku"),
];

pub(crate) fn desktop_path(path: &str) -> Option<&str> {
    path.strip_prefix(DESKTOP_MOUNT)
        .filter(|p| p.starts_with("/anthropic/"))
}

pub(crate) fn desktop_url(anthropic_url: &str) -> String {
    let root = anthropic_url
        .strip_suffix("/anthropic")
        .expect("normalized Anthropic tool URL");
    format!("{root}{DESKTOP_MOUNT}/anthropic")
}

pub(crate) fn validate(map: &ModelMap) -> Result<()> {
    for (slot, target) in map {
        ensure!(
            SLOTS.iter().any(|(role, _)| role == slot),
            "unknown Claude Desktop mapping role"
        );
        ensure!(
            !target.is_empty()
                && target.len() <= 512
                && !target.chars().any(|c| c.is_whitespace() || c.is_control()),
            "invalid target model ID for {slot}"
        );
        ensure!(
            !target.to_ascii_lowercase().starts_with("const-claude-")
                && !matches!(target.as_str(), "code-cheap" | "<local-anything>"),
            "a mapped target must be a real model ID"
        );
    }
    Ok(())
}

pub(crate) fn encode(map: &ModelMap) -> Result<String> {
    validate(map)?;
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(map)?))
}

pub(crate) fn decode(encoded: &str) -> Result<ModelMap> {
    ensure!(
        encoded.len() <= 8192,
        "tool model mapping exceeds the header limit"
    );
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .context("invalid tool model mapping header")?;
    let map = serde_json::from_slice(&bytes).context("invalid tool model mapping")?;
    validate(&map)?;
    ensure!(
        !map.is_empty(),
        "empty mapping on the scoped Desktop gateway"
    );
    Ok(map)
}

pub(crate) fn take_header(
    headers: &mut reqwest::header::HeaderMap,
    required: bool,
) -> Result<Option<ModelMap>> {
    let repeated = required && headers.get_all(HEADER).iter().nth(1).is_some();
    let header = headers.remove(HEADER);
    if !required {
        return Ok(None);
    }
    ensure!(!repeated, "conflicting Desktop mapping headers");
    let header = header.context("missing Claude Desktop mapping; reconfigure the tool")?;
    decode(header.to_str()?).map(Some)
}

fn slot(model: &str) -> Option<&'static str> {
    let name = model.trim().to_ascii_lowercase();
    let name = name.strip_suffix("[1m]").unwrap_or(&name);
    if let Some((role, _)) = SLOTS.iter().find(|(_, alias)| *alias == name) {
        return Some(role);
    }
    // Desktop helpers can send a tier or a versioned Claude ID instead of the picker entry.
    if let Some((role, _)) = SLOTS[1..].iter().find(|(role, _)| name == *role) {
        return Some(role);
    }
    let leaf = name.rsplit('/').next()?;
    let id = leaf
        .strip_prefix("claude-")
        .or_else(|| leaf.strip_prefix("anthropic.claude-"))
        .or_else(|| leaf.split_once(".anthropic.claude-").map(|(_, id)| id))?;
    id.split(['-', '.', ':']).find_map(|part| {
        SLOTS[1..]
            .iter()
            .find(|(role, _)| part == *role)
            .map(|(role, _)| *role)
    })
}

pub(crate) fn from_desktop_profile(profile: &serde_json::Value) -> Result<ModelMap> {
    if !profile["inferenceGatewayBaseUrl"]
        .as_str()
        .is_some_and(|u| u.ends_with("/tools/claude-desktop/anthropic"))
    {
        return Ok(ModelMap::new());
    }
    let mut fields = profile["inferenceCustomHeaders"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.eq_ignore_ascii_case(HEADER));
    let header = fields
        .next()
        .and_then(|(_, value)| value.as_str())
        .context("missing saved Desktop model mapping")?;
    ensure!(
        fields.next().is_none(),
        "conflicting saved Desktop mapping headers"
    );
    decode(header)
}

pub(crate) fn remove_saved_mapping(profile: &mut serde_json::Value) -> bool {
    let Some(url) = profile["inferenceGatewayBaseUrl"]
        .as_str()
        .and_then(|u| u.strip_suffix("/tools/claude-desktop/anthropic"))
    else {
        return false;
    };
    let Ok(origin) = reqwest::Url::parse(url) else {
        return false;
    };
    if !origin
        .host_str()
        .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "[::1]"))
    {
        return false;
    }
    profile["inferenceGatewayBaseUrl"] = format!("{url}/anthropic").into();
    if let Some(headers) = profile
        .get_mut("inferenceCustomHeaders")
        .and_then(serde_json::Value::as_object_mut)
    {
        headers.retain(|k, _| !k.eq_ignore_ascii_case(HEADER));
        if headers.is_empty() {
            profile
                .as_object_mut()
                .unwrap()
                .remove("inferenceCustomHeaders");
        }
    }
    if let Some(rows) = profile
        .get_mut("inferenceModels")
        .and_then(serde_json::Value::as_array_mut)
    {
        rows.retain(|row| {
            !SLOTS
                .iter()
                .any(|(_, alias)| row["name"] == *alias || row == *alias)
        });
    }
    true
}

pub(crate) fn picker_id<'a>(requested: &'a str, map: &ModelMap) -> &'a str {
    // Tier aliases used by Desktop helpers resolve to the same metadata and
    // model as their subsequent Messages request.
    slot(requested)
        .filter(|role| map.contains_key(*role))
        .and_then(|role| SLOTS.iter().find(|(key, _)| *key == role))
        .map_or(
            crate::config::without_context_hint(requested),
            |(_, alias)| alias,
        )
}

pub(crate) fn is_picker_alias(id: &str) -> bool {
    let id = crate::config::without_context_hint(id);
    SLOTS
        .iter()
        .any(|(_, alias)| id.eq_ignore_ascii_case(alias))
}

pub(crate) fn configure_profile(
    profile: &mut serde_json::Value,
    previous: &serde_json::Value,
    map: &ModelMap,
    native: Vec<serde_json::Value>,
    models: &[crate::tool_model_metadata::ToolModelInfo],
    config: &crate::model::ClientConfig,
) -> Result<ModelMap> {
    use serde_json::Value;
    let mut headers = match previous.get("inferenceCustomHeaders") {
        None => Default::default(),
        Some(Value::Object(fields)) => fields.clone(),
        Some(_)
            if previous["inferenceGatewayBaseUrl"]
                .as_str()
                .is_some_and(|url| url.ends_with("/tools/claude-desktop/anthropic")) =>
        {
            Default::default()
        }
        Some(_) => anyhow::bail!("invalid Desktop inference headers"),
    };
    let map = visible_mapping(map, models);
    headers.retain(|k, _| !k.eq_ignore_ascii_case(HEADER));
    if !map.is_empty() {
        headers.insert(HEADER.into(), encode(&map)?.into());
        profile["inferenceGatewayBaseUrl"] = desktop_url(
            profile["inferenceGatewayBaseUrl"]
                .as_str()
                .expect("gateway URL"),
        )
        .into();
    }
    if headers.is_empty() {
        profile
            .as_object_mut()
            .expect("profile object")
            .remove("inferenceCustomHeaders");
    } else {
        profile["inferenceCustomHeaders"] = headers.into();
    }

    let entries = picker_entries(config, &map, native, models, false);
    if entries.is_empty() {
        profile
            .as_object_mut()
            .expect("profile object")
            .remove("inferenceModels");
    } else {
        profile["inferenceModels"] = Value::Array(entries);
    }
    Ok(map)
}

fn visible_mapping(
    map: &ModelMap,
    models: &[crate::tool_model_metadata::ToolModelInfo],
) -> ModelMap {
    let policy = models.iter().find_map(|m| m.presentation.as_deref());
    map.iter()
        .filter(|(_, target)| {
            !policy.is_some_and(|p| p.rank(&crate::config::public_model_name(target)).1)
        })
        .map(|(role, target)| (role.clone(), target.clone()))
        .collect()
}

fn picker_entries(
    config: &crate::model::ClientConfig,
    map: &ModelMap,
    native: Vec<serde_json::Value>,
    models: &[crate::tool_model_metadata::ToolModelInfo],
    live_only: bool,
) -> Vec<serde_json::Value> {
    use serde_json::json;
    let mut entries = Vec::new();
    let mut mapped = BTreeMap::new();
    for (role, alias) in SLOTS {
        if let Some(target) = map.get(role) {
            let limits =
                crate::tool_model_metadata::available_route_token_limits(config, target, models);
            if live_only && limits.is_none() {
                continue;
            }
            // A refresh with no inventory must preserve known capabilities of
            // an unchanged saved binding, never borrow them for a new target.
            let large = limits.map_or_else(
                || {
                    models.is_empty()
                        && native.iter().any(|entry| {
                            entry["name"] == alias
                                && entry["supports1m"] == true
                                && (entry["labelOverride"] == *target
                                    || entry["labelOverride"] == format!("{role} → {target}"))
                        })
                },
                |(_, large)| large,
            );
            let mut entry = json!({"name":alias, "labelOverride":target, "supports1m":large});
            if large && crate::config::without_context_hint(target) != target {
                entry["prefer1m"] = true.into();
            }
            if role == "main" {
                entries.push(entry);
            } else {
                entry["anthropicFamilyTier"] = role.into();
                entry["isFamilyDefault"] = true.into();
                entry["labelOverride"] = format!("{role} → {target}").into();
                mapped.insert(role, entry);
            }
        }
    }
    for entry in native {
        let name = entry
            .as_str()
            .or_else(|| entry["name"].as_str())
            .unwrap_or("");
        // Empty inventory refreshes can reuse the old picker. Rebuild our rows
        // from the current bindings, never resurrect a deleted mapping.
        if let Some((role, _)) = SLOTS.iter().find(|(_, alias)| *alias == name) {
            if let Some(replacement) = mapped.remove(role) {
                entries.push(replacement);
            }
            continue;
        }
        if let Some(role) = slot(name).filter(|role| map.contains_key(*role)) {
            if let Some(replacement) = mapped.remove(role) {
                entries.push(replacement);
            }
        } else {
            entries.push(entry);
        }
    }
    for (role, _) in SLOTS {
        if let Some(entry) = mapped.remove(role) {
            entries.push(entry);
        }
    }
    entries
}

// Use the same picker projection for the optional gateway discovery endpoints.
// The saved preference may outlive a route; only advertise live targets here.
pub(crate) fn directory_rows(
    config: &crate::model::ClientConfig,
    inventory: &serde_json::Value,
    map: &ModelMap,
) -> Vec<serde_json::Value> {
    let models = crate::tool_model_metadata::tool_models_from_response(inventory);
    // A fully hidden inventory has no surviving row to carry its presentation
    // policy. Do not reconstruct a public directory from the bare catalog.
    if models.is_empty() {
        return Vec::new();
    }
    let native = crate::tool_config::claude_desktop_inference_models(config, &models);
    let map = visible_mapping(map, &models);
    picker_entries(config, &map, native, &models, true).into_iter().filter_map(|entry| {
        let id = entry["name"].as_str()?;
        let mut row = serde_json::json!({"id":id, "type":"model", "display_name":entry["labelOverride"], "supports_1m":entry["supports1m"]});
        if let Some(role) = entry.get("anthropicFamilyTier") {
            row["anthropic_family_tier"] = role.clone();
            row["is_family_default"] = true.into();
        }
        Some(row)
    }).collect()
}

pub(crate) fn rewrite_body(body: Bytes, map: &ModelMap) -> Result<Bytes> {
    #[derive(Deserialize)]
    struct Request<'a> {
        #[serde(borrow)]
        model: &'a RawValue,
    }
    let field = serde_json::from_slice::<Request>(&body)
        .context("expected one top-level Messages model")?
        .model
        .get();
    let model: String = serde_json::from_str(field).context("expected a model ID")?;
    let target = slot(&model).and_then(|role| map.get(role));
    let Some(target) = target else {
        ensure!(
            !model.to_ascii_lowercase().starts_with("const-claude-"),
            "this Desktop model mapping is no longer configured"
        );
        return Ok(body);
    };
    if *target == model {
        return Ok(body);
    }
    let replacement = serde_json::to_vec(target)?;
    let len = body.len() - field.len() + replacement.len();
    ensure!(
        len <= crate::MODEL_MESSAGE_MAX_BYTES,
        "mapped request exceeds the model message limit"
    );
    // RawValue borrows this exact token from body. Keep all history, cache breakpoints
    // and unknown fields byte-identical without building a second conversation tree.
    let start = field.as_ptr() as usize - body.as_ptr() as usize;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&body[..start]);
    out.extend_from_slice(&replacement);
    out.extend_from_slice(&body[start + field.len()..]);
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_mapping_directory_and_profile_use_visible_routable_targets() {
        use serde_json::{Value, json};
        let mut config = crate::default_config();
        config.allow_model_substitution = false;
        let inventory = json!({
            "data":[{"id":"gemini-4-neon","const_api":{"max_context_tokens":1048576,"supports_1m":true}},
                {"id":"claude-sonnet-5-5"},{"id":"gpt-5.6-sol"},{"id":"gpt-6.2-astra"}],
            "const_api_model_presentation":{"schema_version":1,"rules":[{"pattern":"hidden-model","hidden":true}]}
        });
        let models = crate::tool_model_metadata::tool_models_from_response(&inventory);
        let map = ModelMap::from([
            ("main".into(), "GEMINI-4-NEON[1m]".into()),
            ("opus".into(), "gpt-6.2-astra".into()),
            ("sonnet".into(), "hidden-model".into()),
        ]);
        let mut profile = json!({"inferenceGatewayBaseUrl":"http://127.0.0.1:1/anthropic"});
        let native = crate::tool_config::claude_desktop_inference_models(&config, &models);
        let effective =
            configure_profile(&mut profile, &Value::Null, &map, native, &models, &config).unwrap();
        assert!(!effective.contains_key("sonnet"));
        assert_eq!(from_desktop_profile(&profile).unwrap(), effective);
        assert_eq!(profile["inferenceModels"][0]["prefer1m"], true);
        let rows = directory_rows(&config, &inventory, &map);
        assert!(
            rows.iter()
                .any(|r| r["id"] == "const-claude-main" && r["supports_1m"] == true)
        );
        assert!(
            rows.iter()
                .any(|r| r["id"] == "const-claude-opus" && r["supports_1m"] == false)
        );
        assert!(rows.iter().any(|r| r["id"] == "claude-sonnet-5-5"));

        config.account_platform_id = "fixture-platform".into();
        config.account_user_id = "fixture-user".into();
        config.account_device_api_key = "fixture-device".into();
        let key = crate::model_compatibility::model_compatibility_profile_key(
            &config.account_platform_id,
            &config.account_user_id,
        )
        .unwrap();
        config.model_compatibility_profiles.insert(
            key,
            crate::model::LocalModelCompatibilityProfile {
                model_groups: vec![crate::model::ModelCompatibilityGroupConfig {
                    id: "group".into(),
                    models: vec!["fixture-target".into(), "fixture-supply".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let inventory = json!({"data":[{"id":"fixture-supply"}]});
        let target = ModelMap::from([("opus".into(), "fixture-target".into())]);
        assert!(directory_rows(&config, &inventory, &target).is_empty());
        config.allow_model_substitution = true;
        assert!(
            directory_rows(&config, &inventory, &target)
                .iter()
                .any(|r| r["id"] == "const-claude-opus")
        );
    }

    #[test]
    fn desktop_mapping_preserves_history_and_maps_only_once() {
        let map = ModelMap::from([
            ("sonnet".into(), "claude-opus-5-5".into()),
            ("opus".into(), "gemini-4-neon".into()),
        ]);
        let input = r#"{ "messages": [{"model":"const-claude-sonnet","content":"keep this spacing"}], "model" : "const-claude-sonnet[1m]", "extra": 1.00 }"#;
        assert_eq!(
            rewrite_body(Bytes::from_static(input.as_bytes()), &map)
                .unwrap()
                .as_ref(),
            input
                .replace("\"const-claude-sonnet[1m]\"", "\"claude-opus-5-5\"")
                .as_bytes()
        );
        assert!(
            rewrite_body(
                Bytes::from_static(br#"{"model":"const-claude-main"}"#),
                &map
            )
            .is_err()
        );
        assert!(
            rewrite_body(
                Bytes::from_static(br#"{"model":"sonnet","model":"haiku"}"#),
                &map
            )
            .is_err()
        );
        let ordinary = Bytes::from_static(br#"{"model":"claude-haiku-5-5"}"#);
        assert_eq!(
            rewrite_body(ordinary.clone(), &map).unwrap().as_ptr(),
            ordinary.as_ptr()
        );
        assert!(desktop_path("/tools/claude-desktop/api/settings").is_none());
        assert!(validate(&ModelMap::from([("other-tool".into(), "model".into())])).is_err());
    }
}
