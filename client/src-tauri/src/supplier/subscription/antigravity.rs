#[cfg(test)]
pub(crate) async fn forward_antigravity_subscription_request(
    client: &Client,
    channel: &ChannelConfig,
    path: &str,
    body: &str,
    upstream_override: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    forward_antigravity_subscription_request_with_cache_identity(
        client,
        channel,
        path,
        body,
        upstream_override,
        None,
    )
    .await
}

async fn forward_antigravity_subscription_request_with_cache_identity(
    client: &Client,
    channel: &ChannelConfig,
    path: &str,
    body: &str,
    upstream_override: Option<&str>,
    cache_identity: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let requested_model = channel_upstream_model_for_request(
        channel,
        requested_model_from_body_or_path(body, path).as_deref(),
    );
    let model = crate::antigravity_models::canonical_model_id(&requested_model);
    if subscription_inbound_protocol(path).is_none() {
        return Ok(subscription_wire_error_response(
            404,
            "subscription_path_not_supported",
            &format!("Antigravity subscription could not identify the inbound protocol: {path}"),
        ));
    }
    let (token, credential, _) =
        ensure_antigravity_subscription_access_token(client, channel).await?;
    let project_id = json_string(&credential, &["project_id"])
        .or_else(|| json_string(&credential, &["cloudaicompanionProject"]))
        .unwrap_or_default();
    let count_tokens = is_gemini_count_tokens_path(path);
    if project_id.is_empty() && !count_tokens {
        anyhow::bail!(
            "Antigravity credential is missing project_id; detect the channel again or re-authorize it"
        );
    }
    let conversion_body = if count_tokens {
        json_body_without_stream(body).unwrap_or_else(|_| body.to_string())
    } else {
        json_body_with_stream(body, false).unwrap_or_else(|_| body.to_string())
    };
    let conversion = upstream_request_for_api_format_with_profiles_report(
        "gemini_native",
        path,
        &conversion_body,
        &model,
        &channel.capability_profiles,
    )
    .map_err(request_conversion_failure)?;
    let mut improvement_faults = conversion.faults;
    let tool_mapping = conversion.tool_mapping;
    if is_gemini_embed_content_path(path) {
        let summary = "Antigravity account subscription does not expose a native embedContent transport; generation compatibility was attempted";
        log::debug!(
            "[const-api][subscription] endpoint adjustment endpoint=antigravity code=special_operation_approximated path={path}"
        );
        improvement_faults.push(ImprovementFault::endpoint_adjustment(
            "special_operation_approximated",
            "google",
            "antigravity_subscription",
            "gemini_native",
            "gemini_native",
            &model,
            path,
            summary,
        ));
    }
    let native_body = conversion.body;
    let inbound_protocol = conversion.inbound_protocol;
    let target_protocol = conversion.target_protocol;
    let prepared = crate::antigravity_models::prepare_subscription_request(
        &credential,
        &requested_model,
        body,
        &native_body,
    )?;
    let model = prepared.canonical_model;
    let upstream_model = prepared.upstream_model;
    let native_body = prepared.native_body;
    let upstream_body = if count_tokens {
        let (native, omitted) =
            antigravity_count_tokens_request(&native_body).map_err(request_conversion_failure)?;
        if !omitted.is_empty() {
            let summary = format!(
                "Antigravity countTokens omitted unsupported generation controls: {}",
                omitted.join(", ")
            );
            improvement_faults.push(ImprovementFault::endpoint_adjustment(
                "gemini_count_tokens_generation_controls_omitted",
                "google",
                "antigravity_count_tokens",
                "gemini_native",
                "gemini_native",
                &model,
                "$",
                &summary,
            ));
        }
        serde_json::json!({"request": native}).to_string()
    } else {
        let native_body =
            crate::antigravity_models::normalize_antigravity_gemini_history(&model, &native_body)?;
        gemini_native_body_to_antigravity_body_with_cache_identity(
            &native_body,
            &upstream_model,
            &project_id,
            cache_identity,
        )?
    };
    let urls = if let Some(override_url) = upstream_override {
        vec![antigravity_subscription_operation_url(
            override_url.to_string(),
            count_tokens,
        )]
    } else {
        antigravity_runtime_urls(
            None,
            if count_tokens {
                "countTokens"
            } else {
                "generateContent"
            },
        )
    };
    let (status, content_type, raw, headers, url) = send_antigravity_body_with_fallback(
        client,
        channel,
        &urls,
        "application/json",
        token.clone(),
        upstream_body.clone(),
        ANTIGRAVITY_OAUTH_TOKEN_URL,
    )
    .await?;
    if let Some(fault) = ImprovementFault::unrecovered_provider_rejection(
        "antigravity",
        &url,
        &inbound_protocol,
        &target_protocol,
        &model,
        status,
        &raw,
    ) {
        improvement_faults.push(fault);
    }
    let upstream_usage = upstream_usage_from_response("gemini_native", raw.as_bytes());
    let wire_bytes = raw.len();
    let response_body = if (200..300).contains(&status) && count_tokens {
        raw
    } else if (200..300).contains(&status) {
        let native_raw = antigravity_body_to_native_body(&raw).unwrap_or_else(|| raw.clone());
        let native_raw =
            crate::antigravity_models::canonicalize_native_response_body(&native_raw, &model)
                .unwrap_or(native_raw);
        let converted = response_body_from_target_as_inbound_with_report_with_tools(
            &native_raw,
            &inbound_protocol,
            &target_protocol,
            &model,
            &tool_mapping,
        )
        .map_err(|error| response_conversion_failure(false, false, error))?;
        improvement_faults.extend(converted.faults);
        converted.body
    } else {
        raw
    };
    let returned_bytes = response_body.len();
    let mut payload = subscription_wire_response_payload_with_owned_headers(
        status,
        &content_type,
        response_body,
        &headers,
        (200..300).contains(&status) && !count_tokens,
    );
    // Generation sends the resolved wire ID. The countTokens envelope has no model field.
    payload.insert("upstream_request_bytes".into(), upstream_body.len().into());
    payload.insert("response_wire_bytes".into(), wire_bytes.into());
    payload.insert("response_body_bytes".into(), returned_bytes.into());
    if !count_tokens {
        payload.insert("upstream_model".into(), upstream_model.into());
    }
    attach_improvement_faults(&mut payload, &improvement_faults);
    attach_upstream_usage(&mut payload, upstream_usage.as_ref());
    Ok(payload)
}

