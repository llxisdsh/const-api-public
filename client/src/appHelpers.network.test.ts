import { describe, expect, it } from "vitest";
import {
  applySupplierUpstreamObservation,
  channelFromSupplier,
  channelStateTone,
  channelStatusLabel,
  emptyConfig,
  endpointNetworkState,
  localListenAddressForLanAccess,
  localLoopbackApiRoot,
  supplierChannelRuntimeStarted,
  supplierNetworkState,
  supplierProtocolLatencyLabel,
  supplierProtocolLatencyParts,
  supplierChannelMetrics,
  supplierActiveRequestsLabel,
  supplierLatencyLabel,
  formatLatencyMs,
  supplierLatencyTitle,
  preserveSupplierChannelMetrics,
} from "./appHelpers";
import type { SupplierChannelHealth, SupplierStatus } from "./appTypes";

const supplierOffline: SupplierStatus = {
  running: false,
  node_id: "",
  server_ws_url: "",
  server_quic_url: "",
  transport_preference: "",
  connected_transport: "",
  active_transport: "",
};

describe("channel list status", () => {
  const channel = channelFromSupplier("channel", {
    ...emptyConfig.supplier, source_driver: "openai_subscription", upstream_base_url: "", enabled: true, models: ["model"],
  });
  const healthy: SupplierChannelHealth = {
    channel_id: channel.id, name: channel.name, status: "available", model: "model", model_count: 1,
    latency_ms: 10, credential_status: "valid", quota_status: "", message: "", checked_at_unix: 1,
  };
  const registered = { ...supplierOffline, running: true, channel_transports: [{
    channel_id: channel.id, supplier_unit_id: "unit", connected_transport: "quic",
    active_transport: "quic", last_transport_error: "", platform_registered: true,
  }] };

  it("shows a saved disable even with stale registration or a pending health check", () => {
    const disabled = { ...channel, enabled: false };
    expect(channelStatusLabel(disabled, healthy, registered, null, [channel.id])).toBe("已停用");
    expect(channelStateTone(disabled, healthy, registered, null, [channel.id])).toBe("muted");
    expect(channelStatusLabel(disabled, healthy, registered, channel.id)).toBe("启用中");
    expect(channelStateTone(disabled, healthy, registered, channel.id)).toBe("pending");
  });

  it("stays local even with a stale platform registration", () => {
    const shared = { ...channel, share_enabled: true };
    expect(channelStatusLabel(shared, healthy, registered)).toBe("本机可用");
    expect(channelStatusLabel({ ...shared, share_enabled: false }, healthy, registered)).toBe("本机可用");
    const failed = { ...healthy, status: "unavailable" };
    expect(channelStatusLabel(shared, failed, supplierOffline)).toBe("离线");
    expect(channelStateTone(shared, failed, supplierOffline)).toBe("bad");
    expect(channelStatusLabel(shared, { ...failed, safety_state: "auth_error" }, supplierOffline)).toBe("需重新授权");
  });
});

describe("endpointNetworkState", () => {
  it("reports the platform request transport without depending on supplier state", () => {
    expect(
      endpointNetworkState(
        {
          running: true,
          listen: "127.0.0.1:38787",
          active_endpoint: "local-dev",
          platform_connection_state: "established",
          platform_transport: "http3",
        },
      ),
    ).toBe("请求 HTTP/3");
  });

  it("makes an HTTP/3 fallback visible", () => {
    expect(
      endpointNetworkState(
        {
          running: true,
          listen: "127.0.0.1:38787",
          active_endpoint: "local-dev",
          platform_connection_state: "established",
          platform_transport: "http2",
          platform_transport_error: "UDP unavailable",
        },
      ),
    ).toBe("请求 HTTP/2（HTTP/3 已回退）");
  });
});

describe("supplierNetworkState", () => {
  it("shows the established supplier transport independently from platform HTTP", () => {
    expect(supplierNetworkState({
      ...supplierOffline,
      running: true,
      connected_transport: "quic",
      active_transport: "quic",
    })).toBe("供应 QUIC");
  });

  it("shows the transport while platform registration is still pending", () => {
    expect(supplierNetworkState({
      ...supplierOffline,
      running: true,
      connected_transport: "websocket",
      active_transport: "starting",
    })).toBe("供应 WebSocket（确认中）");
  });

  it("makes reconnecting and stopped states visible", () => {
    expect(supplierNetworkState({
      ...supplierOffline,
      running: true,
      connected_transport: "reconnecting",
      active_transport: "reconnecting",
    })).toBe("供应重连中");
    expect(supplierNetworkState(supplierOffline)).toBe("供应未启动");
  });
});

