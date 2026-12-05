use crate::model::{ChannelConfig, ChannelExecutorLocator};
use crate::source_driver::SourceDriverId;
use reqwest::{
    RequestBuilder,
    header::{HeaderMap, HeaderValue, USER_AGENT},
};

pub(crate) const PROFILE_CLAUDE_CODE: &str = "claude_code";
pub(crate) const PROFILE_CODEX: &str = "codex";
pub(crate) const PROFILE_OPENCODE: &str = "opencode";

// Keep the explicit profile used by user-configured API/custom channels
// stable. OpenCode Console is a separate subscription adapter and identifies
// as the captured first-party client instead.
pub(crate) const OPENCODE_COMPAT_USER_AGENT: &str = "opencode/1.18.31";

fn subscription_adapter_agent(driver: SourceDriverId) -> Option<&'static str> {
    match driver {
        SourceDriverId::CopilotSubscription => Some(crate::copilot::USER_AGENT),
        SourceDriverId::MuseCode => Some(crate::muse_code_auth::USER_AGENT),
        SourceDriverId::OpenDesignSubscription => Some(crate::opendesign::USER_AGENT),
        _ => None,
    }
}

pub(crate) fn value(channel: &ChannelConfig) -> Option<String> {
    if !matches!(channel.v2.executor, ChannelExecutorLocator::HttpSurface) {
        return None;
    }
    let driver = channel.source_driver();
    if let Some(agent) = subscription_adapter_agent(driver) {
        return Some(agent.into());
    }
    if driver == SourceDriverId::OpencodeConsole {
        return Some(crate::opencode_client::USER_AGENT_VALUE.into());
    }
    match channel.v2.user_agent_profile.trim() {
        PROFILE_CLAUDE_CODE => Some(crate::claude_client_profile::CLAUDE_CODE_USER_AGENT.into()),
        PROFILE_CODEX => Some(
            crate::codex_identity::CodexProfile::Tui
                .identity()
                .user_agent,
        ),
        PROFILE_OPENCODE => Some(OPENCODE_COMPAT_USER_AGENT.into()),
        _ => None,
    }
}

pub(crate) fn apply_to_headers(channel: &ChannelConfig, headers: &mut HeaderMap) {
    if let Some(agent) = subscription_adapter_agent(channel.source_driver()) {
        // Strip caller attribution before the selected adapter sets its own editor or workspace.
        for name in [
            "editor-version",
            "editor-plugin-version",
            "copilot-integration-id",
            "x-vscode-user-agent-library-version",
            "x-vela-workspace-id",
            "x-amr-client-source",
            "x-amr-request-role",
        ] {
            headers.remove(name);
        }
        headers.insert(USER_AGENT, HeaderValue::from_static(agent));
        return;
    }
    let Some(value) = profile_header(channel) else {
        if let Some(value) = crate::coding_gateway::default_user_agent(channel.source_driver()) {
            headers
                .entry(USER_AGENT)
                .or_insert(HeaderValue::from_static(value));
        }
        return;
    };
    headers.insert(USER_AGENT, value);
}

pub(crate) fn apply_to_request(channel: &ChannelConfig, request: RequestBuilder) -> RequestBuilder {
    if let Some(value) = profile_header(channel) {
        // RequestBuilder::header appends. A fixed profile must replace every caller value.
        return request.headers(HeaderMap::from_iter([(USER_AGENT, value)]));
    }
    match crate::coding_gateway::default_user_agent(channel.source_driver()) {
        Some(value) => request.header(USER_AGENT, value),
        None => request,
    }
}

fn profile_header(channel: &ChannelConfig) -> Option<HeaderValue> {
    value(channel).map(|value| {
        HeaderValue::from_str(&value).expect("channel User-Agent profiles are valid headers")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{channel_from_supplier, default_supplier_config};

    #[test]
    fn empty_profile_preserves_the_callers_user_agent() {
        let channel = channel_from_supplier("http".into(), &default_supplier_config());
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("caller/7"));

        apply_to_headers(&channel, &mut headers);

        assert_eq!(headers[USER_AGENT], "caller/7");
    }

    #[test]
    fn selected_profile_overrides_the_callers_user_agent() {
        let mut channel = channel_from_supplier("http".into(), &default_supplier_config());
        channel.v2.user_agent_profile = PROFILE_OPENCODE.into();
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("caller/7"));

        apply_to_headers(&channel, &mut headers);

        assert_eq!(headers[USER_AGENT], OPENCODE_COMPAT_USER_AGENT);
    }

    #[test]
    fn opencode_console_speaks_as_the_official_client() {
        let mut channel = channel_from_supplier("http".into(), &default_supplier_config());
        channel.set_source_driver(SourceDriverId::OpencodeConsole);
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("caller/7"));

        apply_to_headers(&channel, &mut headers);

        assert_eq!(
            headers[USER_AGENT],
            crate::opencode_client::USER_AGENT_VALUE
        );
        assert_eq!(
            value(&channel).as_deref(),
            Some(crate::opencode_client::USER_AGENT_VALUE)
        );
    }

    #[test]
    fn subscription_profiles_replace_inbound_and_preconfigured_agents() {
        let client = reqwest::Client::new();
        for (driver, expected) in [
            (
                SourceDriverId::CopilotSubscription,
                crate::copilot::USER_AGENT,
            ),
            (SourceDriverId::MuseCode, crate::muse_code_auth::USER_AGENT),
            (
                SourceDriverId::OpenDesignSubscription,
                crate::opendesign::USER_AGENT,
            ),
        ] {
            let mut channel = channel_from_supplier("http".into(), &default_supplier_config());
            channel.set_source_driver(driver);
            channel.v2.user_agent_profile = PROFILE_OPENCODE.into();
            let mut inbound = HeaderMap::new();
            inbound.append(USER_AGENT, HeaderValue::from_static("caller/1"));
            inbound.append(USER_AGENT, HeaderValue::from_static("caller/2"));
            let probe = client
                .get("https://example.invalid")
                .headers(inbound.clone());

            apply_to_headers(&channel, &mut inbound);
            let probe = apply_to_request(&channel, probe).build().unwrap();
            for headers in [&inbound, probe.headers()] {
                assert_eq!(headers.get_all(USER_AGENT).iter().count(), 1, "{driver:?}");
                assert_eq!(headers[USER_AGENT], expected, "{driver:?}");
            }
        }
    }

    #[test]
    fn retained_subscriptions_ignore_the_profile() {
        let mut channel = channel_from_supplier("subscription".into(), &default_supplier_config());
        channel.set_source_driver(SourceDriverId::OpenAiSubscription);
        channel.v2.user_agent_profile = PROFILE_OPENCODE.into();

        assert_eq!(value(&channel), None);
    }
}