pub(crate) fn normalize_antigravity_function_schemas(
    request: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let Some(tools) = request
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Ok(());
    };
    for tool in tools {
        for key in ["functionDeclarations", "function_declarations"] {
            let Some(declarations) = tool.get_mut(key).and_then(serde_json::Value::as_array_mut)
            else {
                continue;
            };
            for declaration in declarations
                .iter_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                if !declaration.contains_key("parameters")
                    && let Some(schema) = declaration
                        .remove("parametersJsonSchema")
                        .or_else(|| declaration.remove("parameters_json_schema"))
                {
                    declaration.insert("parameters".into(), schema);
                }
                if let Some(schema) = declaration.get_mut("parameters") {
                    lower_antigravity_parameter_schema(schema, false)?;
                }
            }
        }
    }
    Ok(())
}

// The subscription uses a protobuf Schema. Adapt only schema nodes. Property
// names and literal data in default/enum can themselves look like keywords.
fn lower_antigravity_parameter_schema(
    schema: &mut serde_json::Value,
    inherited_draft4: bool,
) -> Result<()> {
    let Some(node) = schema.as_object_mut() else {
        return Ok(());
    };
    // Copilot attaches MCP header metadata to parameter schemas. The private
    // protobuf accepts neither vendor extensions nor JSON Schema comments.
    node.retain(|key, _| key != "$comment" && !key.starts_with("x-"));
    let dialect = node.remove("$schema");
    let draft4 =
        dialect
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .map_or(inherited_draft4, |uri| {
                matches!(
                    uri.trim_end_matches('#'),
                    "http://json-schema.org/draft-04/schema"
                        | "https://json-schema.org/draft-04/schema"
                )
            });
    // Both keywords were introduced in draft 6. In draft 4 they are annotations.
    if let Some(names) = node.remove("propertyNames")
        && !draft4
    {
        // Every JSON object key already satisfies a plain string schema.
        let unrestricted = names == true
            || names.as_object().is_some_and(|rule| {
                rule.is_empty()
                    || (rule.len() == 1 && rule.get("type").is_some_and(|v| v == "string"))
            });
        if !unrestricted {
            if names == false {
                node.remove("max_properties");
                node.insert("maxProperties".into(), 0.into());
            }
            crate::antigravity_models::append_antigravity_schema_hint(
                node,
                "propertyNames",
                &names,
            );
        }
    }
    if let Some(constant) = node.remove("const")
        && !draft4
    {
        lower_antigravity_constant(node, constant);
    }
    lower_antigravity_exclusive_bounds(node, draft4)?;
    for key in [
        "properties",
        "patternProperties",
        "$defs",
        "defs",
        "definitions",
        "dependentSchemas",
    ] {
        if let Some(schemas) = node.get_mut(key).and_then(serde_json::Value::as_object_mut) {
            schemas
                .values_mut()
                .try_for_each(|child| lower_antigravity_parameter_schema(child, draft4))?;
        }
    }
    for key in [
        "items",
        "additionalProperties",
        "additional_properties",
        "additionalPropertiesSchema",
        "additional_properties_schema",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "prefixItems",
        "prefix_items",
        "anyOf",
        "any_of",
        "allOf",
        "all_of",
        "oneOf",
        "one_of",
    ] {
        if let Some(child) = node.get_mut(key) {
            if let Some(branches) = child.as_array_mut() {
                branches
                    .iter_mut()
                    .try_for_each(|child| lower_antigravity_parameter_schema(child, draft4))?;
            } else {
                lower_antigravity_parameter_schema(child, draft4)?;
            }
        }
    }
    Ok(())
}