describe("supplierProtocolLatencyLabel", () => {
  it("keeps the negotiated HTTP version and probe latency together", () => {
    expect(supplierProtocolLatencyLabel({ upstream_http_version: "http3", latency_ms: 187 })).toBe("HTTP/3 · 187 ms");
    expect(supplierProtocolLatencyLabel({ upstream_http_version: "http2", latency_ms: 0 })).toBe("HTTP/2");
    expect(supplierProtocolLatencyLabel({ upstream_http_version: "", latency_ms: 42 })).toBe("42 ms");
    expect(supplierProtocolLatencyLabel()).toBe("-");
  });

  it("provides separate primary and secondary values for the detail summary", () => {
    expect(supplierProtocolLatencyParts({ upstream_http_version: "http2", latency_ms: 27 })).toEqual({
      primary: "HTTP/2",
      secondary: "27 ms",
    });
    expect(supplierProtocolLatencyParts({ upstream_http_version: "", latency_ms: 42 })).toEqual({
      primary: "-",
      secondary: "42 ms",
    });
  });

  it("switches to one-decimal seconds from one second", () => {
    expect(formatLatencyMs(999.4)).toBe("999 ms");
    expect(formatLatencyMs(999.6)).toBe("1.0 s");
    expect(formatLatencyMs(6823)).toBe("6.8 s");
  });
});

describe("supplier channel metrics", () => {
  it("retains metrics across partial action responses but accepts fresh empty projections", () => {
    const previous = { ...supplierOffline, channel_metrics: { api: { current_concurrency: 0, latency_ms: 42 } } };
    const next = preserveSupplierChannelMetrics(previous, { ...supplierOffline, running: true });
    expect(next.running).toBe(true);
    expect(next.channel_metrics).toBe(previous.channel_metrics);
    expect(preserveSupplierChannelMetrics(previous, { ...supplierOffline, channel_metrics: {} }).channel_metrics).toEqual({});
  });

  it("shows runtime activity for API, subscription and stopped channels without a health snapshot", () => {
    const status: SupplierStatus = {
      ...supplierOffline,
      channel_metrics: {
        api: { current_concurrency: 2, latency_ms: 47, latency_checked_at_unix: 123 },
        subscription: { current_concurrency: 1, latency_ms: 120 },
        stopped: { current_concurrency: 0, latency_ms: 0 },
      },
    };
    expect(supplierActiveRequestsLabel(supplierChannelMetrics(status, "api"))).toBe("2");
    expect(supplierActiveRequestsLabel(supplierChannelMetrics(status, "subscription"))).toBe("1");
    expect(supplierActiveRequestsLabel(supplierChannelMetrics(status, "stopped"))).toBe("0");
    expect(supplierActiveRequestsLabel(supplierChannelMetrics(status, "unknown"))).toBe("-");
  });

  it("distinguishes a measured sub-millisecond response from no measurement", () => {
    expect(supplierLatencyLabel({ latency_ms: 0, latency_checked_at_unix: 123 })).toBe("0 ms");
    expect(supplierLatencyLabel({ latency_ms: 0 })).toBe("-");
    expect(supplierLatencyTitle({ latency_ms: 20, latency_checked_at_unix: 123 })).toContain("测试时间：");
    expect(supplierLatencyTitle({ latency_ms: 20 })).toContain("包含生成时间");
    expect(supplierLatencyTitle()).toContain("尚无成功模型测试");
  });

  it("updates a manual test even before a channel has been activated", () => {
    const next = applySupplierUpstreamObservation(supplierOffline, "new-api", {
      latency_ms: 71, upstream_http_version: "http2", checked_at_unix: 123,
    });
    expect(next.channels).toBeUndefined();
    expect(supplierChannelMetrics(next, "new-api")).toMatchObject({
      latency_ms: 71, latency_checked_at_unix: 123, upstream_http_version: "http2",
    });
    expect(supplierActiveRequestsLabel(supplierChannelMetrics(next, "new-api"))).toBe("-");
  });
});

