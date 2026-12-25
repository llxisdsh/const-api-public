import type { TFunction } from "i18next";
import {
  ArrowDown,
  ArrowUp,
  ChevronDown,
  CircleDollarSign,
  RefreshCw,
  Search,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";

import {
  modelCapabilities, operationKeys, sourceMatches, supportsOperation,
  type DirectoryFilter, type DirectoryModel, type PlatformDirectoryEntry,
} from "./availableMarketModels";
import { DialogBackdrop } from "./DialogBackdrop";
import { accountDisplayAmountFromUSD, accountDisplayCurrency } from "./account/accountFormat";
import { currentAppLanguage } from "./i18n";
import { ModalCloseButton } from "./ModalCloseButton";
import { modelContextLabel, modelDisplayName } from "./modelPresentation";
import {
  MARKET_PRICE_CACHE_TTL_MS,
  createMarketPriceCache,
  type MarketPriceCache,
} from "./marketPriceCache";
import { PaginationControls } from "./PaginationControls";
import { createRefreshGate } from "./refreshPolicy";
import { useEscapeDismiss } from "./useEscapeDismiss";

export type MarketReferenceComponent = {
  meter_kind: string;
  qualifier?: string;
  unit: string;
  price_usd: number;
};

export type MarketRecentSummary = {
  transaction_count: number;
  supplier_count: number;
  weighted_median_ratio?: number;
  min_ratio?: number;
  max_ratio?: number;
};

export type MarketModelPrice = {
  model: string;
  directory?: DirectoryModel;
  directoryOnly?: boolean;
  pricePending?: boolean;
  context_tokens?: number;
  max_context_tokens?: number;
  input_tokens?: number;
  output_tokens?: number;
  currency: string;
  price_version_id?: string;
  pricing_rule_id?: string;
  pricing_confidence?: string;
  reference_components?: MarketReferenceComponent[];
  ready_supplier_count: number;
  ready_custom_supplier_count?: number;
  routable_supplier_count?: number;
  best_ratio?: number;
  indicative_ratio?: number;
  recent: MarketRecentSummary;
};

export type MarketModelAvailability = {
  state: "available" | "limited" | "unavailable";
  ready: number;
  customReady?: number;
  limited: number;
};

export type MarketSupplierOffer = {
  channel_id: string;
  supplier_unit_id: string;
  name: string;
  model: string;
  offer_version: string;
  posted_ratio: number;
  ready: boolean;
  routable?: boolean;
  route_pool?: string;
  route_reason?: string;
  has_comparison_market?: boolean;
  relative_price_weight: number;
  suggested_ratio: number;
  position: string;
};

export type MarketPagination = {
  page: number;
  page_size: number;
  total: number;
  total_pages: number;
};

export type MarketPriceSnapshot = {
  currency: string;
  observed_at: string;
  history_window_seconds: number;
  history_record_limit: number;
  routing_policy: string;
  price_exponent: number;
  max_price_ratio: number;
  models: MarketModelPrice[];
  my_offers: MarketSupplierOffer[];
  model_total?: number;
  model_index?: string[];
  model_directory?: PlatformDirectoryEntry[] | null;
  directoryPurpose?: DirectoryFilter;
  directoryUnavailable?: boolean;
  marketError?: string;
  refreshPending?: boolean;
  marketEmpty?: boolean;
  offer_group_total?: number;
  view?: MarketView;
  sort?: string;
  order?: MarketOrder;
  pagination?: MarketPagination;
  warnings?: string[];
  variant_rules?: MarketVariantRule[];
};

export type MarketVariantRule = {
  id: string;
  suffix: string;
  mode: "free" | "minimum" | "multiplier";
  enabled: boolean;
  input_usd?: number;
  output_usd?: number;
  cached_input_usd?: number;
  multiplier?: number;
};

export type MarketChannelPriceContext = {
  channelId: string;
  channelName: string;
};

type MarketPricesModalProps = {
  platformAvailable: boolean;
  starting?: boolean;
  supplyKey?: string;
  cache?: MarketPriceCache;
  cacheScope?: string;
  cnyPerUSD?: number;
  initialView?: MarketView;
  channelContext?: MarketChannelPriceContext;
  onClose: () => void;
};

type MarketView = "catalog" | "offers";
type MarketOrder = "default" | "asc" | "desc";
type CatalogSort = "model" | "input" | "output" | "ratio";
type OfferSort = "channel" | "models" | "ready" | "ratio";

type MarketOfferGroup = {
  key: string;
  name: string;
  offers: MarketSupplierOffer[];
  readyCount: number;
  priceWeightTotal: number;
  postedMin?: number;
  postedMax?: number;
};

type MarketPriceRequest = {
  version: number;
  scope: string;
  view: MarketView;
  query: string | null;
  channelId: string | null;
  sort: CatalogSort | OfferSort;
  order: MarketOrder;
  page: number;
  pageSize: number;
  purpose: DirectoryFilter;
  online: boolean;
};

const MARKET_PAGE_SIZE = 10;

export function marketModelAvailability(
  model: Pick<MarketModelPrice, "ready_supplier_count" | "ready_custom_supplier_count" | "routable_supplier_count">,
): MarketModelAvailability {
  const ready = Math.max(0, Math.trunc(Number(model.ready_supplier_count) || 0));
  const routable = Math.max(
    ready,
    Math.trunc(Number(model.routable_supplier_count ?? ready) || 0),
  );
  const limited = routable - ready;
  const customReady = typeof model.ready_custom_supplier_count === "number"
    && Number.isFinite(model.ready_custom_supplier_count)
    ? Math.min(ready, Math.max(0, Math.trunc(model.ready_custom_supplier_count)))
    : undefined;
  return {
    state: ready > 0 ? "available" : (limited > 0 ? "limited" : "unavailable"),
    ready,
    limited,
    ...(customReady === undefined ? {} : { customReady }),
  };
}

type MarketSortButtonProps = {
  active: boolean;
  direction: MarketOrder;
  label: string;
  title?: string;
  onClick: () => void;
};

function MarketSortButton({
  active,
  direction,
  label,
  title,
  onClick,
}: MarketSortButtonProps) {
  return (
    <button
      className={`market-sort-button${active ? " active" : ""}`}
      type="button"
      aria-pressed={active}
      title={title}
      onClick={onClick}
    >
      <span>{label}</span>
      {active && direction !== "default" && (
        direction === "desc"
          ? <ArrowDown aria-hidden="true" size={12} />
          : <ArrowUp aria-hidden="true" size={12} />
      )}
    </button>
  );
}

type MarketPagerProps = {
  pagination?: MarketPagination;
  loading: boolean;
  onPageChange: (page: number) => void;
  t: TFunction;
};

function MarketPager({ pagination, loading, onPageChange, t }: MarketPagerProps) {
  if (!pagination || pagination.total_pages <= 1) {
    return null;
  }
  const canGoToPreviousPage = pagination.page > 1;
  const canGoToNextPage = pagination.page < pagination.total_pages;
  return (
    <PaginationControls
      ariaLabel={t("market.paginationAria")}
      busy={loading}
      canGoNext={canGoToNextPage}
      canGoPrevious={canGoToPreviousPage}
      currentPage={pagination.page}
      currentPageLabel={t("market.paginationSummary", {
        page: pagination.page,
        pages: pagination.total_pages,
        total: pagination.total,
      })}
      nextLabel={t("market.nextPage")}
      onNext={() => onPageChange(pagination.page + 1)}
      onPrevious={() => onPageChange(pagination.page - 1)}
      previousLabel={t("market.previousPage")}
      summary={t("market.paginationTotal", { total: pagination.total })}
    />
  );
}

function formatRatio(value: number | undefined): string {
  return Number.isFinite(value) ? `${Number(value).toFixed(2)}\u00d7` : "\u2014";
}

function formatRatioRange(minimum: number | undefined, maximum: number | undefined): string {
  if (!Number.isFinite(minimum) || !Number.isFinite(maximum)) {
    return "\u2014";
  }
  return Number(minimum) === Number(maximum)
    ? formatRatio(minimum)
    : `${formatRatio(minimum)} \u2013 ${formatRatio(maximum)}`;
}

function formatAveragePriceWeight(total: number, count: number): string {
  if (count <= 0 || !Number.isFinite(total)) {
    return "\u2014";
  }
  return `${Math.round((total / count) * 100)}%`;
}

function formatMoney(value: number | undefined, cnyPerUSD?: number): string {
  if (!Number.isFinite(value)) {
    return "\u2014";
  }
  const amount = accountDisplayAmountFromUSD(Number(value), cnyPerUSD);
  const symbol = accountDisplayCurrency(cnyPerUSD) === "CNY" ? "\u00a5" : "$";
  if (amount === 0) {
    return `${symbol}0`;
  }
  if (Math.abs(amount) < 0.000001) {
    return `${symbol}${amount.toExponential(2)}`;
  }
  return `${symbol}${amount.toLocaleString(currentAppLanguage(), { maximumFractionDigits: 6 })}`;
}

function tokenPriceComponent(
  model: MarketModelPrice,
  meterKind: "input_tokens" | "output_tokens",
): MarketReferenceComponent | undefined {
  return (model.reference_components ?? []).find(
    (component) => component.meter_kind === meterKind && !component.qualifier,
  );
}

function indicativeUnitPrice(
  component: MarketReferenceComponent | undefined,
  model: MarketModelPrice,
  cnyPerUSD?: number,
): string {
  if (
    !component
    || model.ready_supplier_count <= 0
    || !Number.isFinite(model.indicative_ratio)
  ) {
    return "\u2014";
  }
  return formatMoney(component.price_usd * Number(model.indicative_ratio), cnyPerUSD);
}

function componentLabel(component: MarketReferenceComponent, t: TFunction): string {
  if (component.qualifier === "completed_music_track") return t("market.qualifiers.completed_music_track");
  const meter = t(`market.meters.${component.meter_kind}`, {
    defaultValue: component.meter_kind.replace(/_/g, " "),
  });
  if (!component.qualifier) {
    return meter;
  }
  const qualifier = t(`market.qualifiers.${component.qualifier}`, {
    defaultValue: component.qualifier,
  });
  return t("market.qualifiedMeter", { meter, qualifier });
}

function unitLabel(unit: string, t: TFunction): string {
  return t(`market.units.${unit}`, {
    defaultValue: unit.replace(/_/g, " "),
  });
}

function mediaRateLabel(model: MarketModelPrice, t: TFunction, cnyPerUSD?: number): string | undefined {
  const components = model.reference_components ?? [];
  const song = components.find((item) => item.qualifier === "completed_music_track" && item.unit === "per_request");
  if (song && Number.isFinite(song.price_usd)) {
    return `${t("market.catalogPrice", { price: formatMoney(song.price_usd, cnyPerUSD) })} · ${t("market.units.per_track")}`;
  }
  const media = components.find((item) =>
    ["image_output_unit", "image_output_pixels", "image_output_tokens", "video_output_second", "video_pixel_seconds", "video_output_tokens", "audio_output_second", "input_characters", "input_han_weighted_characters", "input_utf8_bytes"].includes(item.meter_kind));
  if (!media) return;
  const prices = components.filter((item) => item.meter_kind === media.meter_kind && item.unit === media.unit)
    .map((item) => item.price_usd).filter(Number.isFinite);
  if (!prices.length) return;
  const low = Math.min(...prices), high = Math.max(...prices);
  const price = low === high ? formatMoney(low, cnyPerUSD) : `${formatMoney(low, cnyPerUSD)}–${formatMoney(high, cnyPerUSD)}`;
  return `${t("market.catalogPrice", { price })} · ${t(`market.meters.${media.meter_kind}`)} · ${unitLabel(media.unit, t)}`;
}

function executableUnitPrice(
  component: MarketReferenceComponent,
  model: MarketModelPrice,
  cnyPerUSD?: number,
): string {
  if (model.ready_supplier_count <= 0 || !Number.isFinite(model.indicative_ratio)) {
    return "\u2014";
  }
  return formatMoney(component.price_usd * Number(model.indicative_ratio), cnyPerUSD);
}

function marketErrorMessage(error: string, t: (key: string) => string): string {
  if (/account_http_401/i.test(error)) {
    return t("market.serverRestartRequired");
  }
  if (/auth_required|session_expired/i.test(error)) {
    return t("market.loginRequired");
  }
  if (/\b404\b|not found/i.test(error)) {
    return t("market.featureUnavailable");
  }
  return t("market.retryHint");
}

function marketWarningMessage(warning: string, t: (key: string) => string): string {
  switch (warning) {
    case "catalog_unavailable":
    case "pricing_unavailable":
    case "reference_price_unavailable":
      return t("market.warnings.referenceUnavailable");
    case "history_unavailable":
      return t("market.warnings.historyUnavailable");
    default:
      return t("market.warnings.partialData");
  }
}

function groupSupplierOffers(offers: MarketSupplierOffer[]): MarketOfferGroup[] {
  const groups = new Map<string, MarketOfferGroup>();
  for (const offer of offers) {
    const key = offer.channel_id || offer.supplier_unit_id || offer.name;
    const existing = groups.get(key);
    const group = existing ?? {
      key,
      name: offer.name || offer.channel_id || offer.supplier_unit_id,
      offers: [],
      readyCount: 0,
      priceWeightTotal: 0,
      postedMin: undefined,
      postedMax: undefined,
    };
    group.offers.push(offer);
    if (offer.ready) {
      group.readyCount += 1;
    }
    if (Number.isFinite(offer.relative_price_weight)) {
      group.priceWeightTotal += Math.max(0, offer.relative_price_weight);
    }
    if (Number.isFinite(offer.posted_ratio)) {
      group.postedMin = group.postedMin === undefined
        ? offer.posted_ratio
        : Math.min(group.postedMin, offer.posted_ratio);
      group.postedMax = group.postedMax === undefined
        ? offer.posted_ratio
        : Math.max(group.postedMax, offer.posted_ratio);
    }
    if (!existing) {
      groups.set(key, group);
    }
  }
  return [...groups.values()];
}

export function MarketPricesModal({
  platformAvailable,
  starting = false,
  supplyKey,
  cache: sharedCache,
  cacheScope = "",
  cnyPerUSD,
  initialView: requestedView = "catalog",
  channelContext,
  onClose,
}: MarketPricesModalProps) {
  useEscapeDismiss(onClose);
  const initialView = platformAvailable ? requestedView : "catalog";
  const { t } = useTranslation();
  const [localCache] = useState(createMarketPriceCache);
  const priceCache = sharedCache ?? localCache;
  const [snapshotState, setSnapshotState] = useState(() => {
    const initialQuery = {
      view: initialView, query: null,
      channelId: initialView === "offers" ? channelContext?.channelId ?? null : null,
      sort: initialView === "catalog" ? "model" : "channel", order: initialView === "catalog" ? "default" : "asc", page: 1, pageSize: MARKET_PAGE_SIZE,
    } as const;
    return { scope: cacheScope, online: platformAvailable, data: initialView === "catalog"
      ? priceCache.peekAvailable(cacheScope, initialQuery, "all", platformAvailable)
      : platformAvailable ? priceCache.peek(cacheScope, initialQuery) : null };
  });
  const snapshot = snapshotState.online === platformAvailable && snapshotState.scope === cacheScope
    ? snapshotState.data
    : null;
  const [loading, setLoading] = useState<"page" | "refresh" | false>(snapshot ? false : "page");
  const [error, setError] = useState("");
  const [refreshToken, setRefreshToken] = useState(0);
  const [activeView, setActiveView] = useState<MarketView>(initialView);
  const [purpose, setPurpose] = useState<DirectoryFilter>("all");
  const [query, setQuery] = useState("");
  const [debouncedQuery, setDebouncedQuery] = useState("");
  const [channelFilterId, setChannelFilterId] = useState<string | null>(
    initialView === "offers" ? channelContext?.channelId ?? null : null,
  );
  const [page, setPage] = useState(1);
  const [catalogSort, setCatalogSort] = useState<{
    key: CatalogSort;
    order: MarketOrder;
  }>({ key: "model", order: "default" });
  const [offerSort, setOfferSort] = useState<{
    key: OfferSort;
    order: MarketOrder;
  }>({ key: "channel", order: "asc" });
  const [expandedModels, setExpandedModels] = useState<Set<string>>(new Set());
  const [expandedOfferGroups, setExpandedOfferGroups] = useState<Set<string>>(new Set());
  const contentRef = useRef<HTMLDivElement>(null);
  const mountedRef = useRef(false);
  const requestVersionRef = useRef(0);
  const requestInFlightRef = useRef(false);
  const pendingRequestRef = useRef<MarketPriceRequest | null>(null);
  const [refreshGate] = useState(createRefreshGate);
  const previousSupply = useRef({ starting, supplyKey });
  const earlyRefreshes = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      requestVersionRef.current += 1;
      pendingRequestRef.current = null;
    };
  }, []);

  useEffect(() => {
    const text = query.trim();
    if (text === debouncedQuery) return;
    const timer = window.setTimeout(() => {
      setDebouncedQuery(text);
      setPage(1);
    }, 220);
    return () => window.clearTimeout(timer);
  }, [query, debouncedQuery]);

  // Start new results at the top, but keep the reading position on price refresh.
  useEffect(() => {
    if (contentRef.current) contentRef.current.scrollTop = 0;
  }, [activeView, channelFilterId, debouncedQuery, page, purpose]);

  const drainMarketRequests = useCallback(async () => {
    if (requestInFlightRef.current) return;
    requestInFlightRef.current = true;
    try {
      // Coalesce updates from the same render without delaying a user-initiated page turn.
      await Promise.resolve();
      while (
        mountedRef.current
        && document.visibilityState === "visible"
        && pendingRequestRef.current
      ) {
        const request = pendingRequestRef.current;
        pendingRequestRef.current = null;

        try {
          const query = {
            view: request.view,
            query: request.query,
            channelId: request.channelId,
            sort: request.sort,
            order: request.order,
            page: request.page,
            pageSize: request.pageSize,
          };
          const nextSnapshot = request.view === "catalog"
            ? await priceCache.fetchAvailable(request.scope, query, request.purpose, request.online, () =>
              mountedRef.current && document.visibilityState === "visible" && request.version === requestVersionRef.current)
            : await priceCache.fetch(request.scope, query);
          if (
            mountedRef.current
            && request.version === requestVersionRef.current
          ) {
            if (
              nextSnapshot?.pagination
              && nextSnapshot.pagination.page !== request.page
            ) {
              setPage(nextSnapshot.pagination.page);
            }
            setSnapshotState({
              scope: request.scope,
              online: request.online,
              data: nextSnapshot,
            });
          }
        } catch (reason) {
          if (
            mountedRef.current
            && request.version === requestVersionRef.current
          ) {
            refreshGate.reset();
            if (!(reason instanceof DOMException && reason.name === "AbortError")) setError(String(reason));
          }
        }
      }
    } finally {
      requestInFlightRef.current = false;
      if (mountedRef.current && !pendingRequestRef.current) {
        setLoading(false);
      }
    }
  }, [priceCache, refreshGate]);

  useEffect(() => {
    setExpandedModels(new Set());
    setExpandedOfferGroups(new Set(activeView === "offers" && channelFilterId ? [channelFilterId] : []));
  }, [activeView, catalogSort, offerSort, channelFilterId, debouncedQuery, page, cacheScope, purpose]);

  useEffect(() => {
    if (!platformAvailable && activeView === "offers") {
      requestVersionRef.current += 1;
      pendingRequestRef.current = null;
      refreshGate.reset();
      setSnapshotState({ scope: cacheScope, online: platformAvailable, data: null });
      setError("");
      setLoading(false);
      return;
    }

    const activeSort = activeView === "catalog" ? catalogSort : offerSort;
    const version = ++requestVersionRef.current;
    const request = {
      version,
      scope: cacheScope,
      view: activeView,
      query: debouncedQuery || null,
      channelId: activeView === "offers" ? channelFilterId : null,
      sort: activeSort.key,
      order: activeSort.order,
      page,
      pageSize: MARKET_PAGE_SIZE,
      purpose, online: platformAvailable,
    };
    const cached = activeView === "catalog"
      ? priceCache.peekAvailable(cacheScope, request, purpose, platformAvailable)
      : priceCache.peek(cacheScope, request);
    if (cached) setSnapshotState({ scope: cacheScope, online: platformAvailable, data: cached });
    if (document.visibilityState !== "visible") return;
    refreshGate.begin({ force: true });
    setLoading(cached ? "refresh" : "page");
    setError("");
    pendingRequestRef.current = request;
    void drainMarketRequests();
  }, [
    activeView,
    catalogSort,
    cacheScope,
    channelFilterId,
    debouncedQuery,
    drainMarketRequests,
    offerSort,
    page,
    platformAvailable,
    purpose,
    priceCache,
    refreshGate,
    refreshToken,
  ]);

  useEffect(() => {
    const previous = previousSupply.current;
    previousSupply.current = { starting, supplyKey };
    if (previous.supplyKey === supplyKey && previous.starting === starting) return;
    earlyRefreshes.current = 0;
    priceCache.revalidate();
    if (document.visibilityState === "visible") setRefreshToken((current) => current + 1);
  }, [priceCache, starting, supplyKey]);

  // A cold dev server can have no suppliers yet. Check briefly for first
  // registration, and follow an explicit stale response promptly. Don't
  // keep polling a genuinely empty or offline market at the startup cadence.
  const waitingForSupply = starting || snapshot?.marketEmpty || snapshot?.refreshPending;
  useEffect(() => {
    if (!waitingForSupply) {
      earlyRefreshes.current = 0;
      return;
    }
    if (loading || error || snapshot?.marketError || earlyRefreshes.current >= 12) return;
    const timer = window.setTimeout(() => {
      if (document.visibilityState !== "visible") return;
      earlyRefreshes.current += 1;
      priceCache.revalidate();
      setRefreshToken((current) => current + 1);
    }, snapshot?.refreshPending ? 1500 : 5000);
    return () => window.clearTimeout(timer);
  }, [waitingForSupply, snapshot, loading, error, priceCache]);

  useEffect(() => {
    if (!platformAvailable && activeView === "offers") {
      return undefined;
    }
    // Capacity changes the indicative price; poll only while this dialog is open and visible.
    const timer = window.setInterval(() => {
      if (document.visibilityState !== "visible" || requestInFlightRef.current) return;
      if (refreshGate.begin({ throttle: true })) {
        priceCache.revalidate();
        setRefreshToken((current) => current + 1);
      }
    }, MARKET_PRICE_CACHE_TTL_MS);
    const resume = () => {
      if (document.visibilityState === "visible") setRefreshToken((current) => current + 1);
    };
    document.addEventListener("visibilitychange", resume);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", resume);
    };
  }, [platformAvailable, activeView, refreshGate, priceCache]);

  const refreshSnapshot = useCallback(() => {
    if (!refreshGate.begin({ throttle: true })) return;
    priceCache.revalidate();
    setRefreshToken((current) => current + 1);
  }, [refreshGate, priceCache]);

  const offerGroups = useMemo(
    () => groupSupplierOffers(snapshot?.my_offers ?? []),
    [snapshot?.my_offers],
  );

  const snapshotMatchesView = Boolean(
    snapshot && (!snapshot.view || snapshot.view === activeView)
    && (activeView !== "catalog" || snapshot.directoryPurpose === purpose),
  );
  const visibleModels = snapshotMatchesView && activeView === "catalog"
    ? snapshot?.models ?? []
    : [];
  const visibleOfferGroups = snapshotMatchesView && activeView === "offers"
    ? offerGroups
    : [];
  const modelTotal = snapshot?.model_total
    ?? (snapshot?.view === "offers" ? 0 : snapshot?.models.length ?? 0);
  const catalogTabTotal = snapshot && snapshot.view !== "offers" && activeView === "catalog"
    ? modelTotal : priceCache.availableTotal(cacheScope);
  const offerGroupTotal = snapshot?.offer_group_total
    ?? (snapshot?.view === "catalog" ? 0 : offerGroups.length);
  const visibleWarnings = (snapshot?.warnings ?? []).filter(
    (warning) => warning !== "history_unavailable",
  );

  const observedAt = useMemo(() => {
    if (!snapshot?.observed_at) {
      return "\u2014";
    }
    const value = new Date(snapshot.observed_at);
    return Number.isNaN(value.getTime()) ? snapshot.observed_at : value.toLocaleString();
  }, [snapshot?.observed_at]);

  const toggleModel = (model: string) => {
    setExpandedModels((current) => {
      const next = new Set(current);
      if (next.has(model)) {
        next.delete(model);
      } else {
        next.add(model);
      }
      return next;
    });
  };

  const toggleOfferGroup = (groupKey: string) => {
    setExpandedOfferGroups((current) => {
      const next = new Set(current);
      if (next.has(groupKey)) {
        next.delete(groupKey);
      } else {
        next.add(groupKey);
      }
      return next;
    });
  };

  const changeView = (view: MarketView) => {
    if (view === activeView) {
      return;
    }
    setActiveView(view);
    setPage(1);
    setExpandedModels(new Set());
    setExpandedOfferGroups(new Set(
      view === "offers" && channelFilterId ? [channelFilterId] : [],
    ));
  };

  const changeCatalogSort = (key: CatalogSort) => {
    setCatalogSort((current) => ({
      key,
      order: key === "model"
        ? (current.key !== "model" ? "default"
          : current.order === "default" ? "asc"
            : current.order === "asc" ? "desc" : "default")
        : current.key === key && current.order === "desc" ? "asc" : "desc",
    }));
    setPage(1);
    setExpandedModels(new Set());
  };

  const changeOfferSort = (key: OfferSort) => {
    setOfferSort((current) => ({
      key,
      order: current.key === key
        ? (current.order === "desc" ? "asc" : "desc")
        : (key === "channel" ? "asc" : "desc"),
    }));
    setPage(1);
    setExpandedOfferGroups(new Set());
  };

  return (
    <DialogBackdrop
      className="market-prices-backdrop"
      aria-label={t("market.title")}
    >
      <div className="modal-panel market-prices-modal">
        <div className="market-data-toolbar">
          <div
            className="account-center-tabs market-view-tabs"
            role="tablist"
            aria-label={t("market.viewAria")}
          >
            <button
              className={activeView === "catalog" ? "active" : ""}
              data-testid="market-catalog-tab"
              type="button"
              role="tab"
              title={platformAvailable ? t("market.subtitle") : undefined}
              aria-selected={activeView === "catalog"}
              onClick={() => changeView("catalog")}
            >
              {t("market.catalogTab")}
              {catalogTabTotal != null && <span>{catalogTabTotal}</span>}
            </button>
            {platformAvailable && <button
              className={activeView === "offers" ? "active" : ""}
              data-testid="market-offers-tab"
              type="button"
              role="tab"
              aria-selected={activeView === "offers"}
              onClick={() => changeView("offers")}
            >
              {t("market.offersTab")}
              {snapshot && <span>{offerGroupTotal}</span>}
            </button>}
          </div>
          <div className="market-filters">
            {activeView === "catalog" && (
              <select
                aria-label={t("market.directory.filter")}
                value={purpose}
                onChange={(event) => {
                  setPurpose(event.currentTarget.value as DirectoryFilter);
                  setPage(1);
                }}
              >
                <option value="all">{t("market.directory.all")}</option>
                {operationKeys.map((key) => <option key={key} value={key}>{t(`market.directory.${key}`)}</option>)}
              </select>
            )}
            <label className="market-search">
              <Search aria-hidden="true" size={15} />
              <input
                type="search"
                value={query}
                aria-label={t(activeView === "catalog" ? "market.directory.search" : "market.searchAria")}
                placeholder={t(activeView === "catalog" ? "market.directory.search" : "market.searchPlaceholder")}
                onChange={(event) => setQuery(event.currentTarget.value)}
              />
            </label>
          </div>
          <ModalCloseButton onClick={onClose} />
        </div>

        <div className="market-snapshot-content" ref={contentRef}>
          <div className="market-overview-shell">
            {platformAvailable && <dl className="market-overview">
              <div>
                <dt>{t("market.routingPolicy")}</dt>
                <dd>
                  <span>{t("market.withinBest")}</span>
                  <small>{t("market.routingPolicyHint")}</small>
                </dd>
              </div>
              <div>
                <dt>{t("market.updatedAt")}</dt>
                <dd>{observedAt}</dd>
              </div>
            </dl>}
            <button
              className="quiet market-overview-refresh"
              type="button"
              disabled={!!loading}
              onClick={refreshSnapshot}
            >
              <RefreshCw className={loading ? "spin-icon" : ""} size={15} />
              {t("common.refresh")}
            </button>
          </div>

          {!platformAvailable && activeView === "offers" && (
            <div className="market-inline-notice" role="status">
              <CircleDollarSign aria-hidden="true" size={20} />
              <div>
                <strong>{t("market.platformRequired")}</strong>
                <span>{t("market.platformRequiredHint")}</span>
              </div>
            </div>
          )}

          {(error || snapshot?.marketError) && (
            <div className="market-inline-notice" role="status">
              <CircleDollarSign aria-hidden="true" size={20} />
              <div>
                <strong>{t("market.unavailable")}</strong>
                <span>{marketErrorMessage(error || snapshot?.marketError || "", t)}</span>
              </div>
            </div>
          )}
          {snapshot?.directoryUnavailable && <p className="market-inline-notice" role="status">{t("market.directory.error")}</p>}

          {visibleWarnings.length > 0 && (
            <div className="market-inline-notice" role="status">
              <CircleDollarSign aria-hidden="true" size={20} />
              <div>
                <strong>{t("market.partialData")}</strong>
                {visibleWarnings.map((warning) => (
                  <span key={warning}>{marketWarningMessage(warning, t)}</span>
                ))}
              </div>
            </div>
          )}

          {loading && !snapshotMatchesView ? (
            <div className="market-empty">{t("common.loading")}</div>
          ) : !platformAvailable && activeView === "offers" ? (
            <div className="market-empty">{t("market.platformPlaceholder")}</div>
          ) : error && !snapshot ? (
            <div className="market-empty">{t("market.unavailablePlaceholder")}</div>
          ) : snapshot ? (
            <div className="market-data-shell">
              {activeView === "catalog" ? (
                <div
                  className="market-view-panel"
                  role="tabpanel"
                  aria-label={t("market.catalogTab")}
                >
                  <div className="market-view-intro">
                    <p>{t("market.catalogHint")}</p>
                    <span>{t("market.resultCount", {
                      filtered: snapshot.pagination?.total ?? visibleModels.length,
                      total: modelTotal,
                    })}</span>
                  </div>
                  {visibleModels.length > 0 ? (
                    <>
                      <div className="market-list-header market-model-grid" role="row">
                        <MarketSortButton
                          active={catalogSort.key === "model"}
                          direction={catalogSort.order}
                          label={t(catalogSort.key === "model" && catalogSort.order === "default"
                            ? "market.columns.modelDefault" : "market.columns.model")}
                          title={t("market.modelSortHint")}
                          onClick={() => changeCatalogSort("model")}
                        />
                        <span className="market-column-label">{t("market.columns.source")}</span>
                        <span
                          className="market-column-label"
                          title={t("market.modelStatus.hint")}
                        >
                          {t("market.columns.status")}
                        </span>
                        <MarketSortButton
                          active={catalogSort.key === "input"}
                          direction={catalogSort.order}
                          label={t("market.columns.inputPrice")}
                          onClick={() => changeCatalogSort("input")}
                        />
                        <MarketSortButton
                          active={catalogSort.key === "output"}
                          direction={catalogSort.order}
                          label={t("market.columns.outputPrice")}
                          onClick={() => changeCatalogSort("output")}
                        />
                        <MarketSortButton
                          active={catalogSort.key === "ratio"}
                          direction={catalogSort.order}
                          label={t("market.columns.executableRatio")}
                          onClick={() => changeCatalogSort("ratio")}
                        />
                        <span aria-hidden="true" />
                      </div>
                      <div className="market-price-list">
                        {visibleModels.map((model) => {
                          const dir = model.directory;
                          const local = sourceMatches(dir, "local", purpose);
                          const platform = sourceMatches(dir, "platform", purpose) || (purpose === "all" && (model.routable_supplier_count ?? model.ready_supplier_count) > 0);
                          const capabilities = modelCapabilities(dir, local, platform);
                          const showPrices = !model.directoryOnly && (purpose === "all" || platform);
                          const canExpand = showPrices || capabilities.outputs.length > 0;
                          const expanded = canExpand && expandedModels.has(model.model);
                          const inputPrice = showPrices ? tokenPriceComponent(model, "input_tokens") : undefined;
                          const outputPrice = showPrices ? tokenPriceComponent(model, "output_tokens") : undefined;
                          const mediaRate = showPrices ? mediaRateLabel(model, t, cnyPerUSD) : undefined;
                          const priceWindow = model.max_context_tokens ?? model.input_tokens ?? model.context_tokens;
                          const context = modelContextLabel(capabilities.contextTokens ?? (local && !platform ? undefined : priceWindow));
                          const subtitle = capabilities.operations.map((key) => t(`market.directory.${key}`));
                          if (context) subtitle.push(t("market.contextWindow", { capacity: context }));
                          const availability = marketModelAvailability(model);
                          const state = local ? "available"
                            : (platform && model.directoryOnly) || (!platform && purpose !== "all") ? "listed"
                            : availability.state;
                          const pendingStatus = model.pricePending && !local;
                          const availabilityLabel = pendingStatus ? t("common.loading") : t(`market.modelStatus.${state}`);
                          const availabilityCounts = (availability.customReady ?? 0) > 0
                            ? t(availability.limited > 0
                              ? "market.modelStatus.readyWithCustomAndLimited"
                              : "market.modelStatus.readyWithCustom", {
                              ready: availability.ready,
                              custom: availability.customReady,
                              limited: availability.limited,
                            })
                            : availability.limited > 0 ? t("market.modelStatus.readyAndLimited", {
                              ready: availability.ready,
                              limited: availability.limited,
                            })
                            : t("market.modelStatus.readyOnly", {
                              ready: availability.ready,
                            });
                          const counts = showPrices ? (local ? t("market.modelStatus.sourceCounts", { counts: availabilityCounts }) : availabilityCounts) : "";
                          const sourceDetails = (["local", "platform"] as const).flatMap((side) => {
                            const ops = dir?.[side];
                            if (!ops || !(side === "local" ? local : platform)) return [];
                            const labels = operationKeys.filter((key) => supportsOperation(ops, key)).map((key) => t(`market.directory.${key}`));
                            return [`${t(`market.directory.${side}`)} · ${labels.join(" · ") || t("market.directory.listed")}`];
                          }).join("\n");
                          return (
                            <article className="market-model-card" key={model.model} aria-busy={model.pricePending || undefined}>
                              <div className="market-model-heading market-model-grid">
                                <div className="market-model-identity">
                                  <h3 title={model.model}>{modelDisplayName(model.model)}</h3>
                                  {subtitle.length > 0 && <small>{subtitle.join(" · ")}</small>}
                                  {mediaRate && <small>{mediaRate}</small>}
                                </div>
                                <span className="market-model-source" title={sourceDetails || undefined} aria-label={t("market.columns.source")}>
                                  {[local && t("market.local"), platform && t("market.platform")].filter(Boolean).join(" / ") || "—"}
                                </span>
                                <div
                                  className={`market-model-status market-model-status-${state}`}
                                  aria-label={counts ? t("market.modelStatus.aria", { status: availabilityLabel, counts }) : availabilityLabel}
                                  title={t("market.modelStatus.hint")}
                                >
                                  <strong>
                                    {!pendingStatus && <span className="market-model-status-dot" aria-hidden="true" />}
                                    {availabilityLabel}
                                  </strong>
                                  {counts && <small>{counts}</small>}
                                </div>
                                <div
                                  className="market-row-metric market-row-token-price market-row-input-price"
                                  aria-label={t("market.columns.inputPrice")}
                                  title={t("market.indicativePriceHint")}
                                >
                                  <strong>{model.pricePending ? "…" : indicativeUnitPrice(inputPrice, model, cnyPerUSD)}</strong>
                                  {inputPrice && <small>{unitLabel(inputPrice.unit, t)}</small>}
                                </div>
                                <div
                                  className="market-row-metric market-row-token-price market-row-output-price"
                                  aria-label={t("market.columns.outputPrice")}
                                  title={t("market.indicativePriceHint")}
                                >
                                  <strong>{model.pricePending ? "…" : indicativeUnitPrice(outputPrice, model, cnyPerUSD)}</strong>
                                  {outputPrice && <small>{unitLabel(outputPrice.unit, t)}</small>}
                                </div>
                                <div className="market-row-metric market-row-metric-wide market-row-executable" aria-label={t("market.columns.executableRatio")}>
                                  <strong>
                                    {model.pricePending ? "…" : showPrices && model.ready_supplier_count > 0
                                      ? formatRatio(model.indicative_ratio)
                                      : "\u2014"}
                                  </strong>
                                </div>
                                <button
                                  className="market-expand-button"
                                  type="button"
                                  disabled={!canExpand}
                                  aria-expanded={expanded}
                                  aria-label={t(
                                    expanded ? "market.collapseModel" : "market.expandModel",
                                    { model: modelDisplayName(model.model) },
                                  )}
                                  onClick={() => toggleModel(model.model)}
                                >
                                  <ChevronDown aria-hidden="true" size={17} />
                                </button>
                              </div>

                              {expanded && capabilities.outputs.length > 0 && (
                                <dl className="market-declared-outputs">
                                  <dt>{t("market.directory.declaredOutputs")}</dt>
                                  <dd>
                                    {capabilities.outputs.map((kind) => t(`market.directory.output.${kind}`)).join(" · ")}
                                    {(local || platform) && capabilities.operations.length === 0 && (
                                      <small>{t("market.directory.noMediaTask")}</small>
                                    )}
                                  </dd>
                                </dl>
                              )}
                              {expanded && showPrices && (
                                (model.reference_components ?? []).length > 0 ? (
                                  <>
                                    {model.pricing_confidence === "variant_fallback" && (
                                      <p className="section-hint" title={model.pricing_rule_id}>
                                        {t("market.variants.modelBasis")}
                                      </p>
                                    )}
                                    <div className="market-component-list">
                                      {(model.reference_components ?? []).map((component, index) => (
                                        <div
                                          className="market-component-row"
                                          key={`${component.meter_kind}|${component.qualifier ?? ""}|${component.unit}|${index}`}
                                        >
                                          <div>
                                            <span>{componentLabel(component, t)}</span>
                                            <small>{t("market.catalogPrice", {
                                              price: formatMoney(component.price_usd, cnyPerUSD),
                                            })}</small>
                                          </div>
                                          <div className="market-component-price">
                                            <strong>{executableUnitPrice(component, model, cnyPerUSD)}</strong>
                                            <small>{unitLabel(component.qualifier === "completed_music_track" ? "per_track" : component.unit, t)}</small>
                                          </div>
                                        </div>
                                      ))}
                                    </div>
                                  </>
                                ) : (
                                  <p className="market-no-components">
                                    {t("market.noPriceComponents")}
                                  </p>
                                )
                              )}
                            </article>
                          );
                        })}
                      </div>
                      <MarketPager
                        pagination={snapshot.pagination}
                        loading={loading === "page"}
                        onPageChange={(nextPage) => {
                          setPage(nextPage);
                          setExpandedModels(new Set());
                        }}
                        t={t}
                      />
                    </>
                  ) : (
                    <div className="market-empty market-empty-compact">
                      {modelTotal > 0
                        ? t("market.noMatches")
                        : (starting || snapshot.refreshPending) && earlyRefreshes.current < 12
                          ? t("market.waitingForSupply") : t("market.noModels")}
                    </div>
                  )}
                </div>
              ) : (
                <div
                  className="market-view-panel"
                  role="tabpanel"
                  aria-label={t("market.offersTab")}
                >
                  <div className="market-view-intro">
                    <p>{t("market.offersHint")}</p>
                    <span>{t("market.resultCount", {
                      filtered: snapshot.pagination?.total ?? visibleOfferGroups.length,
                      total: offerGroupTotal,
                    })}</span>
                  </div>
                  {channelFilterId && channelContext && (
                    <div className="market-channel-scope" role="status">
                      <span>{t("market.currentChannelScope", {
                        channel: channelContext.channelName,
                      })}</span>
                      <button
                        type="button"
                        onClick={() => {
                          setChannelFilterId(null);
                          setPage(1);
                          setExpandedOfferGroups(new Set());
                        }}
                      >
                        {t("market.showAllOffers")}
                      </button>
                    </div>
                  )}
                  {visibleOfferGroups.length > 0 ? (
                    <>
                      <div className="market-list-header market-offer-grid" role="row">
                        <MarketSortButton
                          active={offerSort.key === "channel"}
                          direction={offerSort.order}
                          label={t("market.columns.channel")}
                          onClick={() => changeOfferSort("channel")}
                        />
                        <MarketSortButton
                          active={offerSort.key === "models"}
                          direction={offerSort.order}
                          label={t("market.columns.models")}
                          onClick={() => changeOfferSort("models")}
                        />
                        <MarketSortButton
                          active={offerSort.key === "ready"}
                          direction={offerSort.order}
                          label={t("market.columns.ready")}
                          onClick={() => changeOfferSort("ready")}
                        />
                        <MarketSortButton
                          active={offerSort.key === "ratio"}
                          direction={offerSort.order}
                          label={t("market.columns.currentRatio")}
                          onClick={() => changeOfferSort("ratio")}
                        />
                        <span className="market-column-label" title={t("market.priceWeightHint")}>
                          {t("market.columns.priceWeight")}
                        </span>
                        <span aria-hidden="true" />
                      </div>
                      <div className="market-offer-groups">
                        {visibleOfferGroups.map((group) => {
                          const expanded = expandedOfferGroups.has(group.key);
                          return (
                            <section className="market-offer-group" key={group.key}>
                              <div className="market-offer-group-heading market-offer-grid">
                                <span className="market-offer-group-identity">
                                  <strong>{group.name}</strong>
                                  <small>{t("market.channelOfferSummary", {
                                    count: group.offers.length,
                                  })}</small>
                                </span>
                                <span className="market-offer-group-metric">
                                  <strong>{group.offers.length}</strong>
                                </span>
                                <span className="market-offer-group-metric">
                                  <strong>{group.readyCount}</strong>
                                </span>
                                <span className="market-offer-group-metric">
                                  <strong>{formatRatioRange(group.postedMin, group.postedMax)}</strong>
                                </span>
                                <span className="market-offer-group-metric" title={t("market.priceWeightHint")}>
                                  <strong>{formatAveragePriceWeight(
                                    group.priceWeightTotal,
                                    group.offers.length,
                                  )}</strong>
                                </span>
                                <button
                                  className="market-expand-button"
                                  type="button"
                                  aria-expanded={expanded}
                                  aria-label={t(
                                    expanded ? "market.collapseChannel" : "market.expandChannel",
                                    { channel: group.name },
                                  )}
                                  onClick={() => toggleOfferGroup(group.key)}
                                >
                                  <ChevronDown aria-hidden="true" size={17} />
                                </button>
                              </div>
                              {expanded && (
                                <>
                                  <table
                                    className="market-offer-table"
                                    aria-label={`${t("market.myOffers")} · ${group.name}`}
                                  >
                                    <thead>
                                      <tr>
                                        <th scope="col">{t("market.offerModel")}</th>
                                        <th scope="col">{t("market.posted")}</th>
                                        <th scope="col">{t("market.position")}</th>
                                        <th scope="col" title={t("market.suggestedHint")}>{t("market.suggested")}</th>
                                      </tr>
                                    </thead>
                                    <tbody>
                                      {group.offers.map((offer) => (
                                        <tr key={`${offer.offer_version}|${offer.model}`}>
                                          <td data-label={t("market.offerModel")}>
                                            <strong title={offer.model}>{modelDisplayName(offer.model)}</strong>
                                          </td>
                                          <td data-label={t("market.posted")}>
                                            {formatRatio(offer.posted_ratio)}
                                          </td>
                                          <td data-label={t("market.position")} title={t(`market.positionHints.${offer.position}`, {
                                            defaultValue: t("market.positionHint"),
                                          })}>
                                            {t(`market.positions.${offer.position}`, {
                                              defaultValue: offer.position,
                                            })}
                                          </td>
                                          <td data-label={t("market.suggested")}>
                                            {formatRatio(offer.suggested_ratio)}
                                          </td>
                                        </tr>
                                      ))}
                                    </tbody>
                                  </table>
                                </>
                              )}
                            </section>
                          );
                        })}
                      </div>
                      <MarketPager
                        pagination={snapshot.pagination}
                        loading={loading === "page"}
                        onPageChange={(nextPage) => {
                          setPage(nextPage);
                          setExpandedOfferGroups(new Set());
                        }}
                        t={t}
                      />
                    </>
                  ) : (
                    <div className="market-empty market-empty-compact">
                      {offerGroupTotal > 0
                        ? t("market.noMatches")
                        : t("market.noOffers")}
                    </div>
                  )}
                </div>
              )}
            </div>
          ) : null}
          {platformAvailable && <p className="market-disclaimer">
            {t("market.disclaimer", { count: snapshot?.history_record_limit ?? 5000 })}
          </p>}
        </div>
      </div>
    </DialogBackdrop>
  );
}