fn lower_antigravity_constant(
    node: &mut serde_json::Map<String, serde_json::Value>,
    constant: serde_json::Value,
) {
    use crate::antigravity_models::append_antigravity_schema_hint;
    use serde_json::Value;

    let kind = match &constant {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    node.entry("type").or_insert_with(|| kind.into());
    if let Some(allowed) = node.remove("enum")
        && let Some(choices) = allowed.as_array()
        && !choices.contains(&constant)
    {
        // Keep the intersection visible, including on an unreachable anyOf
        // branch. A protobuf enum cannot carry non-string JSON values.
        if choices.iter().all(Value::is_string) {
            node.insert("enum".into(), allowed);
            append_antigravity_schema_hint(node, "const", &constant);
            return;
        }
        append_antigravity_schema_hint(node, "enum", &allowed);
    }
    if constant.is_string() {
        node.insert("enum".into(), Value::Array(vec![constant]));
        return;
    }
    // Protobuf scalar bounds can omit a zero. Keep the literal visible even
    // when both numeric bounds can also be encoded.
    append_antigravity_schema_hint(node, "const", &constant);
    // The wire bounds are doubles. Retain larger exact integers in the hint
    // when converting them to a double would describe a different value.
    let integer = constant
        .as_i64()
        .map(i128::from)
        .or_else(|| constant.as_u64().map(i128::from));
    if let Some(wire_value) = constant.as_f64()
        && integer.is_none_or(|exact| exact == wire_value as i128)
    {
        if node
            .get("minimum")
            .and_then(Value::as_f64)
            .is_none_or(|min| min <= wire_value)
        {
            node.insert("minimum".into(), constant.clone());
        }
        if node
            .get("maximum")
            .and_then(Value::as_f64)
            .is_none_or(|max| max >= wire_value)
        {
            node.insert("maximum".into(), constant);
        }
    }
}

fn lower_antigravity_exclusive_bounds(
    node: &mut serde_json::Map<String, serde_json::Value>,
    draft4: bool,
) -> Result<()> {
    use serde_json::Value;
    for (exclusive, inclusive) in [
        ("exclusiveMinimum", "minimum"),
        ("exclusiveMaximum", "maximum"),
    ] {
        let bound = match node.get(exclusive) {
            Some(Value::Number(number)) if !draft4 => number,
            // Draft 4 expresses exclusivity as a flag on the inclusive bound.
            Some(Value::Bool(true)) if draft4 => {
                match node.get(inclusive).and_then(Value::as_number) {
                    Some(number) => number,
                    None => continue,
                }
            }
            Some(Value::Bool(false)) if draft4 => {
                node.remove(exclusive);
                continue;
            }
            _ => continue,
        };
        let value = bound
            .as_f64()
            .ok_or_else(|| anyhow!("Antigravity cannot represent {exclusive}"))?;
        let lower = inclusive == "minimum";
        // Both protobuf bounds and numeric function arguments are doubles.
        // An exact JSON integer beyond 2^53 may already round strictly inward.
        let integer = bound
            .as_i64()
            .map(i128::from)
            .or_else(|| bound.as_u64().map(i128::from));
        let already_strict = integer.is_some_and(|n| {
            if lower {
                value as i128 > n
            } else {
                (value as i128) < n
            }
        });
        let mut strict = if already_strict {
            value
        } else if lower {
            value.next_up()
        } else {
            value.next_down()
        };
        if node
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("integer"))
        {
            strict = if lower { strict.ceil() } else { strict.floor() };
        }
        let Some(number) = serde_json::Number::from_f64(strict) else {
            anyhow::bail!("Antigravity cannot represent a number satisfying {exclusive}");
        };
        // Intersect with a caller's stricter inclusive bound.
        let replace = node.get(inclusive).is_none_or(|existing| {
            existing.as_f64().is_some_and(|current| {
                if lower {
                    current < strict
                } else {
                    current > strict
                }
            })
        });
        if replace {
            node.insert(inclusive.into(), Value::Number(number));
        }
        node.remove(exclusive);
    }
    Ok(())
}