describe("applySupplierUpstreamObservation", () => {
  const status: SupplierStatus = {
    ...supplierOffline,
    channels: [{
      channel_id: "channel-a",
      name: "Channel A",
      status: "available",
      model: "model-a",
      model_count: 1,
      latency_ms: 40,
      upstream_http_version: "http3",
      credential_status: "ok",
      quota_status: "unknown",
      message: "",
      checked_at_unix: 1,
    }],
  };

  it("updates the detail health from a successful manual upstream test", () => {
    const next = applySupplierUpstreamObservation(status, "channel-a", {
      upstream_http_version: "http2",
      latency_ms: 187,
    });

    expect(next.channels?.[0]).toMatchObject({
      upstream_http_version: "http2",
      latency_ms: 187,
    });
  });

  it("does not erase the last protocol when a later result has no observation", () => {
    const next = applySupplierUpstreamObservation(status, "channel-a", {
      upstream_http_version: "",
      latency_ms: 63,
    });

    expect(next.channels?.[0]).toMatchObject({
      upstream_http_version: "http3",
      latency_ms: 63,
    });
  });

  it("uses fresh metrics instead of stale health, with a legacy health fallback", () => {
    expect(supplierLatencyLabel(supplierChannelMetrics(status, "channel-a"))).toBe("40 ms");
    const fresh = { ...status, channel_metrics: {
      "channel-a": { current_concurrency: 0, latency_ms: 0, latency_checked_at_unix: 0 },
    } };
    expect(supplierLatencyLabel(supplierChannelMetrics(fresh, "channel-a"))).toBe("-");
    expect(supplierActiveRequestsLabel(supplierChannelMetrics(fresh, "channel-a"))).toBe("0");
  });
});

describe("localListenAddressForLanAccess", () => {
  it("changes only the host when LAN access is enabled", () => {
    expect(localListenAddressForLanAccess("127.0.0.1:19432", true)).toBe("0.0.0.0:19432");
  });

  it("changes only the host when LAN access is disabled", () => {
    expect(localListenAddressForLanAccess("0.0.0.0:52109", false)).toBe("127.0.0.1:52109");
  });

  it("preserves a manually edited port after an IPv6 host", () => {
    expect(localListenAddressForLanAccess("[::1]:43127", true)).toBe("0.0.0.0:43127");
  });

  it("does not invent a port for an incomplete address", () => {
    expect(localListenAddressForLanAccess("127.0.0.1", true)).toBeNull();
  });
});

describe("localLoopbackApiRoot", () => {
  it("uses the configured port but always exposes a loopback host", () => {
    expect(localLoopbackApiRoot("0.0.0.0:52109")).toBe("http://127.0.0.1:52109");
    expect(localLoopbackApiRoot("192.168.1.23:43127")).toBe("http://127.0.0.1:43127");
  });

  it("returns null when the configured address has no port", () => {
    expect(localLoopbackApiRoot("127.0.0.1")).toBeNull();
  });
});

describe("supplierChannelRuntimeStarted", () => {
  it("does not treat an enabled or globally running supplier as this channel being started", () => {
    expect(supplierChannelRuntimeStarted({ ...supplierOffline, running: true }, "channel-a")).toBe(false);
  });

  it("uses the backend runtime agent projection even while its transport is disconnected", () => {
    expect(
      supplierChannelRuntimeStarted(
        {
          ...supplierOffline,
          running: true,
          channel_transports: [{
            channel_id: "channel-a",
            supplier_unit_id: "unit-a",
            connected_transport: "",
            active_transport: "",
            last_transport_error: "reconnecting",
          }],
        },
        "channel-a",
      ),
    ).toBe(true);
    expect(
      supplierChannelRuntimeStarted(
        {
          ...supplierOffline,
          running: true,
          channel_transports: [{
            channel_id: "channel-a",
            supplier_unit_id: "unit-a",
            connected_transport: "",
            active_transport: "",
            last_transport_error: "",
          }],
        },
        "channel-b",
      ),
    ).toBe(false);
  });
});