fn antigravity_count_tokens_request(body: &str) -> Result<(serde_json::Value, Vec<&'static str>)> {
    let mut native: serde_json::Value = serde_json::from_str(body)?;
    let object = native
        .as_object_mut()
        .ok_or_else(|| anyhow!("Antigravity countTokens request must be an object"))?;
    let camel = object
        .remove("generateContentRequest")
        .filter(|v| !v.is_null());
    let snake = object
        .remove("generate_content_request")
        .filter(|v| !v.is_null());
    if camel.is_some() && snake.is_some() {
        anyhow::bail!(
            "Antigravity countTokens request contains duplicate generateContentRequest fields"
        );
    }
    if let Some(nested) = camel.or(snake) {
        let serde_json::Value::Object(nested) = nested else {
            anyhow::bail!("Antigravity countTokens generateContentRequest must be an object");
        };
        // Public Gemini gives the nested generation request precedence. The
        // Antigravity RPC instead wraps Vertex CountTokensRequest directly.
        object.remove("contents");
        object.extend(nested);
    }
    normalize_antigravity_function_schemas(object)?;
    // Verified against the shipped Hub's CountTokensRequest descriptor. Omit
    // only generation controls, not prompt data, tools, signatures or unknown
    // fields. In particular cachedContent must not be dropped to fake a count.
    let omitted = [
        "stream",
        "safetySettings",
        "safety_settings",
        "toolConfig",
        "tool_config",
        "labels",
        "sessionId",
        "session_id",
    ]
    .into_iter()
    .filter(|field| object.remove(*field).is_some())
    .collect();
    Ok((native, omitted))
}

fn antigravity_body_to_native_body(raw: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    value
        .get("response")
        .cloned()
        .and_then(|response| serde_json::to_string(&response).ok())
}

async fn send_antigravity_body(
    capacity: &mut crate::upstream_transport::capacity_retry::CapacityRetry,
    client: &Client,
    channel: &ChannelConfig,
    url: &str,
    accept: &str,
    access_token: String,
    body: String,
    token_url: &str,
) -> Result<(u16, String, String, Vec<(String, String)>)> {
    let request = client
        .post(url)
        .header("Accept", accept)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("User-Agent", antigravity_user_agent())
        .body(body.clone());
    let resp = Box::pin(capacity.send(request, None)).await?;
    let status = resp.status().as_u16();
    let content_type = response_content_type(&resp);
    let headers = response_header_pairs(resp.headers());
    let raw = read_subscription_response_body(resp).await?;
    if status != 401 {
        return Ok((status, content_type, raw, headers));
    }

    let (fresh_token, _, _) =
        ensure_antigravity_subscription_access_token_with_options(client, channel, true, token_url)
            .await?;
    let request = client
        .post(url)
        .header("Accept", accept)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {fresh_token}"))
        .header("User-Agent", antigravity_user_agent())
        .body(body);
    let retry = Box::pin(capacity.send(request, None)).await?;
    let retry_status = retry.status().as_u16();
    let retry_content_type = response_content_type(&retry);
    let retry_headers = response_header_pairs(retry.headers());
    let retry_raw = read_subscription_response_body(retry).await?;
    Ok((retry_status, retry_content_type, retry_raw, retry_headers))
}

pub(crate) async fn send_antigravity_body_with_fallback(
    client: &Client,
    channel: &ChannelConfig,
    urls: &[String],
    accept: &str,
    access_token: String,
    body: String,
    token_url: &str,
) -> Result<(u16, String, String, Vec<(String, String)>, String)> {
    if urls.is_empty() {
        anyhow::bail!("Antigravity runtime endpoint list is empty");
    }

    let mut last_transport_error = None;
    let mut capacity = crate::upstream_transport::capacity_retry::CapacityRetry::for_inference(
        !urls[0].contains("countTokens"),
    );
    for (index, url) in urls.iter().enumerate() {
        match send_antigravity_body(
            &mut capacity,
            client,
            channel,
            url,
            accept,
            access_token.clone(),
            body.clone(),
            token_url,
        )
        .await
        {
            Ok((status, content_type, raw, headers)) => {
                let has_fallback = index + 1 < urls.len();
                if !capacity.used && has_fallback && antigravity_runtime_should_fallback(status) {
                    continue;
                }
                return Ok((status, content_type, raw, headers, url.clone()));
            }
            Err(error) if crate::upstream_transport::is_ambiguous_transport_error(&error) => {
                return Err(error);
            }
            Err(error) if !capacity.used && index + 1 < urls.len() => {
                last_transport_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }

    Err(last_transport_error
        .unwrap_or_else(|| anyhow::anyhow!("all Antigravity runtime endpoints failed")))
}

pub(crate) async fn send_antigravity_stream_with_fallback(
    client: &Client,
    channel: &ChannelConfig,
    urls: &[String],
    access_token: String,
    body: String,
) -> Result<(reqwest::Response, String, String)> {
    if urls.is_empty() {
        anyhow::bail!("Antigravity runtime endpoint list is empty");
    }

    let mut active_token = access_token;
    let mut capacity = crate::upstream_transport::capacity_retry::CapacityRetry::default();
    let mut last_transport_error = None;
    for (index, url) in urls.iter().enumerate() {
        let send = |token: &str| {
            client
                .post(url)
                .header("Accept", "text/event-stream, application/json")
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {token}"))
                .header("User-Agent", antigravity_user_agent())
                .body(body.clone())
        };
        let mut response = match Box::pin(capacity.send(send(&active_token), None)).await {
            Ok(response) => response,
            Err(error) if error.is_ambiguous() => return Err(error.into()),
            Err(error) if !capacity.used && index + 1 < urls.len() => {
                last_transport_error = Some(error.into());
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            let _ = response.text().await;
            let (fresh_token, _, _) =
                force_refresh_antigravity_subscription_access_token(client, channel).await?;
            active_token = fresh_token;
            response = match Box::pin(capacity.send(send(&active_token), None)).await {
                Ok(response) => response,
                Err(error) if error.is_ambiguous() => return Err(error.into()),
                Err(error) if !capacity.used && index + 1 < urls.len() => {
                    last_transport_error = Some(error.into());
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
        }
        let status = response.status().as_u16();
        crate::upstream_failure::log_reasoning_rejection(
            &channel.id, "gemini_native", status, body.as_bytes(),
        );
        if !capacity.used && index + 1 < urls.len() && antigravity_runtime_should_fallback(status) {
            let _ = response.text().await;
            continue;
        }
        return Ok((response, active_token, url.clone()));
    }

    Err(last_transport_error
        .unwrap_or_else(|| anyhow::anyhow!("all Antigravity streaming endpoints failed")))
}

#[cfg(test)]
pub(crate) async fn forward_antigravity_subscription_stream_request(
    client: &Client,
    config: &SupplierConfig,
    msg_id: &str,
    path: &str,
    body: &str,
    outbound: &SupplierOutbound,
    upstream_override: Option<&str>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    forward_antigravity_subscription_stream_request_with_capacity(
        client,
        config,
        msg_id,
        path,
        body,
        outbound,
        upstream_override,
        None,
        None,
    )
    .await
}

pub(crate) async fn forward_antigravity_subscription_stream_request_with_capacity(
    client: &Client,
    config: &SupplierConfig,
    msg_id: &str,
    path: &str,
    body: &str,
    outbound: &SupplierOutbound,
    upstream_override: Option<&str>,
    capacity: Option<SubscriptionRequestCapacity>,
    cache_identity: Option<&str>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let started_at = std::time::Instant::now();
    let _safety_guard = match subscription_safety_enter_with_capacity(
        config,
        body,
        capacity.unwrap_or_else(|| SubscriptionRequestCapacity::for_path(path)),
    ) {
        Ok(guard) => guard,
        Err(payload) => {
            let _ =
                append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
            return Ok(Some(payload));
        }
    };
    if config.subscription.antigravity_agy {
        let result = forward_antigravity_acp(config, path, body, cache_identity, None, Some((outbound, msg_id))).await?;
        if let Some(payload) = &result {
            let _ = append_subscription_wire_audit(config, path, body, payload, started_at.elapsed());
        }
        return Ok(result);
    }
    let channel = channel_from_supplier("subscription-runtime".to_string(), config);
    let requested_model = channel_upstream_model_for_request(
        &channel,
        requested_model_from_body_or_path(body, path).as_deref(),
    );
    let model = crate::antigravity_models::canonical_model_id(&requested_model);
    if subscription_inbound_protocol(path).is_none() {
        let payload = subscription_wire_error_response(
            404,
            "subscription_path_not_supported",
            &format!(
                "Antigravity subscription could not identify the inbound streaming protocol: {path}"
            ),
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(Some(payload));
    }
    let (token, credential, _) =
        ensure_antigravity_subscription_access_token(client, &channel).await?;
    let project_id = json_string(&credential, &["project_id"])
        .or_else(|| json_string(&credential, &["cloudaicompanionProject"]))
        .unwrap_or_default();
    if project_id.is_empty() {
        anyhow::bail!(
            "Antigravity credential is missing project_id; detect the channel again or re-authorize it"
        );
    }
    let conversion_body = json_body_with_stream(body, false).unwrap_or_else(|_| body.to_string());
    let conversion = upstream_request_for_api_format_with_profiles_report(
        "gemini_native",
        path,
        &conversion_body,
        &model,
        &config.capability_profiles,
    )
    .map_err(request_conversion_failure)?;
    let mut improvement_faults = conversion.faults;
    let tool_mapping = conversion.tool_mapping;
    let native_body = conversion.body;
    let inbound_protocol = conversion.inbound_protocol;
    let prepared = crate::antigravity_models::prepare_subscription_request(
        &credential,
        &requested_model,
        body,
        &native_body,
    )?;
    let model = prepared.canonical_model;
    let upstream_model = prepared.upstream_model;
    let native_body = crate::antigravity_models::normalize_antigravity_gemini_history(
        &model,
        &prepared.native_body,
    )?;
    let upstream_body = gemini_native_body_to_antigravity_body_with_cache_identity(
        &native_body,
        &upstream_model,
        &project_id,
        cache_identity,
    )?;
    let urls = antigravity_runtime_urls(upstream_override, "streamGenerateContent");
    let upstream_send_started = std::time::Instant::now();
    let (resp, _active_token, url) = send_antigravity_stream_with_fallback(
        client,
        &channel,
        &urls,
        token,
        upstream_body.clone(),
    )
    .await?;
    let upstream_send_ms = elapsed_millis_u64(upstream_send_started);
    let status = resp.status().as_u16();
    let content_type = response_content_type(&resp);
    if !(200..300).contains(&status) || !content_type.contains("event-stream") {
        let headers = resp.headers().clone();
        let raw = read_subscription_response_body(resp).await?;
        if let Some(fault) = ImprovementFault::unrecovered_provider_rejection(
            "antigravity",
            &url,
            &inbound_protocol,
            "gemini_native",
            &model,
            status,
            &raw,
        ) {
            improvement_faults.push(fault);
        }
        let wire_bytes = raw.len();
        let mut payload = subscription_wire_response_payload_with_header_map(
            status,
            &content_type,
            raw,
            &headers,
            false,
        );
        payload.insert("upstream_model".into(), upstream_model.into());
        payload.insert("stream".into(), true.into());
        payload.insert("upstream_stream".into(), content_type.contains("event-stream").into());
        payload.insert("upstream_request_bytes".into(), upstream_body.len().into());
        payload.insert("response_wire_bytes".into(), wire_bytes.into());
        payload.insert("upstream_http_headers_ms".into(), upstream_send_ms.into());
        attach_improvement_faults(&mut payload, &improvement_faults);
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(Some(payload));
    }
    let stream_headers = subscription_stream_headers(resp.headers());
    let mut started = false;
    let mut stream = SupplierByteStreamBatcher::new(resp.bytes_stream());
    let mut antigravity = AntigravitySseConverter::with_canonical_model(&model);
    let mut converter = inbound_sse_stream_converter(&inbound_protocol, "gemini_native", &model)?.with_tool_mapping(tool_mapping);
    let mut upstream_utf8 = crate::protocol::stream::Utf8ChunkDecoder::new();
    let mut converted_utf8 = crate::protocol::stream::Utf8ChunkDecoder::new();
    // This path has no raw-exchange writer; retain only the byte count.
    let mut converted_raw = SubscriptionOutputCapture::new(false);
    let mut timed_out = false;
    let mut output = crate::protocol::stream::DeliveredStreamOutput::new(&inbound_protocol);
    let mut read_error = None;
    let mut upstream_usage = SupplierUpstreamUsageAccumulator::new("gemini_native");
    let body_read_started = std::time::Instant::now();
    let mut stream_debug = SubscriptionStreamDebug {
        upstream_send_ms,
        ..Default::default()
    };
    let mut timing_sse_decoder = Some(crate::protocol::stream::SseDecoder::default());
    loop {
        let batch = match stream.next().await {
            Ok(SupplierStreamRead::Chunk(batch)) => batch,
            Ok(SupplierStreamRead::End) => break,
            Err(error) => {
                read_error = Some(error);
                break;
            }
            Ok(SupplierStreamRead::InactivityTimeout) => {
                timed_out = true;
                let failed = converter.fail(
                    "stream_inactivity_timeout",
                    "upstream stream produced no event before the inactivity deadline",
                );
                let text = converted_utf8.push(&failed)?;
                if started && !text.is_empty() {
                    converted_raw.push_str(&text);
                    send_subscription_stream_chunk(
                        outbound,
                        msg_id,
                        status,
                        &stream_headers,
                        &mut started,
                        &improvement_faults,
                        text.as_bytes(),
                    )
                    .await?;
                    output.observe(text.as_bytes());
                }
                break;
            }
        };
        let chunk = batch.bytes;
        stream_debug.observe_body_chunk(
            body_read_started,
            batch.source_chunks,
            batch.largest_source_chunk,
            chunk.len(),
        );
        let saw_meaningful_event = if let Some(decoder) = timing_sse_decoder.as_mut() {
            decoder.push(&chunk).ok().is_some_and(|frames| {
                stream_debug.observe_sse_frames(
                    "gemini_native",
                    upstream_send_started,
                    &frames,
                )
            })
        } else {
            false
        };
        if saw_meaningful_event {
            timing_sse_decoder = None;
        }
        let text = upstream_utf8.push(&chunk)?;
        let native = antigravity.push(&text, &mut |event| upstream_usage.observe_json(event));
        let converted = converter.push(native.as_bytes());
        let conversion_failed = converter.failure().is_some();
        if conversion_failed && !started {
            break;
        }
        let text = converted_utf8.push(&converted)?;
        if text.is_empty() {
            continue;
        }
        converted_raw.push_str(&text);
        send_subscription_stream_chunk(
            outbound,
            msg_id,
            status,
            &stream_headers,
            &mut started,
            &improvement_faults,
            text.as_bytes(),
        )
        .await?;
        output.observe(text.as_bytes());
        if conversion_failed {
            break;
        }
    }
    stream_debug.body_read_ms = elapsed_millis_u64(body_read_started);
    if read_error.is_none() {
        upstream_utf8.finish()?;
    }
    // Observe a complete final error even if the transport lost its trailing blank line.
    let native_tail = antigravity.finish(&mut |event| upstream_usage.observe_json(event));
    if read_error.is_none() {
        let mut converted = converter.push(native_tail.as_bytes()).to_vec();
        converted.extend_from_slice(&converter.finish());
        let conversion_failed = converter.failure().is_some();
        let mut tail = String::new();
        if !conversion_failed || started {
            tail = converted_utf8.push(&converted)?;
            tail.push_str(&converted_utf8.finish()?);
        }
        if !tail.is_empty() {
            converted_raw.push_str(&tail);
            send_subscription_stream_chunk(
                outbound,
                msg_id,
                status,
                &stream_headers,
                &mut started,
                &improvement_faults,
                tail.as_bytes(),
            )
            .await?;
            output.observe(tail.as_bytes());
        }
    }
    improvement_faults.extend(improvement_faults_from_stream_notices(
        converter.take_notices(),
        "gemini_native",
        &inbound_protocol,
        &model,
    ));
    let (upstream_usage, observed_error, _) = upstream_usage.finish_subscription();
    let mut terminal_error = subscription_stream_terminal_payload(
        observed_error, &converter, read_error.as_ref(), timed_out, started, output.produced,
    );
    if !started {
        if let Some(payload) = terminal_error.as_mut() {
            attach_improvement_faults(payload, &improvement_faults);
        }
    }
    let mut payload = terminal_error.clone().unwrap_or_else(|| {
        subscription_wire_response_payload(status, "text/event-stream", String::new())
    });
    attach_improvement_faults(&mut payload, &improvement_faults);
    attach_upstream_usage(&mut payload, upstream_usage.as_ref());
    let error_body = terminal_error.as_ref().map(subscription_wire_body_text).unwrap_or_default();
    insert_subscription_exchange_metrics_with_returned_bytes(
        &mut payload,
        body,
        &upstream_body,
        &error_body,
        stream_debug.upstream_response_bytes,
        converted_raw.len(),
    );
    // Gemini streaming is selected by the :streamGenerateContent path rather
    // than a JSON `stream` field, so the generic body-based detector cannot
    // infer either side of this exchange.
    mark_subscription_stream_exchange(&mut payload);
    insert_subscription_stream_debug_metrics(&mut payload, &stream_debug);
    let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
    if let Some(payload) = terminal_error {
        if !started {
            return Ok(Some(payload));
        }
        send_supplier_message(
            outbound,
            SupplierMessage {
                output_credit: None,
                id: msg_id.to_string(),
                kind: "error".to_string(),
                payload,
            },
        )
        .await?;
    } else {
        finish_subscription_stream(
            outbound,
            msg_id,
            status,
            &stream_headers,
            &mut started,
            &improvement_faults,
            upstream_usage.as_ref(),
        )
        .await?;
    }
    Ok(None)
}
