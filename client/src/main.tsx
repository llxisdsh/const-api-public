import { invoke } from "@tauri-apps/api/core";
import { DEFAULT_TOOL_MODEL_INJECTION } from "./toolModelInjection";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  Check,
  ChevronDown,
  ChevronRight,
  CircleDollarSign,
  ClipboardPaste,
  CloudUpload,
  Copy,
  Download,
  ExternalLink,
  Eye,
  EyeOff,
  FolderOpen,
  Info,
  KeyRound,
  LoaderCircle,
  MessageSquareText,
  Minus,
  Network,
  Play,
  Plug,
  Plus,
  RefreshCw,
  RotateCw,
  Save,
  Square,
  Terminal,
  Trash2,
  Undo2,
  X
} from "lucide-react";
import React, { useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { useTranslation } from "react-i18next";
import { AppErrorBoundary, RendererFailure } from "./AppErrorBoundary";
import { DialogBackdrop, DialogPanel } from "./DialogBackdrop";
import { AccessPageHeader } from "./components/AccessPageHeader";
import { BuiltinSkillSetting } from "./components/BuiltinSkillSetting";
import { ToolModelInjectionSettings } from "./components/ToolModelInjectionSettings";
import { InputPriceLimitSetting } from "./components/InputPriceLimitSetting";
import {
  LegalNotice,
  LegalNoticeLoading,
  PRIVACY_POLICY_SHA256,
  PRIVACY_POLICY_VERSION,
  USER_AGREEMENT_SHA256,
  USER_AGREEMENT_VERSION,
  type LegalDocumentId,
} from "./LegalNotice";
import { ModalCloseButton } from "./ModalCloseButton";
import { PriceRatioInput } from "./PriceRatioInput";
import { modelDisplayName } from "./modelPresentation";
import { createMarketPriceCache } from "./marketPriceCache";
import { ToolDockMenuProvider } from "./ToolDockMenu";
import { SupplierSurfaceConfig } from "./components/SupplierSurfaceConfig";
import { SupplierChannelChecks } from "./components/SupplierChannelChecks";
import { SupplierModelPoolSummary } from "./components/SupplierModelPoolSummary";
import { resolveSupplierModelPoolDetails } from "./supplierModelPool";
import { SupplierRouteNotice } from "./components/SupplierRouteNotice";
import { ChannelPriorityTable } from "./components/ChannelPriorityTable";
import {
  PLATFORM_MARKET_PRIORITY_ID,
  buildModelMarketPriorityItems,
  finalizePrioritySavePatch,
} from "./channelOrdering";
import constLogoUrl from "./assets/logo.png";
import { OpenDesignImport } from "./components/OpenDesignImport";
import { AntigravityCliSetup } from "./components/AntigravityCliSetup";
import { DeviceCodeAuthorization } from "./components/DeviceCodeAuthorization";
import { PageFindBar } from "./components/PageFindBar";
import { formatAccountMoney } from "./account/accountFormat";
import {
  type AccountAuthMode,
  type AccountFundsEntryReason,
  type AccountViewRequest
} from "./account/accountTypes";
import {
  INITIAL_SYSTEM_PREFERS_DARK,
  INITIAL_THEME_PREFERENCE,
  THEME_OPTIONS,
  UI_SCRIPT_STARTED_AT,
  hasTauriRuntime,
  sourceDriverCardPresentation,
  startupConsoleInfo,
  startupLogFromUi,
  toolConfigVisualProgressRatio,
  useAppController,
  type AppTab
} from "./appController";
import {
  MAX_PRICE_RATIO,
  aboutServerLabel,
  aboutUpdateHint,
  channelKindLabel,
  channelStatusLabel,
  channelIsPlatformPooled,
  channelIsPlatformShareable,
  channelStateTone,
  credentialStatusLabel,
  debugEmptyTargetText,
  debugProtocolOptions,
  debugTargetProtocolHint,
  debugTargetTypeLabel,
  dedupeModels,
  defaultSurfaceOperationUrl,
  emptyConfig,
  endpointNetworkState,
  endpointRegistrySourceLabel,
  endpointRegistrySourceNote,
  formatRouteScore,
  formatUnixCountdown,
  generateLocalApiKey,
  healthStatusLabel,
  modelCatalogSourceLabel,
  modelCatalogSourceNote,
  modelCatalogVersionDetails,
  modelCatalogVersionHint,
  modelCatalogVersionLabel,
  protocolLabel,
  protocolDebugOutcome,
  quotaStatusLabel,
  routeCandidateFilterText,
  routeCandidateHealthText,
  routeCandidateProtocolText,
  routeNodeLabel,
  routePlanCacheText,
  routePlanStickyText,
  safetyDetailLabel,
  safetyStatusLabel,
  subscriptionProviderLabel,
  subscriptionTransportLabel,
  subscriptionWizardTitle,
  supplierChannelTransportForChannel,
  supplierChannelDiagnostic,
  supplierChannelModelCount,
  supplierChannelMetrics,
  supplierActiveRequestsLabel,
  supplierLatencyLabel,
  supplierLatencyTitle,
  supplierNetworkState,
  supplierPricingFallbackSummary,
  supplierPricingWarnings,
  supplierProtocolLatencyLabel,
  supplierProtocolLatencyParts,
  supplierRouteStatusDetail,
  supplierRouteStatusForChannel,
  surfaceLabel,
  surfaceOperationOptions,
  updateSourceLabel,
  updateSourceNote,
  updateStatusLabel
} from "./appHelpers";
import type { BuiltinSkill, DebugProtocol } from "./appTypes";
import {
  CallLogModal,
  formatByteCount,
  responseKindLabel
} from "./callLogs";
import { claudeModelListStatus, claudeModelSettingsEqual } from "./claudeModelSettings";
import { useClientModePolicy, type ClientModePolicy } from "./clientModePolicy";
import {
  BlockingConfirmDialog,
  CapabilityProfileList,
  ClaudeModelSettingsPanel,
  HiddenToolMenu,
  ModelInput,
  QuickCard,
  BrandBadge,
  SupplierChoiceCard,
  TrackSwitch,
  ToolConfigDetailPanel,
  ToolConfigPathField,
  ToolProtocolPanel,
  VsCodeExtensionLinkage,
} from "./components/AppControls";
import { GuidanceNoticeCard } from "./components/GuidanceNoticeCard";
import { LanShareChannelQuota } from "./components/LanShareChannelQuota";
import { OnboardingGuide } from "./components/OnboardingGuide";
import { DiagnosticNotice, DiagnosticsPanel } from "./diagnostics";
import {
  activeGuidanceNotice,
  balanceInterruptionNoticeKey,
} from "./guidanceNotices";
import {
  changeAppLanguage,
  currentAppLanguage,
  initializeI18n,
  localizedError,
  type SupportedLanguage,
} from "./i18n";
import { useNativeToasts } from "./nativeToasts";
import {
  dismissPlatformAnnouncement,
  platformAnnouncementDismissed,
  platformAnnouncementNoticeKey,
} from "./platformAnnouncements";
import {
  clearLocalModeChoice,
  hasChosenLocalMode,
  hasSeenOnboarding,
  markLocalModeChosen,
  markOnboardingSeen,
  pendingOnboardingStage,
  resolveOnboardingGuideState,
  resolvedUsageBalance,
  usageBalanceIsLow,
  type OnboardingGuideState,
  type OnboardingStage,
} from "./onboarding";
import {
  APPLICATION_DISPLAY_NAME,
  DEFAULT_DEVELOPMENT_ENDPOINT,
  DEVELOPMENT_PROFILE,
  PRODUCT_DISPLAY_NAME,
  RELEASE_UPDATES_SUPPORTED,
} from "./runtimeProfile";
import { installAutoHidingScrollbars } from "./scrollbarVisibility";
import {
  channelDisplayName,
  sourceDriverActionLabel,
  sourceDriverDescription,
  sourceDriverDisplayName,
  sourceDriverTitle,
} from "./sourceDriverPresentation";
import {
  sourceDriverById,
  type SourceDriver
} from "./sourceDrivers";
import "./styles.css";
import "./styles/window-shell.css";
import "./styles/editorial-paper.css";
import { supplierConcurrencyGuidance } from "./supplierGuidance";
import { QuotaVisual, quotaDetailLabel } from "./supplierQuota";
import {
  applyDocumentTheme,
  detectPlatform
} from "./theme";
import { toolCatalogEntry } from "./toolCatalog";
import {
  DEFAULT_TOOL_PROTOCOLS,
  toolConfigDetailState,
  toolConfigurationActionKey,
  toolHasManagedConfig,
  toolProtocolId,
  toolProtocolMenuState,
} from "./toolMenuPresentation";
import {
  compareToolProgramCandidates,
  isToolProgramCandidateLaunchable,
} from "./toolProgramCandidates";
import { useEscapeDismiss } from "./useEscapeDismiss";
import {
  installWebviewShortcutGuard,
  shouldInstallWebviewShortcutGuard,
} from "./webviewShortcutGuard";
export {
  advanceToolConfigProgress,
  toolFirstConfigurationNotice,
  toolConfigOperationResultNotice,
  toolConfigProgressLabel,
  toolConfigProgressRatio,
  toolConfigSuccessNotice,
  toolConfigVisualProgressRatio,
  watchToolConfigOperation
} from "./appController";

const AccountPage = React.lazy(() => import("./account/AccountPage")
  .then((module) => ({ default: module.AccountPage })));
const ConnectionGuideModal = React.lazy(() => import("./components/ConnectionGuideModal")
  .then((module) => ({ default: module.ConnectionGuideModal })));
const LanSharingDrawer = React.lazy(() => import("./components/LanSharingPanel")
  .then((module) => ({ default: module.LanSharingDrawer })));
const LanShareConnectionWizard = React.lazy(() => import("./components/LanShareConnectionWizard")
  .then((module) => ({ default: module.LanShareConnectionWizard })));
const MarketPricesModal = React.lazy(() => import("./MarketPricesModal")
  .then((module) => ({ default: module.MarketPricesModal })));
const ModelCompatibilityEditor = React.lazy(() => import("./components/ModelCompatibilityEditor")
  .then((module) => ({ default: module.ModelCompatibilityEditor })));
const SkillToolsDialog = React.lazy(() => import("./components/SkillToolsDialog")
  .then((module) => ({ default: module.SkillToolsDialog })));
const OperationCapabilityMatrix = React.lazy(() => import("./components/OperationCapabilityMatrix")
  .then((module) => ({ default: module.OperationCapabilityMatrix })));
const SupplierModelPoolDialog = React.lazy(() => import("./components/SupplierModelPoolDialog")
  .then((module) => ({ default: module.SupplierModelPoolDialog })));
type ConstApiWindow = typeof window & {
  __CONST_API_ROOT__?: ReturnType<typeof createRoot>;
  __CONST_API_SCROLLBAR_VISIBILITY_CLEANUP__?: () => void;
  __CONST_API_SHORTCUT_GUARD_CLEANUP__?: () => void;
};

const appWindow = window as ConstApiWindow;
applyDocumentTheme(INITIAL_THEME_PREFERENCE, INITIAL_SYSTEM_PREFERS_DARK);
document.documentElement.dataset.platform = detectPlatform();
document.documentElement.dataset.desktopRuntime = hasTauriRuntime() ? "tauri" : "browser";
appWindow.__CONST_API_SCROLLBAR_VISIBILITY_CLEANUP__?.();
appWindow.__CONST_API_SCROLLBAR_VISIBILITY_CLEANUP__ = installAutoHidingScrollbars();
if (shouldInstallWebviewShortcutGuard(import.meta.env.DEV, hasTauriRuntime())) {
  appWindow.__CONST_API_SHORTCUT_GUARD_CLEANUP__?.();
  appWindow.__CONST_API_SHORTCUT_GUARD_CLEANUP__ = installWebviewShortcutGuard();
}
startupConsoleInfo("[const-api][startup][ui] script loaded, readyState=%s", document.readyState);
void startupLogFromUi("script loaded");

type ProductAppProps = {
  initialTab?: AppTab;
  initialAccountAuthMode?: AccountAuthMode;
  clientModePolicy: ClientModePolicy;
  setProductionPresentationPreview: (enabled: boolean) => void;
};

type MarketPricesContext = {
  initialView: "catalog" | "offers";
  channel?: {
    channelId: string;
    channelName: string;
  };
};

function ResetLocalDataDialog({
  busy,
  onCancel,
  onConfirm,
}: {
  busy: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const { t } = useTranslation();
  const [toolsHandled, setToolsHandled] = useState(false);
  useEscapeDismiss(onCancel, !busy);

  return (
    <DialogBackdrop
      className="confirm-backdrop"
      aria-labelledby="reset-local-data-title"
      aria-describedby="reset-local-data-message"
    >
      <div className="modal-panel confirm-modal reset-local-data-modal">
        <div className="section-title-row reset-local-data-header">
          <div>
            <h2 id="reset-local-data-title">{t("about.resetLocalDataConfirmTitle")}</h2>
            <p id="reset-local-data-message">{t("about.resetLocalDataConfirmMessage")}</p>
          </div>
          <ModalCloseButton onClick={onCancel} disabled={busy} />
        </div>
        <div className="reset-local-data-tools">
          <strong>{t("about.resetLocalDataToolsTitle")}</strong>
          <p>{t("about.resetLocalDataToolsHint")}</p>
          <div className="reset-local-data-confirmation">
            <input
              type="checkbox"
              aria-label={t("about.resetLocalDataToolsConfirmed")}
              checked={toolsHandled}
              onChange={(event) => setToolsHandled(event.target.checked)}
            />
            <span>{t("about.resetLocalDataToolsConfirmed")}</span>
          </div>
        </div>
        <div className="confirm-actions">
          <button type="button" className="quiet" disabled={busy} onClick={onCancel}>
            {t("common.cancel")}
          </button>
          <button
            type="button"
            className="danger"
            disabled={busy || !toolsHandled}
            onClick={onConfirm}
          >
            {busy ? t("about.resettingLocalData") : t("about.resetLocalDataConfirmAction")}
          </button>
        </div>
      </div>
    </DialogBackdrop>
  );
}

function ProductApp({
  initialTab = "access",
  initialAccountAuthMode = "password",
  clientModePolicy,
  setProductionPresentationPreview,
}: ProductAppProps) {
  const { t } = useTranslation();
  const [onboardingStage, setOnboardingStage] = useState<OnboardingStage>("idle");
  const [onboardingSeen, setOnboardingSeen] = useState(() => hasSeenOnboarding());
  const [localModeChosen, setLocalModeChosen] = useState(() => hasChosenLocalMode());
  const [onboardingGuideCollapsed, setOnboardingGuideCollapsed] = useState(false);
  const [toolModelInjectionEditorOpen, setToolModelInjectionEditorOpen] = useState(false);
  const [skillEditor, setSkillEditor] = useState<BuiltinSkill | null>(null);
  const mediaSkillSettingRef = useRef<HTMLInputElement>(null);
  const [focusMediaSkill, setFocusMediaSkill] = useState(false);
  const {
    tab,
    setTab,
    config,
    setConfig,
    configLoadState,
    retryConfigLoad,
    localEntryStatusReady,
    status,
    supplierStatus,
    account,
    activeCallLog,
    toolConfigStatuses,
    toolConfigChecking,
    refreshVsCodeExtensionConfigStatuses,
    saveToolModelInjectionSettings,
    saveRoutingPreference,
    saveMaxInputPriceLimit,
    saveSkillTools,
    toolProtocolSelections,
    changeToolProtocolSelection,
    claudeModelSettings,
    claudeModelDraft,
    changeClaudeModelSettings,
    savedDesktopMapping,
    desktopMappingChanged,
    desktopMappingDraft,
    changeDesktopMapping,
    toolLaunching,
    toolOperationLabels,
    toolOperationProgress,
    toolLocator,
    setToolLocator,
    showMissingToolCandidates,
    setShowMissingToolCandidates,
    subscriptionWizardProvider,
    subscriptionUseSystemProxy,
    changeSubscriptionProxy,
    subscriptionWizardOpen,
    subscriptionOAuthSession,
    subscriptionCallbackInput,
    setSubscriptionCallbackInput,
    subscriptionTokenJson,
    setSubscriptionTokenJson,
    subscriptionManualOpen,
    setSubscriptionManualOpen,
    subscriptionWizardBusy,
    subscriptionWizardProgress,
    subscriptionImportCanRetry,
    supplierAddOpen,
    setSupplierAddOpen,
    supplierDetailOpen,
    selectedChannelRowId,
    supplierStartingChannelId,
    pendingSupplierChannelIds,
    showAccessAdvanced,
    setShowAccessAdvanced,
    accessGuideOpen,
    setAccessGuideOpen,
    modelAliasPreviewOpen,
    setModelAliasPreviewOpen,
    modelCompatibilityPolicy,
    modelCompatibilityDraft,
    setModelCompatibilityDraft,
    modelCompatibilitySaving,
    showSupplierAdvanced,
    setShowSupplierAdvanced,
    showSupplierSurfaceBindings,
    setShowSupplierSurfaceBindings,
    showSupplierProtocolDeclaration,
    setShowSupplierProtocolDeclaration,
    debugConsoleOpen,
    setDebugConsoleOpen,
    debugTargetType,
    expandedDebugTargetGroups,
    debugInboundProtocol,
    debugTargetProtocol,
    setDebugTargetProtocol,
    setDebugModel,
    debugPrompt,
    setDebugPrompt,
    debugStream,
    setDebugStream,
    debugSkipLocalShortCircuit,
    setDebugSkipLocalShortCircuit,
    debugClaudeServerSideCompaction,
    changeDebugClaudeServerSideCompaction,
    debugResult,
    debugRunning,
    routePlanState,
    debugEndpointRefreshing,
    debugEndpointLastRefresh,
    debugEndpointError,
    supplierTestPrompt,
    setSupplierTestPrompt,
    supplierTestResult,
    updateState,
    autostartEnabled,
    autostartBusy,
    changeAutostart,
    sleepPreventionBusy,
    changeSleepPrevention,
    developmentEndpointBusy,
    changeDevelopmentEndpoint,
    themePreference,
    setThemePreference,
    appMeta,
    toast,
    showToast,
    guidanceNotices,
    showGuidanceNotice,
    dismissGuidanceNotice,
    confirmDialog,
    appLogs,
    setAppLogs,
    logOpen,
    setLogOpen,
    copiedField,
    hasChanges,
    configActionBusy,
    routingPreferenceSaving,
    applicationDiagnostics,
    supplierStartupIssue,
    localEntryIssue,
    brandVersion,
    updateReady,
    localApiRoot,
    localBaseUrl,
    localOpenAiChatUrl,
    localAnthropicBaseUrl,
    localGeminiBaseUrl,
    channels,
    savedChannels,
    displayChannels,
    pendingPriorities,
    pendingPlatformPriority,
    priorityReorderDisabled,
    selectedChannel,
    selectedApiFormat,
    selectedModelOptions,
    selectedChannelKindLabel,
    selectedChannelFields,
    selectedPrimaryProtocolOptions,
    selectedSurfaceBindings,
    selectedSurfaceEditorRows,
    selectedChannelModel,
    selectedChannelCanDetect,
    selectedChannelCanSupply,
    selectedChannelHealth,
    selectedChannelMetrics,
    selectedChannelQuotaHealth,
    selectedChannelRouteStatus,
    selectedChannelRouteLabel,
    selectedChannelSwitchOn,
    selectedChannelHasChanges,
    selectedChannelOperation,
    selectedChannelBusy,
    supplierLocalReadyCount,
    selectedChannelLifecycle,
    supplierTotalCount,
    debugTargetGroups,
    selectedDebugTarget,
    effectiveDebugTargetId,
    debugModelOptions,
    effectiveDebugModel,
    debugResponseContent,
    debugRawResponse,
    debugMetrics,
    routePlanUnavailableReason,
    routePlanSourceText,
    debugEndpointStatusText,
    recommendedDebugTargetProtocol,
    debugConversionText,
    visibleToolCards,
    hiddenToolCards,
    hideToolCard,
    showToolCard,
    resetToolOrder,
    subscriptionCards,
    apiAccessCards,
    lanShareCards,
    customCards,
    logText,
    handleDiagnosticAction,
    refreshModelCompatibilityPolicy,
    watchModelCompatibilityPolicy,
    saveModelCompatibilityPolicy,
    resetModelCompatibilityPolicy,
    save,
    start,
    stop,
    restart,
    cancelChanges,
    changeLanAccess,
    closeSupplierDetail,
    openSupplierChannel,
    saveLocalChannelPriorities,
    openLocalSupplierCallLog,
    closeCallLog,
    refreshAccount,
    refreshEndpointRegistry,
    checkAndDownloadUpdate,
    installPreparedUpdate,
    updateSupplier,
    updateSupplierSurfaceBinding,
    toggleSupplierSurfaceProtocol,
    selectCustomSupplierDefaultProtocol,
    addSupplierOperationOverride,
    updateSupplierOperationOverride,
    removeSupplierOperationOverride,
    removeSelectedChannel,
    supplierChannelNeedsDetection,
    saveSupplierChanges,
    startSupplier,
    setMarketSharing,
    stopSelectedChannel,
    refreshSupplierModels,
    refreshRoutePlan,
    runProtocolDebug,
    testSupplierUpstream,
    selectDebugTarget,
    updateDebugInboundProtocol,
    toggleDebugTargetGroup,
    askConfirm,
    resolveConfirmDialog,
    applyToolConfig,
    toolBatchRunning,
    toolBatchOperation,
    configureLocatedTools,
    removeConfiguredTools,
    useTool,
    removeToolConfig,
    openToolLocator,
    chooseToolProgram,
    saveToolProgram,
    createSubscriptionOAuth,
    exchangeSubscriptionOAuth,
    importSubscriptionOAuthFromClipboard,
    importSubscriptionJson,
    closeSubscriptionWizard,
    addSubscriptionPreset,
    addPresetChannel,
    addLanSharePresetChannel,
    copyValue,
    copyText,
    openExternalUrl,
  } = useAppController({
    initialTab,
    initialAccountAuthMode,
    showDevelopmentPresentation: clientModePolicy.presentation.showDevelopmentTools,
  });

  const toolBatchBusy = toolBatchRunning
    || Object.values(toolLaunching).some(Boolean);

  const selectedChannelProtocolLatency = supplierProtocolLatencyParts(
    selectedChannelMetrics,
  );

  const [requestedAccountView, setRequestedAccountView] = useState<AccountViewRequest | null>(null);
  const [previewAutostartEnabled, setPreviewAutostartEnabled] = useState(false);
  const [lanShareWizardDriver, setLanShareWizardDriver] = useState<SourceDriver | null>(null);
  const [supplierAddTab, setSupplierAddTab] = useState<"official" | "local" | "lan">("official");
  const releasePreferencesPreviewOnly = clientModePolicy.presentation.showReleasePreferences
    && !clientModePolicy.capabilities.releasePreferences;
  const debugOutcome = debugResult ? protocolDebugOutcome(debugResult) : null;
  const debugOutcomeCopy = debugOutcome === "request_failed"
    ? {
        tone: "error",
        title: t("debugConsole.result.outcome.failedTitle"),
        detail: t("debugConsole.result.outcome.failedDetail", {
          status: debugResult?.http_status ?? "-",
          layer: debugResult?.error_layer || t("debugConsole.result.outcome.responseLayer"),
        }),
      }
    : debugOutcome === "compaction_triggered"
      ? {
          tone: "success",
          title: t("debugConsole.result.outcome.triggeredTitle"),
          detail: t("debugConsole.result.outcome.triggeredDetail"),
        }
      : debugOutcome === "compaction_not_triggered"
        ? {
            tone: "warning",
            title: t("debugConsole.result.outcome.notTriggeredTitle"),
            detail: t("debugConsole.result.outcome.notTriggeredDetail"),
          }
        : debugOutcome === "request_succeeded"
          ? {
              tone: "success",
              title: t("debugConsole.result.outcome.succeededTitle"),
              detail: t("debugConsole.result.outcome.succeededDetail", {
                status: debugResult?.http_status ?? "-",
              }),
            }
          : debugOutcome === "preview"
            ? {
                tone: "preview",
                title: t("debugConsole.result.outcome.previewTitle"),
                detail: t("debugConsole.result.outcome.previewDetail"),
              }
            : null;

  useEffect(() => {
    if (clientModePolicy.preview.active) return;
    setPreviewAutostartEnabled(autostartEnabled);
  }, [
    autostartEnabled,
    clientModePolicy.preview.active,
  ]);

  const usageBalance = resolvedUsageBalance(
    account.status,
    account.billingSummary,
    account.overviewSummary,
  );
  const signedIn = account.status.state === "signed_in";
  const cnyPerUSD = account.billingSummary?.display_cny_per_usd
    ?? account.overviewSummary?.display_cny_per_usd
    ?? account.status.display_cny_per_usd;
  const needsUsageBalance = signedIn && (
    onboardingStage === "needs_balance"
    || (usageBalance !== null && usageBalance <= 0)
  );
  const lowUsageBalance = signedIn
    && !needsUsageBalance
    && usageBalanceIsLow(usageBalance);
  const localModelReady = supplierLocalReadyCount > 0;
  const onboardingGuideState = resolveOnboardingGuideState({
    page: tab,
    signedIn,
    accountStatusReady: account.statusReady,
    localModeChosen,
    localModelReady,
    onboardingSeen,
    onboardingStage,
    needsUsageBalance,
    lowUsageBalance,
    supplierTotalCount,
  });
  const previousOnboardingGuideStateByTabRef = useRef(
    new Map<AppTab, OnboardingGuideState | null>([[tab, onboardingGuideState]]),
  );
  const usageBalanceLabel = usageBalance === null
    ? ""
    : formatAccountMoney(usageBalance, cnyPerUSD);

  const openAccountFunds = (reason: AccountFundsEntryReason = "onboarding") => {
    setRequestedAccountView({ view: "funds", token: Date.now(), reason });
    setTab("account");
  };

  const completeOnboarding = () => {
    markOnboardingSeen();
    setOnboardingSeen(true);
    setOnboardingStage("idle");
  };

  const startRegistration = () => {
    clearLocalModeChoice();
    setLocalModeChosen(false);
    account.setters.authMode("register");
    setTab("account");
  };

  const chooseLocalMode = () => {
    markLocalModeChosen();
    setLocalModeChosen(true);
    if (!localModelReady) setTab("supplier");
  };

  const focusOnboardingGuide = (shake = false) => {
    window.requestAnimationFrame(() => {
      const guide = document.getElementById("onboarding-guide");
      if (shake && guide && !window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) {
        guide.classList.remove("is-gate-attention");
        void guide.offsetWidth;
        guide.classList.add("is-gate-attention");
        guide.addEventListener("animationend", () => {
          guide.classList.remove("is-gate-attention");
        }, { once: true });
      }
      guide?.scrollIntoView?.({ behavior: "smooth", block: "start" });
      guide?.focus({ preventScroll: true });
    });
  };

  const prepareToolUse = () => {
    if (!signedIn && !localModelReady && !localModeChosen) {
      setOnboardingGuideCollapsed(false);
      setTab("access");
      focusOnboardingGuide(true);
      return false;
    }
    if (!signedIn && !localModelReady) {
      setOnboardingGuideCollapsed(false);
      setTab("supplier");
      focusOnboardingGuide(true);
      return false;
    }
    completeOnboarding();
    return true;
  };

  useEffect(() => {
    const previousStates = previousOnboardingGuideStateByTabRef.current;
    if (!previousStates.has(tab)) {
      previousStates.set(tab, onboardingGuideState);
      return;
    }
    const previousState = previousStates.get(tab);
    previousStates.set(tab, onboardingGuideState);
    if (previousState === onboardingGuideState) return;
    setOnboardingGuideCollapsed(false);
  }, [onboardingGuideState, tab]);

  useEffect(() => {
    if (!signedIn) {
      setOnboardingStage("idle");
      return;
    }
    if (onboardingSeen || usageBalance === null) return;
    const pendingStage = pendingOnboardingStage({ ...account.status, balance: usageBalance });
    if (pendingStage === "idle") return;
    setOnboardingStage(pendingStage);
  }, [signedIn, account.status, onboardingSeen, usageBalance]);

  useEffect(() => {
    if (onboardingStage === "needs_balance" || onboardingStage === "ready_to_use") {
      setTab("access");
    }
  }, [onboardingStage]);

  useEffect(() => {
    if (onboardingStage === "needs_balance" && usageBalance !== null && usageBalance > 0) {
      setOnboardingStage("ready_to_use");
    }
  }, [onboardingStage, usageBalance]);

  useNativeToasts(hasTauriRuntime(), (notice) => {
    if (notice.code === "insufficient_balance") {
      dismissGuidanceNotice(balanceInterruptionNoticeKey);
      showGuidanceNotice({
        dedupeKey: balanceInterruptionNoticeKey,
        scope: "global",
        tone: "warning",
        icon: "account",
        eyebrow: t("nativeNotices.insufficientBalance.eyebrow"),
        title: t("nativeNotices.insufficientBalance.title"),
        body: t("nativeNotices.insufficientBalance.body"),
        actions: [{
          id: "open_account_funds",
          label: t("nativeNotices.insufficientBalance.action"),
        }],
        dismissible: true,
      });
      return;
    }
    if (notice.code === "platform_access_restricted") {
      const restrictionUntil = notice.restrictionUntil
        ? new Date(notice.restrictionUntil)
        : null;
      const restrictionUntilLabel = restrictionUntil && Number.isFinite(restrictionUntil.getTime())
        ? restrictionUntil.toLocaleString(currentAppLanguage(), { hour12: false })
        : null;
      showGuidanceNotice({
        dedupeKey: notice.dedupeKey,
        scope: "global",
        tone: "warning",
        icon: "warning",
        eyebrow: t("nativeNotices.platformAccessRestricted.eyebrow"),
        title: t("nativeNotices.platformAccessRestricted.title"),
        body: restrictionUntilLabel
          ? t("nativeNotices.platformAccessRestricted.bodyWithTime", { until: restrictionUntilLabel })
          : t("nativeNotices.platformAccessRestricted.body"),
        dismissible: true,
      });
      return;
    }
    if (notice.code === "platform_announcement_clear") {
      dismissGuidanceNotice(platformAnnouncementNoticeKey);
      return;
    }
    if (platformAnnouncementDismissed(notice)) return;
    showGuidanceNotice({
      dedupeKey: notice.dedupeKey,
      announcement: { version: notice.version, accountKey: notice.accountKey },
      scope: "global",
      tone: "info",
      icon: "info",
      title: notice.title,
      body: notice.body,
      dismissible: true,
    });
    void invoke("request_client_attention").catch(() => {
      // Browser builds and a shutting-down native host cannot request attention.
    });
  });

  const connectionGuideModels = useMemo(
    () => dedupeModels([
      ...modelCompatibilityPolicy.localAvailableModels,
      ...modelCompatibilityPolicy.platformAvailableModels,
    ]),
    [
      modelCompatibilityPolicy.localAvailableModels,
      modelCompatibilityPolicy.platformAvailableModels,
    ],
  );
  const claudeModelOptions = useMemo(() => {
    const catalogById = new Map(modelCompatibilityPolicy.catalogModels.map((model) => [
      model.id.trim().toLowerCase(),
      model,
    ]));
    return connectionGuideModels.filter((model) => {
      const normalized = model.trim().toLowerCase();
      if (!normalized || normalized === "code-cheap" || normalized === "<local-anything>") {
        return false;
      }
      return catalogById.get(normalized)?.tool_call !== false;
    });
  }, [connectionGuideModels, modelCompatibilityPolicy.catalogModels]);
  const selectedSourceDriver = sourceDriverById(selectedChannel.source_driver);
  const selectedChannelDisplayName = sourceDriverDisplayName(selectedSourceDriver, selectedChannel.name, selectedChannel.id);
  const [legalDocumentOpen, setLegalDocumentOpen] = useState<LegalDocumentId | null>(null);
  const [resetLocalDataConfirmOpen, setResetLocalDataConfirmOpen] = useState(false);
  const [resetLocalDataBusy, setResetLocalDataBusy] = useState(false);
  const [resetLocalDataError, setResetLocalDataError] = useState("");
  const [marketPricesContext, setMarketPricesContext] = useState<MarketPricesContext | null>(null);
  const [marketPriceCache] = useState(createMarketPriceCache);
  const marketPriceScope = JSON.stringify([
    account.status.state, account.status.platform_id, account.status.user_id,
  ]);
  useEffect(() => {
    marketPriceCache.clear();
  }, [marketPriceCache, marketPriceScope]);
  const [supplierModelPoolOpen, setSupplierModelPoolOpen] = useState(false);
  const [lanSharingOpen, setLanSharingOpen] = useState(false);
  const [platformMarketDetailOpen, setPlatformMarketDetailOpen] = useState(false);
  const experimentalToolsUnlockedRef = useRef(clientModePolicy.experimental.toolsUnlocked);
  const selectedChannelTransport = channelIsPlatformPooled(selectedChannel)
    ? supplierChannelTransportForChannel(supplierStatus, selectedChannel.id)
    : undefined;
  const selectedChannelIssue = supplierChannelDiagnostic(selectedChannel, supplierStatus, pendingSupplierChannelIds);
  const selectedModelPool = useMemo(() => resolveSupplierModelPoolDetails({
    observedModels: selectedChannel.models.length > 0 ? selectedChannel.models : [selectedChannelModel].filter(Boolean),
    routeStatus: selectedChannelRouteStatus,
    platformRegistered: selectedChannel.share_enabled && selectedChannelTransport?.platform_registered === true,
  }), [selectedChannel.models, selectedChannel.share_enabled, selectedChannelModel, selectedChannelRouteStatus, selectedChannelTransport?.platform_registered]);
  const selectedConcurrencyGuidance = supplierConcurrencyGuidance(
    selectedChannel.max_concurrency,
  );
  useEffect(() => {
    setSupplierModelPoolOpen(false);
  }, [selectedChannel.id]);
  useEffect(() => {
    if (!supplierDetailOpen) setSupplierModelPoolOpen(false);
  }, [supplierDetailOpen]);
  useEffect(() => {
    if (tab !== "supplier") {
      setLanSharingOpen(false);
      setPlatformMarketDetailOpen(false);
    }
  }, [tab]);
  useEffect(() => {
    if (!signedIn || supplierDetailOpen) setPlatformMarketDetailOpen(false);
  }, [signedIn, supplierDetailOpen]);
  useEffect(() => {
    if (tab !== "access") setShowAccessAdvanced(false);
  }, [tab, setShowAccessAdvanced]);
  useEffect(() => {
    if (!focusMediaSkill) return;
    if (!showAccessAdvanced) {
      setFocusMediaSkill(false);
      return;
    }
    if (configLoadState !== "ready") return;
    const frame = window.requestAnimationFrame(() => {
      const input = mediaSkillSettingRef.current;
      input?.focus({ preventScroll: true });
      input?.scrollIntoView({ block: "center" });
      setFocusMediaSkill(false);
    });
    return () => window.cancelAnimationFrame(frame);
  }, [focusMediaSkill, showAccessAdvanced, configLoadState]);
  useEffect(() => {
    if (!clientModePolicy.presentation.showDebugConsole && debugConsoleOpen) {
      setDebugConsoleOpen(false);
    }
  }, [
    clientModePolicy.presentation.showDebugConsole,
    debugConsoleOpen,
    setDebugConsoleOpen,
  ]);
  useEffect(() => {
    const wasUnlocked = experimentalToolsUnlockedRef.current;
    const isUnlocked = clientModePolicy.experimental.toolsUnlocked;
    experimentalToolsUnlockedRef.current = isUnlocked;
    if (wasUnlocked || !isUnlocked) return;
    if (tab === "access") setShowAccessAdvanced(true);
    showToast(t("debugConsole.experimental.unlocked"), "success", 4200);
  }, [
    clientModePolicy.experimental.toolsUnlocked,
    setShowAccessAdvanced,
    showToast,
    t,
    tab,
  ]);
  const inlineOverlayOpen = Boolean(
    accessGuideOpen
    || showAccessAdvanced
    || marketPricesContext
    || toolLocator
    || supplierAddOpen
    || subscriptionWizardOpen
    || supplierDetailOpen
    || platformMarketDetailOpen
    || modelAliasPreviewOpen
    || toolModelInjectionEditorOpen
    || debugConsoleOpen
    || lanSharingOpen
    || logOpen,
  );
  const guidanceLayerSuspended = Boolean(
    inlineOverlayOpen
    || confirmDialog
    || resetLocalDataConfirmOpen
    || legalDocumentOpen,
  );
  const visibleGuidanceNotice = activeGuidanceNotice(guidanceNotices, tab);
  const visibleOnboardingGuideState = guidanceLayerSuspended ? null : onboardingGuideState;
  const onboardingGuideRenderedCollapsed = onboardingGuideCollapsed;
  const guidanceNoticeCount = guidanceLayerSuspended
    ? 0
    : (visibleOnboardingGuideState ? 1 : 0) + (visibleGuidanceNotice ? 1 : 0);
  useEscapeDismiss(() => {
    if (marketPricesContext) {
      setMarketPricesContext(null);
    } else if (logOpen) {
      setLogOpen(false);
    } else if (debugConsoleOpen) {
      setDebugConsoleOpen(false);
    } else if (platformMarketDetailOpen) {
      setPlatformMarketDetailOpen(false);
    } else if (supplierDetailOpen) {
      void closeSupplierDetail();
    } else if (subscriptionWizardOpen && !subscriptionWizardBusy) {
      closeSubscriptionWizard();
    } else if (supplierAddOpen) {
      setSupplierAddOpen(false);
    } else if (toolLocator) {
      setToolLocator(null);
    } else if (accessGuideOpen) {
      setAccessGuideOpen(false);
    } else if (showAccessAdvanced) {
      setShowAccessAdvanced(false);
    }
  }, inlineOverlayOpen);

  const locatorCatalogEntry = toolLocator ? toolCatalogEntry(toolLocator.tool) : null;
  const localizeToolLinkLabel = (label: string) => {
    switch (label) {
      case "Official download":
        return t("toolCatalog.links.download");
      case "Official website":
        return t("toolCatalog.links.website");
      case "GitHub":
        return t("toolCatalog.links.github");
      case "Documentation":
      case "Models documentation":
        return t("toolCatalog.links.documentation");
      default:
        return label;
    }
  };
  const updateCheckedAt = updateState.checkedAt || appMeta.updateLastCheckedAt;
  const aboutEndpointSourceNote = endpointRegistrySourceNote(appMeta);
  const aboutModelCatalogSourceNote = modelCatalogSourceNote(appMeta);
  const aboutUpdateHeadline = updateState.status === "ready_waiting_idle"
    ? updateStatusLabel(updateState)
    : updateReady
    ? t("about.downloaded", { version: updateState.version })
    : updateState.status === "idle"
      ? updateCheckedAt ? t("about.latest") : t("about.notChecked")
      : updateStatusLabel(updateState);
  const aboutUpdateDetail = aboutUpdateHint(updateState, appMeta.updateLastCheckedAt);
  const showInstallUpdateAction = clientModePolicy.capabilities.releaseUpdates
    && (updateState.status === "ready" || updateState.status === "ready_waiting_idle" || updateState.status === "installing");
  const activeLanguage = currentAppLanguage();

  const resetLocalAppData = async () => {
    setResetLocalDataConfirmOpen(false);
    setResetLocalDataBusy(true);
    setResetLocalDataError("");
    try {
      await invoke("reset_local_app_data");
    } catch (error) {
      setResetLocalDataBusy(false);
      setResetLocalDataError(localizedError(error));
    }
  };

  return (
      <main>
        <aside>
          <button className={`sidebar-nav-start ${tab === "access" ? "active" : ""}`} onClick={() => setTab("access")}>
            <span className="nav-icon"><Plug size={18} /></span>
            <span>{t("nav.access")}</span>
          </button>
          <button className={tab === "supplier" ? "active" : ""} onClick={() => setTab("supplier")}>
            <span className="nav-icon"><CloudUpload size={18} /></span>
            <span>{t("nav.supplier")}</span>
          </button>
          <button
            className={`sidebar-about ${tab === "about" ? "active" : ""}`}
            type="button"
            onClick={() => setTab("about")}
            title={updateReady
              ? t("nav.updateReadyTitle", { version: brandVersion })
              : t("nav.aboutTitle", { version: brandVersion })}
          >
            <span className="nav-icon"><Info size={18} /></span>
            <span>{t("nav.about")}</span>
            {applicationDiagnostics.length > 0 && (
              <span
                className="endpoint-dot error"
                title={t("nav.diagnostics", { count: applicationDiagnostics.length })}
              />
            )}
          </button>
        </aside>

        <section>
          {tab === "access" ? (
            <>
              <AccessPageHeader
                running={status.running}
                issue={localEntryIssue?.message}
                settingsOpen={showAccessAdvanced}
                onOpenGuide={() => {
                  if (!prepareToolUse()) return;
                  setAccessGuideOpen(true);
                }}
                onOpenSettings={() => setShowAccessAdvanced(true)}
                onOpenMarketPrices={() => setMarketPricesContext({ initialView: "catalog" })}
                onOpenUsageLog={() => void openLocalSupplierCallLog()}
              />

              <div className="access-section-intro">
                <h2>{t("access.toolsTitle")}</h2>
              </div>
              <div className="quick-grid">
                <ToolDockMenuProvider>
                {visibleToolCards.map((card) => {
                  const configStatus = toolConfigStatuses[card.tool];
                  const hasConfiguration = toolHasManagedConfig(configStatus);
                  const configuredProtocol = toolProtocolId(configStatus?.details?.tool_protocol);
                  const protocolState = toolProtocolMenuState(
                    card.tool,
                    toolProtocolSelections[card.tool] ?? DEFAULT_TOOL_PROTOCOLS[card.tool],
                    hasConfiguration ? configuredProtocol : null,
                  );
                  const protocolChanged = protocolState.changed;
                  const modelSettingsChanged = card.tool === "claude"
                    ? hasConfiguration && !claudeModelSettingsEqual(claudeModelSettings, claudeModelDraft)
                    : card.tool === "claude-desktop" && desktopMappingChanged;
                  const configurationChanged = protocolChanged || modelSettingsChanged;
                  const configDetail = toolConfigDetailState(
                    configStatus,
                    toolConfigChecking,
                    configurationChanged,
                  );
                  const statusText = configDetail.status;
                  const statusTone = configDetail.tone;
                  const launching = Boolean(toolLaunching[card.tool]);
                  const operationLabel = toolOperationLabels[card.tool];
                  const operationProgress = toolOperationProgress[card.tool];
                  const actionLabel = t(toolConfigurationActionKey(configStatus));
                  const disabled = launching;
                  const codexDetails = card.tool === "codex" ? configStatus?.details : undefined;
                  const detailPanel = card.tool === "codex" ? (
                    <div className="tool-truth-panel">
                      <ToolConfigPathField
                        state={configDetail}
                        onCopy={(value) => copyValue("tool-config-path", t("labels.toolMenu.configPath"), value)}
                      />
                      {codexDetails?.external_launcher_warning && (
                        <div className="tool-truth-row tool-truth-warning">
                          <span title={t("access.toolDetail.conflict")}>{t("access.toolDetail.conflict")}</span>
                          <strong>{codexDetails.external_launcher_warning}</strong>
                        </div>
                      )}
                    </div>
                  ) : (
                    <ToolConfigDetailPanel
                      state={configDetail}
                      onCopy={(value) => copyValue("tool-config-path", t("labels.toolMenu.configPath"), value)}
                    />
                  );
                  return (
                    <QuickCard
                      key={card.tool}
                      id={card.tool}
                      title={card.title}
                      description={t(`toolCatalog.${card.tool}.description`, { defaultValue: card.description })}
                      icon={card.icon}
                      customIcon={card.customIcon}
                      badge={"badge" in card ? card.badge : undefined}
                      fallback={card.fallback}
                      tone={card.tone}
                      configured={hasConfiguration}
                      statusText={operationLabel || statusText}
                      statusTone={launching ? "pending" : statusTone}
                      actionLabel={actionLabel}
                      disabled={disabled}
                      busy={launching}
                      progress={launching ? toolConfigVisualProgressRatio(operationProgress) : undefined}
                      onAction={() => {
                        if (!prepareToolUse()) return;
                        void useTool(card.tool, card.title, configurationChanged);
                      }}
                      onConfigure={() => {
                        if (!prepareToolUse()) return;
                        void applyToolConfig(card.tool, card.title);
                      }}
                      onRemoveConfig={() => removeToolConfig(card.tool, card.title)}
                      onLocate={() => openToolLocator(card.tool, card.title)}
                      onHide={() => hideToolCard(card.tool)}
                      panels={[
                        {
                          id: "tool-info",
                          label: t("access.toolDetail.more"),
                          content: (
                            <div className="tool-dock-combined-panel">
                              <div className="tool-dock-combined-section">
                                <div className="tool-dock-protocol-field">
                                  <strong title={protocolState.perModel ? t("labels.toolMenu.perModelProtocol") : t("access.toolDetail.protocol")}>
                                    {protocolState.perModel ? t("labels.toolMenu.fallbackProtocol") : t("access.toolDetail.protocol")}
                                  </strong>
                                  <ToolProtocolPanel
                                    title={card.title}
                                    state={protocolState}
                                    configuredProtocol={configuredProtocol}
                                    disabled={disabled}
                                    onSelect={(protocol) => changeToolProtocolSelection(card.tool, protocol)}
                                  />
                                </div>
                              </div>
                              <div className="tool-dock-combined-section">
                                {detailPanel}
                                {card.tool === "vscode" && (
                                  <VsCodeExtensionLinkage
                                    checking={toolConfigChecking}
                                    vscodeConfigured={configStatus?.already_configured}
                                    claudeConfigured={toolConfigStatuses.claude?.already_configured}
                                    codexConfigured={toolConfigStatuses.codex?.already_configured}
                                    onRefresh={refreshVsCodeExtensionConfigStatuses}
                                  />
                                )}
                              </div>
                              {(card.tool === "claude" || card.tool === "claude-desktop") && (
                                <div className="tool-dock-combined-section">
                                  <ClaudeModelSettingsPanel
                                    desktop={card.tool === "claude-desktop"}
                                    mappingNeedsRepair={card.tool === "claude-desktop" && configStatus?.details?.tool_model_mapping_needs_repair === "true"}
                                    onWatchModels={watchModelCompatibilityPolicy}
                                    settings={card.tool === "claude" ? claudeModelDraft : desktopMappingDraft ?? savedDesktopMapping}
                                    models={claudeModelOptions}
                                    modelStatus={claudeModelListStatus(modelCompatibilityPolicy, signedIn || account.status.state === "refreshing", account.statusReady)}
                                    changed={modelSettingsChanged}
                                    disabled={disabled || ((card.tool === "claude" || card.tool === "claude-desktop") && !configStatus)}
                                    onChange={card.tool === "claude" ? changeClaudeModelSettings : changeDesktopMapping}
                                  />
                                </div>
                              )}
                            </div>
                          ),
                        },
                      ]}
                    />
                  );
                })}
                <HiddenToolMenu
                  cards={hiddenToolCards}
                  onShow={showToolCard}
                  onResetOrder={resetToolOrder}
                />
                </ToolDockMenuProvider>
              </div>
              <p className="access-tools-hint">
                <span className="access-tools-hint-copy">{t("access.toolsIntro")}</span>
                <span className="access-tools-batch-actions page-intro-links" aria-label={t("access.batchActionsLabel")}>
                  <button
                    type="button"
                    className="inline-text-link access-tools-action"
                    disabled={toolBatchBusy}
                    onClick={() => void configureLocatedTools()}
                  >
                    {t("access.batchConfigure")}
                  </button>
                  <span className="access-tools-action-separator" aria-hidden="true">·</span>
                  <button
                    type="button"
                    className="inline-text-link access-tools-action"
                    disabled={toolBatchBusy}
                    onClick={() => void removeConfiguredTools()}
                  >
                    {t("access.batchRemove")}
                  </button>
                </span>
                {toolBatchOperation && (
                  <span className="access-tools-batch-progress" role="status" aria-live="polite">
                    {t("access.batchProgress", {
                      current: toolBatchOperation.current,
                      total: toolBatchOperation.total,
                      tool: toolBatchOperation.currentTool,
                    })}
                  </span>
                )}
              </p>
              {showAccessAdvanced && (
                <DialogBackdrop aria-labelledby="access-settings-title" variant="drawer">
                <DialogPanel className="detail-drawer access-settings-drawer" id="access-settings-panel" header={
                  <div className="drawer-header">
                    <h2 id="access-settings-title">{t("access.settingsTitle")}</h2>
                    <ModalCloseButton onClick={() => setShowAccessAdvanced(false)} />
                  </div>
                }>
                  {configLoadState !== "ready" ? (
                    <div className="drawer-section" role="status">
                      {configLoadState === "loading" ? t("common.loading") : (
                        <div className="control-strip">
                          {t("diagnostics.configLoadFailed")}
                          <button type="button" className="quiet" onClick={() => void retryConfigLoad()}>{t("common.retry")}</button>
                        </div>
                      )}
                    </div>
                  ) : <>
                  <div className="drawer-section advanced-local-section">
                    <div className="control-strip">
                      <div className="advanced-section-copy">
                        <div className="access-settings-connection-heading">
                          <h2>{t("access.localConnection")}</h2>
                          <span className={`access-api-status ${status.running ? "running" : "stopped"}`}>
                            <span className="local-entry-state-dot" aria-hidden="true" />
                            {localEntryStatusReady ? t(status.running ? "access.running" : "access.notRunning") : t("common.loading")}
                          </span>
                        </div>
                        <p>{t("access.localConnectionHint")}</p>
                      </div>
                      <div className="actions">
                        {clientModePolicy.capabilities.debugConsole
                          && clientModePolicy.presentation.showDebugConsole && (
                          <button className="quiet" type="button" onClick={() => setDebugConsoleOpen(true)}>
                            <Terminal size={16} />{t("access.debugConsole")}
                          </button>
                        )}
                        {localEntryStatusReady && (status.running ? (
                          <>
                            {hasChanges && (
                              <>
                                <button className="primary" onClick={restart} disabled={configActionBusy}><RotateCw size={16} />{t("access.saveAndRestart")}</button>
                                <button className="quiet" onClick={cancelChanges} disabled={configActionBusy}><Undo2 size={16} />{t("common.cancel")}</button>
                              </>
                            )}
                            <button className="stop" onClick={stop} disabled={configActionBusy}><Square size={16} />{t("access.stopConnection")}</button>
                          </>
                        ) : (
                          <>
                            {hasChanges && (
                              <>
                                <button className="primary" onClick={save} disabled={configActionBusy}><Save size={16} />{t("common.save")}</button>
                                <button className="quiet" onClick={cancelChanges} disabled={configActionBusy}><Undo2 size={16} />{t("common.cancel")}</button>
                              </>
                            )}
                            <button className="start" onClick={start} disabled={configActionBusy}><Play size={16} />{t("access.startConnection")}</button>
                          </>
                        ))}
                      </div>
                    </div>
                    <div className="grid advanced-local-fields">
                      <label>
                        {t("access.listenAddress")}
                        <input value={config.listen} onChange={(e) => setConfig({ ...config, listen: e.target.value })} />
                      </label>
                      <div className="local-access-key-field">
                        <label htmlFor="local-access-key">{t("access.apiKey")}</label>
                        <div className="supplier-market-control-row">
                          <input id="local-access-key" value={config.api_key} onChange={(e) => setConfig({ ...config, api_key: e.target.value })} />
                          <button
                            type="button"
                            className="quiet access-field-action"
                            onClick={() => setConfig((current) => ({
                              ...current,
                              listen: emptyConfig.listen,
                              api_key: generateLocalApiKey(),
                              allow_lan_access: emptyConfig.allow_lan_access,
                            }))}
                            disabled={
                              config.listen === emptyConfig.listen
                              && config.api_key === emptyConfig.api_key
                              && config.allow_lan_access === emptyConfig.allow_lan_access
                            }
                            title={t("access.restoreDefaults")}
                          >
                            {t("common.reset")}
                          </button>
                        </div>
                      </div>
                    </div>
                  </div>
                  <div className="drawer-section advanced-routing-section">
                    <h2>{t("access.accessAndRouting")}</h2>
                    <div className="advanced-routing-options">
                      <InputPriceLimitSetting
                        valueUSD={config.max_input_price_usd_per_1m}
                        cnyPerUSD={cnyPerUSD}
                        disabled={configActionBusy || Boolean(routingPreferenceSaving.max_input_price_usd_per_1m)}
                        onSave={saveMaxInputPriceLimit}
                      />
                      <div className="model-equivalence-toggle advanced-strategy-toggle">
                        <div className="model-equivalence-check">
                          <input
                            type="checkbox"
                            checked={config.allow_model_substitution}
                            onChange={(event) => void saveRoutingPreference("allow_model_substitution", event.target.checked)}
                            disabled={configActionBusy || routingPreferenceSaving.allow_model_substitution}
                            aria-label={t("access.compatibleFallback")}
                          />
                          <span>
                            <span className="model-equivalence-heading">
                              <strong>{t("access.compatibleFallback")}</strong>
                              <button
                                type="button"
                                className="inline-text-link model-alias-preview-button"
                                onClick={() => setModelAliasPreviewOpen(true)}
                              >
                                {t("access.customizeModels")}
                              </button>
                            </span>
                            <small>{t("access.compatibleFallbackHint")}</small>
                          </span>
                        </div>
                      </div>
                      <ToolModelInjectionSettings
                        settings={config.tool_model_injection ?? DEFAULT_TOOL_MODEL_INJECTION}
                        open={toolModelInjectionEditorOpen}
                        onOpenChange={setToolModelInjectionEditorOpen}
                        onSave={saveToolModelInjectionSettings}
                      />
                      <div className="model-equivalence-toggle advanced-strategy-toggle">
                        <div className="model-equivalence-check">
                          <input
                            type="checkbox"
                            checked={config.protect_outgoing_secrets}
                            onChange={(event) => void saveRoutingPreference("protect_outgoing_secrets", event.target.checked)}
                            disabled={configActionBusy || routingPreferenceSaving.protect_outgoing_secrets}
                            aria-label={t("access.dataRedaction")}
                            aria-describedby="data-redaction-hint"
                          />
                          <span>
                            <strong>{t("access.dataRedaction")}</strong>
                            <small id="data-redaction-hint">{t("access.dataRedactionHint")}</small>
                          </span>
                        </div>
                      </div>
                    </div>
                  </div>
                  <div className="drawer-section">
                    <h2>{t("access.builtinSkills")}</h2>
                    <p className="section-hint">{t("access.builtinSkillsHint")}</p>
                    <div className="advanced-routing-options">
                      {(["search", "media", "session"] as const).map((skill) => {
                        const media = skill === "media";
                        const setting = `configure_${media ? "image" : skill}_skill` as const;
                        return <BuiltinSkillSetting key={skill} skill={skill}
                          inputRef={media ? mediaSkillSettingRef : undefined}
                          checked={config[setting]} disabled={configActionBusy || routingPreferenceSaving[setting]}
                          onChange={(checked) => saveRoutingPreference(setting, checked)}
                          onOpenTools={() => setSkillEditor(skill)}
                          copiedField={copiedField} onCopy={copyValue} />;
                      })}
                    </div>
                  </div>
                  </>}
                </DialogPanel>
                </DialogBackdrop>
              )}

              {showAccessAdvanced && skillEditor && (
                <React.Suspense fallback={null}><SkillToolsDialog skill={skillEditor}
                  selected={config[`${skillEditor}_skill_tools`]}
                  onSave={(tools) => saveSkillTools(skillEditor, tools)} onClose={() => setSkillEditor(null)} /></React.Suspense>
              )}
              {accessGuideOpen && (
                <React.Suspense fallback={null}><ConnectionGuideModal
                  rootUrl={localApiRoot}
                  apiKey={config.api_key}
                  openaiBaseUrl={localBaseUrl}
                  openaiChatUrl={localOpenAiChatUrl}
                  anthropicBaseUrl={localAnthropicBaseUrl}
                  geminiBaseUrl={localGeminiBaseUrl}
                  availableModels={connectionGuideModels}
                  modelStatus={modelCompatibilityPolicy.status}
                  copiedField={copiedField}
                  onCopy={(field, label, value) => void copyValue(field, label, value)}
                  onRefreshModels={refreshModelCompatibilityPolicy}
                  onOpenRoot={(url) => void openExternalUrl(url)}
                  onOpenMediaSkillSettings={() => {
                    setAccessGuideOpen(false);
                    setShowAccessAdvanced(true);
                    setFocusMediaSkill(true);
                  }}
                  onCopyImageCommand={async () => {
                    try {
                      const invocation = await invoke<string>("image_command_usage");
                      await copyValue("guide-image-command", t("access.guide.copyImageCommand"),
                        t("access.guide.imageCommand", { invocation, interpolation: { escapeValue: false } }));
                    } catch (error) {
                      showToast(localizedError(error), "error");
                    }
                  }}
                  onClose={() => setAccessGuideOpen(false)}
                /></React.Suspense>
              )}

              {modelAliasPreviewOpen && (
                <React.Suspense fallback={null}><ModelCompatibilityEditor
                  enabled={config.allow_model_substitution}
                  policy={modelCompatibilityPolicy}
                  draft={modelCompatibilityDraft}
                  setDraft={setModelCompatibilityDraft}
                  saving={modelCompatibilitySaving}
                  onClose={() => setModelAliasPreviewOpen(false)}
                  onRefresh={refreshModelCompatibilityPolicy}
                  onSave={saveModelCompatibilityPolicy}
                  onReset={resetModelCompatibilityPolicy}
                /></React.Suspense>
              )}

              {toolLocator && (
                <DialogBackdrop aria-labelledby="tool-locator-title">
                  <DialogPanel className="modal-panel tool-locator-modal" header={
                    <div className="section-title-row">
                      <div>
                        <h2 id="tool-locator-title">{t("access.locator.title", { tool: toolLocator.title })}</h2>
                        <p className="section-hint">{t("access.locator.hint")}</p>
                      </div>
                      <ModalCloseButton onClick={() => setToolLocator(null)} />
                    </div>
                  }>
                    <div className="actions secondary-actions compact-actions">
                      <button
                        type="button"
                        onClick={() => openToolLocator(
                          toolLocator.tool,
                          toolLocator.title,
                          toolLocator.continueWithLaunch,
                        )}
                        disabled={toolLocator.loading}
                      >
                        <RefreshCw className={toolLocator.loading ? "spin-icon" : undefined} size={16} />{t("access.locator.searchAgain")}
                      </button>
                      <button
                        type="button"
                        onClick={() => chooseToolProgram(
                          toolLocator.tool,
                          toolLocator.title,
                          toolLocator.continueWithLaunch,
                        )}
                        disabled={toolLocator.loading}
                      >
                        <FolderOpen size={16} />{t("access.locator.chooseManually")}
                      </button>
                    </div>
                    {locatorCatalogEntry && (
                      <div className="tool-locator-downloads">
                        <div className="tool-locator-source-row">
                          <span>{t("access.locator.officialHint")}</span>
                          <div className="tool-locator-source-actions">
                            {locatorCatalogEntry.officialLinks.map((link) => (
                              <button
                                type="button"
                                className="quiet"
                                key={link.url}
                                onClick={() => void openExternalUrl(link.url)}
                              >
                                <ExternalLink size={15} />
                                {localizeToolLinkLabel(link.label)}
                              </button>
                            ))}
                          </div>
                        </div>
                        {Boolean(locatorCatalogEntry.fallbackLinks?.length) && (
                          <div className="tool-locator-source-row tool-locator-fallback">
                            <div className="tool-locator-source-copy">
                              <strong>{t("access.locator.fallbackTitle")}</strong>
                              <span id="tool-locator-fallback-hint">{t("access.locator.fallbackHint")}</span>
                            </div>
                            <div className="tool-locator-source-actions">
                              {locatorCatalogEntry.fallbackLinks?.map((link) => (
                                <button
                                  type="button"
                                  className="quiet"
                                  key={link.url}
                                  title={link.url}
                                  aria-describedby="tool-locator-fallback-hint"
                                  onClick={() => void openExternalUrl(link.url)}
                                >
                                  <ExternalLink size={15} />{link.label}
                                </button>
                              ))}
                            </div>
                          </div>
                        )}
                      </div>
                    )}
                    {toolLocator.error && <div className="test-result error">{toolLocator.error}</div>}
                    {toolLocator.loading ? (
                      <p className="section-hint">{t("access.locator.searching")}</p>
                    ) : (
                      (() => {
                        const candidates = toolLocator.result?.candidates ?? [];
                        const availableCandidates = candidates.filter((candidate) => candidate.exists || candidate.selected);
                        const missingCandidates = candidates.filter((candidate) => !candidate.exists && !candidate.selected);
                        const visibleCandidates = showMissingToolCandidates
                          ? [...availableCandidates, ...missingCandidates]
                          : availableCandidates;
                        const sortedCandidates = [...visibleCandidates].sort(compareToolProgramCandidates);
                        return (
                          <div className="program-candidate-list">
                            {sortedCandidates.length ? (
                              sortedCandidates.map((candidate) => {
                                const launchable = isToolProgramCandidateLaunchable(candidate);
                                const hermesInstaller = toolLocator.tool === "hermes"
                                  && /hermes[-_ ]?setup|installer|安装器/i.test(`${candidate.label} ${candidate.path}`);
                                const status = candidate.selected && launchable
                                  ? t("access.locator.launchable")
                                  : candidate.exists
                                    ? launchable ? t("access.locator.available") : t("access.locator.unavailable")
                                    : t("access.locator.missing");
                                const title = candidate.selected
                                  ? t("access.locator.current")
                                  : hermesInstaller
                                    ? t("access.locator.hermesInstaller")
                                    : /自动发现|auto[-_ ]?detect/i.test(candidate.label)
                                      ? t("access.locator.autoDetected")
                                      : candidate.label;
                                const kindKey = candidate.kind === "windows_exe"
                                  ? "windowsExecutable"
                                  : candidate.kind === "windows_appx"
                                    ? "windowsApp"
                                    : candidate.kind === "mac_app"
                                      ? "macApplication"
                                      : candidate.kind === "command"
                                        ? "command"
                                        : "path";
                                const reason = !candidate.exists
                                  ? t("access.locator.reasons.missing")
                                  : hermesInstaller
                                    ? t("access.locator.reasons.installer")
                                    : launchable
                                      ? t("access.locator.reasons.launchable")
                                      : t("access.locator.reasons.unavailable");
                                return (
                                  <div
                                    className={`program-candidate ${candidate.selected ? "selected" : ""} ${candidate.exists ? "" : "missing"} ${launchable ? "" : "blocked"} ${candidate.recommended ? "recommended" : ""}`}
                                    key={`${candidate.kind}:${candidate.path}`}
                                  >
                                    <div>
                                      <div className="program-candidate-title">
                                        <strong>{title}</strong>
                                        {candidate.edition && <small>{t(`access.locator.editions.${candidate.edition}`)}</small>}
                                        {candidate.recommended && <small className="recommended-badge">{t("access.locator.recommended")}</small>}
                                        <small>{status}</small>
                                      </div>
                                      <span>{candidate.path}</span>
                                      <small>{t(`access.locator.kinds.${kindKey}`)} · {reason}</small>
                                    </div>
                                    <button
                                      type="button"
                                      className={launchable && !candidate.selected ? "primary" : "quiet"}
                                      disabled={!launchable || candidate.selected}
                                      onClick={() => saveToolProgram(
                                        toolLocator.tool,
                                        toolLocator.title,
                                        candidate.path,
                                        toolLocator.continueWithLaunch,
                                      )}
                                    >
                                      {candidate.selected ? t("access.locator.selected") : launchable ? t("access.locator.use") : t("access.locator.unavailable")}
                                    </button>
                                  </div>
                                );
                              })
                            ) : (
                              <div className="empty-state compact">
                                <strong>{t("access.locator.noneTitle")}</strong>
                                <span>{t("access.locator.noneHint")}</span>
                              </div>
                            )}
                            {missingCandidates.length > 0 && (
                              <button
                                type="button"
                                className="quiet program-toggle-missing"
                                onClick={() => setShowMissingToolCandidates((value) => !value)}
                              >
                                {showMissingToolCandidates
                                  ? t("access.locator.hideMissing")
                                  : t("access.locator.showMissing", { count: missingCandidates.length })}
                              </button>
                            )}
                          </div>
                        );
                      })()
                    )}
                  </DialogPanel>
                </DialogBackdrop>
              )}
            </>
          ) : tab === "supplier" ? (
            <>
              <header>
                <div>
                  <h1>{t("supplier.title")}</h1>
                  <p>
                    {t("supplier.subtitle")}{" "}
                    <span className="page-intro-links">
                      <button
                        className="inline-text-link"
                        type="button"
                        onClick={() => setMarketPricesContext({ initialView: "catalog" })}
                      >
                        {t("market.action")}
                      </button>
                      <span aria-hidden="true">·</span>
                      <button
                        className="inline-text-link"
                        type="button"
                        onClick={() => void openLocalSupplierCallLog()}
                      >
                        {t("supplier.supplyLog")}
                      </button>
                    </span>
                  </p>
                </div>
              </header>

              <div className="supplier-list-panel">
                <div className="section-title-row supplier-list-title">
                  <div className="supplier-title-stack">
                    <div className="supplier-title-line">
                      <h2>{t("supplier.channels")}</h2>
                      <div className="supplier-command-metrics" aria-label={t("supplier.statusAria")}>
                        <span className="supplier-command-metric"><b>{supplierLocalReadyCount}</b> {t("supplier.localAvailableLabel")}</span>

                        <span className="supplier-command-metric"><b>{supplierTotalCount}</b> {t("supplier.totalLabel")}</span>
                        <span className="supplier-command-metric supplier-command-metric-lan-share">
                          <a
                            href="#lan-sharing"
                            className={`lan-share-model-page-entry${config.allow_lan_access ? " enabled" : ""}`}
                            aria-label={`${t("lanShare.title")} · ${config.allow_lan_access ? t("lanShare.enabled") : t("lanShare.disabled")}`}
                            title={t("lanShare.settingsHint")}
                            onClick={(event) => {
                              event.preventDefault();
                              setLanSharingOpen(true);
                            }}
                          >
                            <i className="lan-share-model-page-entry-icon" aria-hidden="true">
                              <Network size={14} />
                              {config.allow_lan_access ? (
                                <i className="lan-share-model-page-entry-dot" />
                              ) : null}
                            </i>
                            {t("lanShare.title")}
                          </a>
                        </span>
                      </div>
                    </div>
                  </div>
                  <div className="actions">
                    <button className="quiet" onClick={() => setSupplierAddOpen(true)}>
                      <Plus size={16} />{t("supplier.addChannel")}
                    </button>
                  </div>
                </div>
                {supplierStartupIssue && <DiagnosticNotice issue={supplierStartupIssue} />}
                {(() => {
                  const platformMarketEnabled = config.platform_supply_enabled !== false;
                  const platformMarketEndpointState = account.status.endpoint_state;
                  const platformMarketStatusLabel = !platformMarketEnabled
                    ? t("supplier.platformMarket.statusDisabled")
                    : platformMarketEndpointState === "offline"
                      ? t("supplier.platformMarket.statusOffline")
                      : platformMarketEndpointState === "checking"
                        ? t("supplier.platformMarket.statusChecking")
                        : t("supplier.platformMarket.statusEnabled");
                  const platformMarketStatusTone = routingPreferenceSaving.platform_supply_enabled
                    ? "pending"
                    : !platformMarketEnabled
                      ? "muted"
                      : platformMarketEndpointState === "offline"
                        ? "muted"
                        : platformMarketEndpointState === "checking"
                          ? "pending"
                          : "good";
                  const priorityTableModel = buildModelMarketPriorityItems({
                    visibleLocal: displayChannels,
                    includePlatformMarket: signedIn,
                    platformEnabled: platformMarketEnabled,
                    persistedPlatformPriority: config.platform_priority,
                    preferLocalSupply: Boolean(config.prefer_local_supply),
                    pendingPlatformPriority,
                  });
                  return <>
                    <ChannelPriorityTable
                      channels={priorityTableModel.displayItems}
                      disabled={priorityReorderDisabled}
                      selectedId={platformMarketDetailOpen ? PLATFORM_MARKET_PRIORITY_ID : (supplierDetailOpen ? selectedChannelRowId : "")}
                      name={(row) => (row.isPlatformMarket ? t("supplier.platformMarket.title") : channelDisplayName(row))}
                      onOpen={(id) => {
                        if (id === PLATFORM_MARKET_PRIORITY_ID) {
                          setPlatformMarketDetailOpen(true);
                          return;
                        }
                        setPlatformMarketDetailOpen(false);
                        void openSupplierChannel(id);
                      }}
                      onSave={(dropPatch) => {
                        const normalizedPatch = finalizePrioritySavePatch(
                          priorityTableModel.displayItems,
                          channels,
                          config.platform_priority,
                          dropPatch,
                          signedIn,
                          pendingPriorities,
                        );
                        if (Object.keys(normalizedPatch).length > 0) {
                          void saveLocalChannelPriorities(normalizedPatch);
                        }
                      }}
                      empty={t("supplier.noChannels")}
                      header={<>
                        <span className="priority">{t("supplier.localPriority")}</span>
                        <span>{t("supplier.channel")}</span>
                        <span>{t("supplier.status")}</span>
                        <span>{t("supplier.model")}</span>
                        <span className="latency">{t("supplier.latency")}</span>
                        <span className="active-requests">{t("supplier.activeRequests")}</span>
                        <span />
                      </>}
                    >
                      {(row, priorityHandle) => {
                        if (row.isPlatformMarket) {
                          const marketTitle = t("supplier.platformMarket.title");
                          return (
                            <>
                              {priorityHandle}
                              <div className="channel-identity">
                                <div className="brand-badge brand-badge-const-market" aria-hidden="true">
                                  <img src={constLogoUrl} alt="" />
                                </div>
                                <div className="channel-main">
                                  <strong>{marketTitle}</strong>
                                  <small>{t("supplier.platformMarket.subtitle")}</small>
                                </div>
                              </div>
                              <div className="channel-stat online">
                                <small>{t("supplier.status")}</small>
                                <span className={`channel-value-chip ${platformMarketStatusTone}`}>
                                  <i className="channel-state" aria-hidden="true" />{platformMarketStatusLabel}
                                </span>
                              </div>
                              <div className="channel-stat models">
                                <small>{t("supplier.model")}</small>
                                <span>-</span>
                              </div>
                              <div className="channel-stat latency">
                                <small>{t("supplier.latency")}</small>
                                <span>-</span>
                              </div>
                              <div className="channel-stat active-requests">
                                <small>{t("supplier.activeRequests")}</small>
                                <span>-</span>
                              </div>
                              <button
                                type="button"
                                className="supplier-channel-expand"
                                aria-label={`${t("common.open")} ${marketTitle}`}
                                title={`${t("common.open")} ${marketTitle}`}
                                onClick={(event) => {
                                  event.stopPropagation();
                                  setPlatformMarketDetailOpen(true);
                                }}
                              >
                                <ChevronRight size={18} />
                              </button>
                            </>
                          );
                        }
                        const channel = row;
                        const health = supplierStatus.channels?.find((item) => item.channel_id === channel.id);
                        const routeStatus = channelIsPlatformPooled(channel) ? supplierRouteStatusForChannel(supplierStatus, channel.id) : undefined;
                        const routeDetail = supplierRouteStatusDetail(routeStatus);
                        const stateTone = channelStateTone(channel, health, supplierStatus, supplierStartingChannelId, pendingSupplierChannelIds);
                        const statusLabel = channelStatusLabel(channel, health, supplierStatus, supplierStartingChannelId, pendingSupplierChannelIds);
                        const channelIssue = supplierChannelDiagnostic(channel, supplierStatus, pendingSupplierChannelIds);
                        const statusTooltip = [statusLabel, channelIssue?.message, routeDetail]
                          .filter(Boolean).join(t("supplierRoute.detailSeparator"));
                        const routeAcceptedModelCount = routeStatus?.accepted_models?.length ?? 0;
                        const totalModelCount = supplierChannelModelCount(channel, health, routeStatus);
                        const onlineModelCount = routeStatus?.accepted_models
                          ? routeAcceptedModelCount
                          : statusLabel === t("labels.channel.platformOnline")
                            ? totalModelCount
                            : 0;
                        const modelCountLabel = totalModelCount > 0 ? `${onlineModelCount}/${totalModelCount}` : "-";
                        const metrics = supplierChannelMetrics(supplierStatus, channel.id);
                        const driver = sourceDriverById(channel.source_driver);
                        const displayName = sourceDriverDisplayName(driver, channel.name, channel.id);
                        return (
                          <>
                            {priorityHandle}
                            <div className="channel-identity">
                              <BrandBadge {...sourceDriverCardPresentation(driver)} />
                              <div className="channel-main">
                                <strong>{displayName}</strong>
                                <small>{channelKindLabel(channel.kind)} · {modelDisplayName(channel.upstream_model || channel.public_model) || t("supplier.notSelected")}</small>
                              </div>
                            </div>
                            <div className="channel-stat online">
                              <small>{t("supplier.status")}</small>
                              <span className={`channel-value-chip ${stateTone}`} title={statusTooltip}>
                                <i className="channel-state" aria-hidden="true" />{statusLabel}
                              </span>
                            </div>
                            <div className="channel-stat models">
                              <small>{t("supplier.model")}</small>
                              <span title={totalModelCount > 0 ? t("supplier.poolModelCount", { online: onlineModelCount, total: totalModelCount }) : undefined}>{modelCountLabel}</span>
                            </div>
                            <div className="channel-stat latency">
                              <small>{t("supplier.latency")}</small>
                              <span title={supplierLatencyTitle(metrics)}>{supplierLatencyLabel(metrics)}</span>
                            </div>
                            <div className="channel-stat active-requests">
                              <small>{t("supplier.activeRequests")}</small>
                              <span>{supplierActiveRequestsLabel(metrics)}</span>
                            </div>
                            <button
                              type="button"
                              className="supplier-channel-expand"
                              aria-label={`${t("common.open")} ${displayName}`}
                              title={`${t("common.open")} ${displayName}`}
                              onClick={(event) => {
                                event.stopPropagation();
                                setPlatformMarketDetailOpen(false);
                                void openSupplierChannel(channel.id);
                              }}
                            >
                              <ChevronRight size={18} />
                            </button>
                          </>
                        );
                      }}
                    </ChannelPriorityTable>
                    {signedIn && displayChannels.length === 0 && (
                      <p className="supplier-market-empty-local-hint">{t("supplier.noChannels")}</p>
                    )}
                    {platformMarketDetailOpen && signedIn && (
                      <DialogBackdrop aria-labelledby="platform-market-detail-title" variant="drawer">
                        <DialogPanel className="detail-drawer" header={
                          <div className="drawer-header">
                            <div>
                              <h2 id="platform-market-detail-title">{t("supplier.platformMarket.title")}</h2>
                              <p>
                                {t("supplier.platformMarket.subtitle")} · {platformMarketStatusLabel}
                              </p>
                            </div>
                            <ModalCloseButton onClick={() => setPlatformMarketDetailOpen(false)} />
                          </div>
                        }>

                          <div className="drawer-summary drawer-summary-two-col">
                            <div>
                              <span>{t("supplier.status")}</span>
                              <strong>{platformMarketStatusLabel}</strong>
                            </div>
                            <div>
                              <span>{t("supplier.platformMarket.priorityLabel")}</span>
                              <strong>{priorityTableModel.platformPriority ?? "-"}</strong>
                            </div>
                          </div>

                          <div className="drawer-section">
                            <div className="section-title-row compact">
                              <div>
                                <h2>{t("supplier.platformMarket.sectionTitle")}</h2>
                                <p className="section-hint">{t("supplier.platformMarket.sectionHint")}</p>
                              </div>
                              <div className="actions channel-actions">
                                <button
                                  type="button"
                                  className="quiet"
                                  onClick={() => {
                                    setPlatformMarketDetailOpen(false);
                                    setMarketPricesContext({ initialView: "catalog" });
                                  }}
                                >
                                  {t("supplier.platformMarket.viewModelsAction")}
                                </button>
                                <button
                                  type="button"
                                  className={platformMarketEnabled ? "stop" : "start"}
                                  disabled={configActionBusy || Boolean(routingPreferenceSaving.platform_supply_enabled)}
                                  onClick={() => void saveRoutingPreference("platform_supply_enabled", !platformMarketEnabled)}
                                >
                                  {routingPreferenceSaving.platform_supply_enabled
                                    ? <LoaderCircle className="spin-icon" size={16} />
                                    : platformMarketEnabled ? <Square size={16} /> : <Play size={16} />}
                                  {platformMarketEnabled
                                    ? t("supplier.platformMarket.disableAction")
                                    : t("supplier.platformMarket.enableAction")}
                                </button>
                              </div>
                            </div>
                            <div className="platform-market-detail-notes">
                              <p>{t("supplier.platformMarket.disableNote")}</p>
                              <p>{t("supplier.platformMarket.priorityNote")}</p>
                            </div>
                          </div>
                        </DialogPanel>
                      </DialogBackdrop>
                    )}
                  </>;
                })()}
                <p className="supplier-market-hint">{t("supplier.channelUsageHint")}</p>
              </div>

              {lanSharingOpen ? (
                <React.Suspense fallback={null}><LanSharingDrawer
                  enabled={Boolean(config.allow_lan_access)}
                  proxyRunning={status.running}
                  disabled={configActionBusy}
                  onToggle={changeLanAccess}
                  copyText={copyText}
                  askConfirm={askConfirm}
                  onClose={() => setLanSharingOpen(false)}
                /></React.Suspense>
              ) : null}

              {supplierAddOpen && (
                <DialogBackdrop aria-labelledby="supplier-add-title">
                  <div className="modal-panel supplier-add-modal">
                    <div className="section-title-row">
                      <div>
                        <h2 id="supplier-add-title">{t("supplier.newChannel")}</h2>
                        <p className="section-hint">{t("supplier.newChannelHint")}</p>
                      </div>
                      <ModalCloseButton onClick={() => setSupplierAddOpen(false)} />
                    </div>

                    <div
                      className="account-center-tabs supplier-add-tabs"
                      role="tablist"
                      aria-label={t("supplier.addChannelTabsAria")}
                    >
                      {(["official", "local", "lan"] as const).map((item) => (
                        <button
                          key={item}
                          id={`supplier-add-tab-${item}`}
                          type="button"
                          role="tab"
                          aria-controls={`supplier-add-panel-${item}`}
                          aria-selected={supplierAddTab === item}
                          className={supplierAddTab === item ? "active" : ""}
                          onClick={() => setSupplierAddTab(item)}
                        >
                          {t(`supplier.addChannelTabs.${item}`)}
                        </button>
                      ))}
                    </div>

                    <div
                      id={`supplier-add-panel-${supplierAddTab}`}
                      className="supplier-add-tab-panel"
                      role="tabpanel"
                      aria-labelledby={`supplier-add-tab-${supplierAddTab}`}
                    >
                      {supplierAddTab === "official" && (
                        <>
                          <div className="add-channel-group">
                            <div className="section-title-row compact">
                              <div>
                                <h2>{t("supplier.accountSubscriptions")}</h2>
                                <p className="section-hint">{t("supplier.subscriptionHint")}</p>
                              </div>
                            </div>
                            <div className="add-channel-list">
                              {subscriptionCards.map((driver) => {
                                const card = sourceDriverCardPresentation(driver);
                                return <SupplierChoiceCard
                                  key={driver.id}
                                  title={sourceDriverTitle(driver)}
                                  subtitle={sourceDriverDescription(driver)}
                                  {...card}
                                  actionLabel={sourceDriverActionLabel(driver)}
                                  onSelect={() => addSubscriptionPreset(driver)}
                                />;
                              })}
                            </div>
                          </div>
                          <div className="add-channel-group">
                            <div className="section-title-row compact">
                              <div>
                                <h2>{t("supplier.apiAccess")}</h2>
                                <p className="section-hint">{t("supplier.apiAccessHint")}</p>
                              </div>
                            </div>
                            <div className="add-channel-list add-channel-list-wide">
                              {apiAccessCards.map((driver) => {
                                const card = sourceDriverCardPresentation(driver);
                                return <SupplierChoiceCard
                                  key={driver.id}
                                  title={sourceDriverTitle(driver)}
                                  subtitle={sourceDriverDescription(driver)}
                                  {...card}
                                  actionLabel={sourceDriverActionLabel(driver)}
                                  onSelect={() => addPresetChannel(driver)}
                                />;
                              })}
                            </div>
                          </div>
                        </>
                      )}

                      {supplierAddTab === "local" && (
                        <div className="add-channel-group">
                          <div className="section-title-row compact">
                            <div>
                              <h2>{t("supplier.localAndCustom")}</h2>
                              <p className="section-hint">{t("supplier.localAndCustomHint")}</p>
                            </div>
                          </div>
                          <div className="add-channel-list add-channel-list-wide">
                            {customCards.map((driver) => {
                              const card = sourceDriverCardPresentation(driver);
                              return <SupplierChoiceCard
                                key={driver.id}
                                title={sourceDriverTitle(driver)}
                                subtitle={sourceDriverDescription(driver)}
                                {...card}
                                actionLabel={sourceDriverActionLabel(driver)}
                                onSelect={() => addPresetChannel(driver)}
                              />;
                            })}
                          </div>
                        </div>
                      )}

                      {supplierAddTab === "lan" && (
                        <div className="add-channel-group">
                          <div className="section-title-row compact">
                            <div>
                              <h2>{t("supplier.lanSharing")}</h2>
                              <p className="section-hint">{t("supplier.lanSharingHint")}</p>
                            </div>
                          </div>
                          <div className="add-channel-list">
                            {lanShareCards.map((driver) => {
                              const card = sourceDriverCardPresentation(driver);
                              return <SupplierChoiceCard
                                key={driver.id}
                                title={sourceDriverTitle(driver)}
                                subtitle={sourceDriverDescription(driver)}
                                {...card}
                                actionLabel={sourceDriverActionLabel(driver)}
                                onSelect={() => setLanShareWizardDriver(driver)}
                              />;
                            })}
                          </div>
                        </div>
                      )}
                    </div>
                  </div>
                </DialogBackdrop>
              )}

              {lanShareWizardDriver && (
                <React.Suspense fallback={null}><LanShareConnectionWizard
                  disabled={configActionBusy}
                  onClose={() => setLanShareWizardDriver(null)}
                  onImport={(connection) => {
                    const driver = lanShareWizardDriver;
                    setLanShareWizardDriver(null);
                    void addLanSharePresetChannel(driver, connection);
                  }}
                  onSkip={() => {
                    const driver = lanShareWizardDriver;
                    setLanShareWizardDriver(null);
                    void addLanSharePresetChannel(driver);
                  }}
                /></React.Suspense>
              )}

              {subscriptionWizardOpen && (
                <DialogBackdrop aria-labelledby="subscription-wizard-title">
                  <div className="subscription-wizard modal-panel">
                    <div className="section-title-row">
                      <div>
                        <h2 id="subscription-wizard-title">{subscriptionWizardTitle(subscriptionWizardProvider)}</h2>
                        <p className="section-hint">{t("supplier.oauthLocalHint")}</p>
                      </div>
                      <ModalCloseButton
                        onClick={closeSubscriptionWizard}
                        disabled={subscriptionWizardBusy}
                      />
                    </div>

                    {subscriptionWizardProvider === "antigravity" && <AntigravityCliSetup onOpenUrl={openExternalUrl} />}
                    {!["cursor", "opencode", "opendesign"].includes(subscriptionWizardProvider) && <div className="wizard-steps">
                      <div className={`wizard-step ${subscriptionOAuthSession ? "done" : "active"}`}>
                        <div className="wizard-step-index">1</div>
                        <div>
                          <strong>{t("supplier.oauthSteps.createTitle")}</strong>
                          <span>{t(subscriptionWizardProvider === "antigravity" ? "supplier.oauthSteps.agyCreateHint" : "supplier.oauthSteps.createHint")}</span>
                        </div>
                      </div>
                      <div className={`wizard-step ${subscriptionOAuthSession ? "active" : ""}`}>
                        <div className="wizard-step-index">2</div>
                        <div>
                          <strong>{t("supplier.oauthSteps.browserTitle")}</strong>
                          <span>{t(subscriptionWizardProvider === "antigravity" ? "supplier.oauthSteps.agyBrowserHint" : "supplier.oauthSteps.browserHint")}</span>
                        </div>
                      </div>
                      <div className={`wizard-step ${subscriptionCallbackInput.trim() ? "active" : ""}`}>
                        <div className="wizard-step-index">3</div>
                        <div>
                          <strong>{t(subscriptionWizardProvider === "antigravity" ? "supplier.oauthSteps.agyImportTitle" : "supplier.oauthSteps.importTitle")}</strong>
                          <span>{t(subscriptionWizardProvider === "antigravity" ? "supplier.oauthSteps.agyImportHint" : "supplier.oauthSteps.importHint")}</span>
                        </div>
                      </div>
                    </div>}
                    <div className="wizard-grid">
                      <label>
                        {t("supplier.accountType")}
                        <input
                          value={subscriptionProviderLabel(subscriptionWizardProvider)}
                          readOnly
                          aria-readonly="true"
                        />
                        <span className="field-hint">{t("supplier.accountTypeHint")}</span>
                      </label>
                      {subscriptionWizardProvider === "opendesign" ? <OpenDesignImport
                        useSystemProxy={subscriptionUseSystemProxy}
                        disabled={subscriptionWizardBusy}
                        onImported={(token) => { setSubscriptionTokenJson(token); void importSubscriptionJson(token); }}
                      /> : ["cursor", "opencode"].includes(subscriptionWizardProvider) ? <DeviceCodeAuthorization
                        useSystemProxy={subscriptionUseSystemProxy}
                        provider={subscriptionWizardProvider === "cursor" ? "cursor" : "opencode"}
                        disabled={subscriptionWizardBusy}
                        onStarting={() => setSubscriptionTokenJson("")}
                        onAuthorized={(token) => {
                          setSubscriptionTokenJson(token);
                          if (subscriptionWizardProvider === "opencode") {
                            void importSubscriptionJson(token);
                          }
                        }}
                        onOpenUrl={openExternalUrl}
                      /> : <div className="wizard-actions wizard-create-action">
                        <button className="primary" onClick={() => createSubscriptionOAuth()} disabled={subscriptionWizardBusy}>
                          <KeyRound size={16} />{subscriptionOAuthSession ? t("supplier.regenerateLink") : t("supplier.generateLink")}
                        </button>
                      </div>}

                      <div className="checkbox-field grid-wide">
                        <span className="model-equivalence-check">
                          <input type="checkbox"
                            aria-label={t("supplier.advanced.useSystemProxy")}
                            checked={subscriptionUseSystemProxy}
                            disabled={subscriptionWizardBusy}
                            aria-describedby="subscription-proxy-hint"
                            onChange={(event) => changeSubscriptionProxy(event.target.checked)} />
                          <span>{t("supplier.advanced.useSystemProxy")}</span>
                        </span>
                        <span id="subscription-proxy-hint" className="field-hint">{t("subscriptionImport.proxyHint")}</span>
                      </div>

                      {["cursor", "opencode", "opendesign"].includes(subscriptionWizardProvider) && subscriptionTokenJson && <div className="wizard-actions grid-wide">
                        <button className="primary" onClick={() => void importSubscriptionJson()} disabled={subscriptionWizardBusy} aria-busy={subscriptionWizardBusy}>
                          {subscriptionWizardBusy ? <LoaderCircle className="spin-icon" size={16} aria-hidden="true" /> : <Save size={16} />}
                          {t(subscriptionWizardBusy ? "supplier.checkingAndStarting" : "supplier.saveImportJson")}
                        </button>
                      </div>}

                      {subscriptionOAuthSession && (
                        <>
                          <div className="wizard-url-row grid-wide">
                            <label>
                              {t("supplier.authorizationLink")}
                              <input value={subscriptionOAuthSession.auth_url} readOnly />
                              <span className="field-hint">{subscriptionOAuthSession.callback_hint}</span>
                            </label>
                            <div className="wizard-url-actions">
                              <button className="quiet" onClick={() => openExternalUrl(subscriptionOAuthSession.auth_url)}>
                                <ExternalLink size={16} />{t("supplier.openAuthorization")}
                              </button>
                              <button className="quiet" onClick={() => copyText(subscriptionOAuthSession.auth_url, t("common.copied"))}>
                                <Copy size={16} />{t("common.copy")}
                              </button>
                            </div>
                          </div>
                          <label className="grid-wide">
                            {t(subscriptionWizardProvider === "antigravity" ? "supplier.oauthSteps.agyCode" : "supplier.callback")}
                            <input
                              value={subscriptionCallbackInput}
                              disabled={subscriptionWizardBusy}
                              onChange={(event) => setSubscriptionCallbackInput(event.target.value)}
                              placeholder={t(subscriptionWizardProvider === "antigravity" ? "supplier.oauthSteps.agyCode" : "supplier.callbackPlaceholder")}
                            />
                          </label>
                          <div className="wizard-actions grid-wide">
                            <button
                              className="quiet"
                              onClick={importSubscriptionOAuthFromClipboard}
                              disabled={subscriptionWizardBusy}
                            >
                              <ClipboardPaste size={16} />{t("supplier.clipboardImport")}
                            </button>
                            <button
                              className="start"
                              onClick={exchangeSubscriptionOAuth}
                              disabled={
                                subscriptionWizardBusy
                                || (!subscriptionImportCanRetry && !subscriptionCallbackInput.trim())
                              }
                            >
                              {subscriptionWizardBusy
                                ? <LoaderCircle className="spin-icon" size={16} />
                                : <Plug size={16} />}
                              {subscriptionWizardBusy
                                ? t("supplier.checkingAndStarting")
                                : subscriptionImportCanRetry ? t("supplier.retryImport") : t("supplier.completeImport")}
                            </button>
                          </div>
                        </>
                      )}

                      <div className="manual-import-toggle grid-wide">
                        <button className="quiet" onClick={() => setSubscriptionManualOpen((value) => !value)}>
                          {subscriptionManualOpen ? <EyeOff size={16} /> : <Eye size={16} />}
                          {subscriptionManualOpen ? t("supplier.manualImportHide") : t("supplier.manualImportShow")}
                        </button>
                      </div>

                      {subscriptionManualOpen && (
                        <>
                          <label className="grid-wide">
                            token JSON
                            <textarea
                              value={subscriptionTokenJson}
                              disabled={subscriptionWizardBusy}
                              onChange={(event) => setSubscriptionTokenJson(event.target.value)}
                              placeholder='{"access_token":"...","refresh_token":"...","email":"..."}'
                            />
                            <span className="field-hint">{t(subscriptionWizardProvider === "antigravity" ? "supplier.agySetup.jsonHint" : "supplier.manualImportHint")}</span>
                          </label>
                          <div className="wizard-actions grid-wide">
                            <button className="primary" onClick={() => void importSubscriptionJson()} disabled={subscriptionWizardBusy || !subscriptionTokenJson.trim()} aria-busy={subscriptionWizardBusy}>
                              {subscriptionWizardBusy ? <LoaderCircle className="spin-icon" size={16} aria-hidden="true" /> : <Save size={16} />}
                              {t(subscriptionWizardBusy ? "supplier.checkingAndStarting" : "supplier.saveImportJson")}
                            </button>
                          </div>
                        </>
                      )}
                      {subscriptionWizardProgress && (
                        <div
                          className={`wizard-operation-status ${subscriptionWizardProgress.tone}`}
                          role="status"
                        >
                          {subscriptionWizardProgress.message}
                        </div>
                      )}
                    </div>
                  </div>
                </DialogBackdrop>
              )}

              {supplierDetailOpen && (
                <DialogBackdrop aria-labelledby="supplier-detail-title" variant="drawer">
                  <DialogPanel className="detail-drawer" header={
                    <div className="drawer-header supplier-detail-header">
                      <div>
                        <h2 id="supplier-detail-title">{selectedChannelDisplayName}</h2>
                        <p>
                          {selectedChannel.source_driver === "lan_share"
                            ? t("lanShare.channelDescription")
                            : <>
                              {selectedChannelKindLabel} · {healthStatusLabel(selectedChannelHealth, selectedChannel, supplierStatus.running)}
                              {selectedChannelRouteLabel ? ` · ${selectedChannelRouteLabel}` : ""}
                            </>}
                        </p>
                      </div>
                      <ModalCloseButton onClick={() => void closeSupplierDetail()} />
                    </div>
                  }>

                    <div className="drawer-summary">
                      <div>
                        <span>{t("supplier.activeRequests")}</span>
                        <strong>
                          {supplierActiveRequestsLabel(selectedChannelMetrics)}
                        </strong>
                      </div>
                      <div>
                        <span>{t(selectedChannelTransport?.platform_registered ? "supplier.modelPool.countLabel" : "supplier.modelCount")}</span>
                        <strong>{selectedChannelTransport?.platform_registered
                          ? `${selectedModelPool.accepted.length} / ${selectedModelPool.total}`
                          : selectedModelPool.total}</strong>
                      </div>
                      <div>
                        <span>{t("supplier.protocolLatency")}</span>
                        <strong>{selectedChannelProtocolLatency.primary}</strong>
                        <small title={supplierLatencyTitle(selectedChannelMetrics)}>{selectedChannelProtocolLatency.secondary}</small>
                      </div>
                      <div>
                        <span>{t("supplier.credential")}</span>
                        <strong>{credentialStatusLabel(selectedChannelHealth?.credential_status, selectedChannel)}</strong>
                      </div>
                      <div>
                        <span>{t("supplier.quota")}</span>
                        <strong>{quotaStatusLabel(selectedChannelQuotaHealth?.quota_status, selectedChannel, selectedChannelQuotaHealth?.quota_windows)}</strong>
                        <small>{quotaDetailLabel(selectedChannelQuotaHealth, selectedChannel)}</small>
                      </div>
                      <div>
                        <span>{t("supplier.safety")}</span>
                        <strong>{safetyStatusLabel(selectedChannelHealth, selectedChannel)}</strong>
                        <small>{safetyDetailLabel(selectedChannelHealth, selectedChannel)}</small>
                      </div>
                    </div>

                    {selectedChannelIssue && <DiagnosticNotice issue={selectedChannelIssue} />}
                    <SupplierRouteNotice status={selectedChannelRouteStatus} />

                    {supplierPricingWarnings(selectedChannelRouteStatus).length > 0 && (
                      <div className="pricing-fallback-notice" role="status">
                        <strong>{t("supplier.partialBillingFallback")}</strong>
                        <span>{supplierPricingFallbackSummary(selectedChannelRouteStatus)}</span>
                      </div>
                    )}

                    {selectedChannel.source_driver !== "lan_share" ? (
                      <QuotaVisual
                        health={selectedChannelQuotaHealth}
                        channel={selectedChannel}
                        formatCountdown={formatUnixCountdown}
                      />
                    ) : null}

                    {selectedChannel.source_driver === "lan_share" ? (
                      <LanShareChannelQuota
                        channelId={selectedChannel.id}
                        enabled={selectedChannel.enabled}
                      />
                    ) : null}

                    <div className="drawer-section supplier-basic-section">
                      <div className="section-title-row compact">
                        <div>
                          <h2>{t("supplier.basicConfiguration")}</h2>
                          <p className="section-hint">{t("supplier.basicConfigurationHint")}</p>
                        </div>
                        <div className="actions channel-actions">
                          {selectedChannelHasChanges && (
                            <>
                              <button
                                className="primary"
                                disabled={selectedChannelBusy}
                                onClick={() => saveSupplierChanges(selectedChannel)}
                              >
                                {selectedChannelOperation === "saving"
                                  ? <LoaderCircle className="spin-icon" size={16} />
                                  : supplierChannelNeedsDetection(selectedChannel) ? <RotateCw size={16} /> : <Save size={16} />}
                                {selectedChannelOperation === "saving"
                                  ? t("common.saving")
                                  : supplierChannelNeedsDetection(selectedChannel) ? t("supplier.validateAndSave") : t("common.save")}
                              </button>
                              <button className="quiet" disabled={selectedChannelBusy} onClick={cancelChanges}>
                                <Undo2 size={16} />{t("common.cancel")}
                              </button>
                            </>
                          )}
                          <button
                            type="button"
                            className="quiet"
                            onClick={() => void refreshSupplierModels()}
                            disabled={selectedChannelHasChanges || selectedChannelBusy || !selectedChannelCanDetect}
                          >
                            <RefreshCw
                              className={selectedChannelOperation === "refreshing" ? "spin-icon" : undefined}
                              size={16}
                            />
                            {selectedChannelOperation === "refreshing" ? t("common.refreshing") : t("supplier.refreshChannel")}
                          </button>
                          {channelIsPlatformShareable(selectedChannel) && selectedChannelSwitchOn && (
                            <button type="button" className="quiet"
                              disabled={selectedChannelHasChanges || selectedChannelBusy}
                              onClick={() => void setMarketSharing(selectedChannel)}>
                              {t(selectedChannel.share_enabled ? "supplier.stopMarketSharing" : "supplier.shareToMarket")}
                            </button>
                          )}
                          <button
                            type="button"
                            className={selectedChannelSwitchOn ? "stop" : "start"}
                            title={selectedChannelHasChanges ? t("supplier.unsavedChanges") : ""}
                            disabled={
                              selectedChannelHasChanges
                              || selectedChannelBusy
                              || (!selectedChannelSwitchOn && !selectedChannelCanSupply)
                            }
                            onClick={() => void (selectedChannelSwitchOn
                              ? stopSelectedChannel(selectedChannel)
                              : startSupplier(selectedChannel))}
                          >
                            {selectedChannelOperation === "enabling" || selectedChannelOperation === "disabling"
                              ? <LoaderCircle className="spin-icon" size={16} />
                              : selectedChannelSwitchOn ? <Square size={16} /> : <Play size={16} />}
                            {selectedChannelOperation === "enabling"
                              ? t("supplier.enabling")
                              : selectedChannelOperation === "disabling"
                                ? t("supplier.stopping")
                                : selectedChannelSwitchOn
                                  ? t("supplier.disableChannel")
                                  : selectedChannel.source_driver === "lan_share"
                                    ? t("lanShare.enableChannel")
                                    : t("supplier.enableAndStart")}
                          </button>
                        </div>
                      </div>
                      <div className="supplier-lifecycle-status" role="status" aria-label={t("supplier.statusAria")}>
                        <span className={selectedChannelHasChanges ? "pending" : "muted"}>
                          {selectedChannelLifecycle.configLabel}
                        </span>
                        <span className={selectedChannelLifecycle.localTone}>
                          {selectedChannelLifecycle.localLabel}
                        </span>
                        {channelIsPlatformShareable(selectedChannel) ? (
                          <span className={selectedChannelLifecycle.platformTone}>
                            {selectedChannelLifecycle.platformLabel}
                          </span>
                        ) : null}
                      </div>
                      <div className="grid">
                        <label>
                          {t("supplier.channelName")}
                          <input
                            value={selectedChannelDisplayName}
                            onChange={(e) => updateSupplier({ name: e.target.value })}
                          />
                        </label>
                        <div className="supplier-source-field">
                          <div className="supplier-field-heading">
                            <label htmlFor="supplier-source-summary">
                              {selectedChannel.kind === "custom_endpoint"
                                ? t("supplier.sourceAndDefaultTarget")
                                : t("supplier.sourceAndProtocol")}
                            </label>
                            {selectedSourceDriver.homepageUrl && (
                              <button
                                type="button"
                                className="supplier-field-link"
                                title={t("supplier.sourceHelp", { source: sourceDriverTitle(selectedSourceDriver) })}
                                onClick={() => void openExternalUrl(selectedSourceDriver.homepageUrl!)}
                              >
                                <ExternalLink size={12} />
                                {t("supplier.projectHomepage")}
                              </button>
                            )}
                          </div>
                          <input
                            id="supplier-source-summary"
                            value={selectedSourceDriver.fixedConnection
                              ? `${sourceDriverTitle(selectedSourceDriver)} / ${selectedSourceDriver.supportedProtocols.length > 1
                                ? t("supplier.managedModelProtocol") : protocolLabel(selectedApiFormat)}`
                              : `${channelKindLabel(selectedChannel.kind)} / ${protocolLabel(selectedApiFormat)}`}
                            disabled
                            readOnly
                          />
                          <span className="field-hint">
                            {selectedSourceDriver.fixedConnection
                              ? t("supplier.fixedConnectionHint")
                              : selectedChannel.kind === "custom_endpoint"
                              ? t("supplier.sourceAndDefaultTargetHint")
                              : t("supplier.sourceAndProtocolHint")}
                          </span>
                        </div>
                        {selectedChannelFields.showBaseUrl && selectedChannel.kind !== "custom_endpoint" && (
                        <label>
                          {selectedChannel.source_driver === "lan_share" ? "Base URL" : t("supplier.upstreamBaseUrl")}
                          <input
                            value={selectedChannel.upstream_base_url}
                            readOnly={selectedChannelFields.baseUrlReadOnly}
                            onChange={(e) => updateSupplier({ upstream_base_url: e.target.value })}
                          />
                          {selectedChannelFields.baseUrlReadOnly && (
                            <span className="field-hint">{t("supplier.fixedBaseUrlHint")}</span>
                          )}
                        </label>
                        )}
                        {selectedChannelFields.showApiKey && (
                          <div className={`supplier-credential-field${selectedChannel.kind === "custom_endpoint" ? " shared grid-wide" : ""}`}>
                            <label>
                              {selectedChannel.source_driver === "lan_share" ? "API Key" : t("supplier.upstreamApiKey")}
                              <input
                                value={selectedChannel.upstream_api_key}
                                type={["muse_code", "copilot_subscription"].includes(selectedChannel.source_driver) ? "password" : "text"}
                                readOnly={["muse_code", "copilot_subscription"].includes(selectedChannel.source_driver)}
                                aria-describedby={selectedChannel.kind === "custom_endpoint" ? "supplier-shared-credential-hint" : undefined}
                                onChange={(e) => updateSupplier({ upstream_api_key: e.target.value })}
                              />
                              {selectedChannel.kind === "azure_openai" && (
                                <span className="field-hint">{t("supplier.azureAuthHint")}</span>
                              )}
                            </label>
                            {["muse_code", "copilot_subscription"].includes(selectedChannel.source_driver) && <DeviceCodeAuthorization
                              key={selectedChannel.id}
                              useSystemProxy={selectedChannel.use_system_proxy ?? false}
                              provider={selectedChannel.source_driver === "copilot_subscription" ? "copilot" : "muse_code"}
                              disabled={selectedChannelBusy || configActionBusy}
                              onAuthorized={(key) => updateSupplier({ upstream_api_key: key })}
                              onOpenUrl={(url) => void openExternalUrl(url)}
                            />}
                            {selectedChannel.kind === "custom_endpoint" && (
                              <span id="supplier-shared-credential-hint" className="field-hint supplier-credential-note">
                                {t("supplier.apiInterfaces.sharedCredentialHint")}
                              </span>
                            )}
                          </div>
                        )}
                        {selectedChannel.kind === "custom_endpoint" && (
                          <div className="grid-wide">
                            <SupplierSurfaceConfig
                              mode="custom-edit"
                              bindings={selectedSurfaceBindings}
                              rows={selectedSurfaceEditorRows}
                              defaultTarget={selectedChannel.default_target}
                              placeholderBaseUrl={selectedChannel.upstream_base_url}
                              onUpdateSurface={updateSupplierSurfaceBinding}
                              onToggleProtocol={toggleSupplierSurfaceProtocol}
                              onSelectDefaultTarget={selectCustomSupplierDefaultProtocol}
                            />
                          </div>
                        )}
                        <SupplierModelPoolSummary
                          details={selectedModelPool}
                          platformRegistered={selectedChannel.share_enabled && selectedChannelTransport?.platform_registered === true}
                          onViewDetails={() => setSupplierModelPoolOpen(true)}
                        />
                        {selectedChannel.source_driver !== "lan_share" ? (
                          <>
                            <label>
                              {t("supplier.priceRatio")}
                              <div className="supplier-market-control-row">
                                <PriceRatioInput
                                  key={selectedChannel.id}
                                  max={MAX_PRICE_RATIO}
                                  value={selectedChannel.price_ratio}
                                  onValueChange={(priceRatio) => updateSupplier({ price_ratio: priceRatio })}
                                />
                                {false && (<button
                                  type="button"
                                  className="quiet supplier-market-link"
                                  onClick={() => setMarketPricesContext({
                                    initialView: "offers",
                                    channel: {
                                      channelId: selectedChannel.id,
                                      channelName: selectedChannelDisplayName,
                                    },
                                  })}
                                >
                                  <CircleDollarSign size={14} />
                                  {t("market.supplierAction")}
                                </button>)}
                              </div>
                              <span className="field-hint">{t("supplier.priceRatioHintDetailed", { max: MAX_PRICE_RATIO })}</span>
                            </label>
                            <label>
                              {t("supplier.advanced.maxConcurrency")}
                              <input
                                type="number"
                                min={0}
                                title={t("supplier.advanced.unlimitedHint")}
                                value={selectedChannel.max_concurrency}
                                onChange={(e) => updateSupplier({ max_concurrency: Number(e.target.value) })}
                              />
                              <span className={`field-hint${selectedConcurrencyGuidance.tone === "warning" ? " field-hint-warning" : ""}`}>
                                {t(selectedConcurrencyGuidance.key)}
                              </span>
                            </label>
                            <label>
                              {t("supplier.advanced.quotaReservePercent")}
                              <input
                                type="number"
                                min={0}
                                max={100}
                                step={1}
                                title={t("supplier.advanced.quotaReservePercentHint")}
                                value={selectedChannel.quota_reserve_percent}
                                onChange={(e) => updateSupplier({
                                  quota_reserve_percent: Math.min(100, Math.max(0, Number(e.target.value) || 0)),
                                })}
                              />
                              <span className="field-hint">{t("supplier.advanced.quotaReservePercentHint")}</span>
                            </label>
                          </>
                        ) : (
                          <div className="lan-share-local-only-note">
                            <Network size={15} />
                            <span>{t("lanShare.localOnlyChannel")}</span>
                          </div>
                        )}
                      </div>
                    </div>

                    <SupplierChannelChecks
                      key={selectedChannel.id}
                      checks={selectedChannel.detection_evidence ?? []}
                      groups={supplierStatus.availability_groups?.[selectedChannel.id]}
                      busy={selectedChannelBusy}
                      canSupply={selectedChannelCanSupply}
                      saving={selectedChannelOperation === "saving"}
                      testing={selectedChannelOperation === "testing"}
                      model={selectedChannel.default_model}
                      models={selectedModelOptions}
                      onModelChange={(value) => updateSupplier({ default_model: value, upstream_model: value, public_model: value })}
                      modelHint={selectedChannel.kind === "aws_bedrock"
                        ? <span className="field-hint">{t("supplier.bedrockModelHint")}</span>
                        : undefined}
                      prompt={supplierTestPrompt}
                      onPromptChange={setSupplierTestPrompt}
                      onFullCheck={() => saveSupplierChanges(selectedChannel, true)}
                      onTest={() => void testSupplierUpstream()}
                    >
                      {supplierTestResult.status !== "idle" && (
                        <div className={`test-result ${supplierTestResult.status}`}>
                          <div className="test-meta">
                            <span>{t("common.status")}: {supplierTestResult.status === "running" ? t("supplier.testRunning") : supplierTestResult.status === "success" ? t("supplier.testComplete") : t("common.failed")}</span>
                            <span>HTTP: {supplierTestResult.httpStatus ?? "-"}</span>
                            <span>{t("supplier.protocolLatency")}: {supplierProtocolLatencyLabel({
                              upstream_http_version: supplierTestResult.upstreamHttpVersion || "",
                              latency_ms: supplierTestResult.latencyMs ?? 0,
                            })}</span>
                            <span>{t("supplier.model")}: {modelDisplayName(supplierTestResult.model || selectedChannelModel) || "-"}</span>
                            <span>{t("supplier.input")}: {supplierTestResult.inputTokens ?? "-"}</span>
                            <span>{t("supplier.output")}: {supplierTestResult.outputTokens ?? "-"}</span>
                          </div>
                          <pre>
                            {supplierTestResult.status === "running"
                              ? t("supplier.testAwaitingResponse")
                              : supplierTestResult.error || supplierTestResult.content || t("supplier.testEmpty")}
                          </pre>
                        </div>
                      )}
                    </SupplierChannelChecks>

                    <div className="actions secondary-actions supplier-more-actions">
                      <button
                        className="quiet advanced-panel-toggle"
                        type="button"
                        aria-expanded={showSupplierAdvanced}
                        onClick={() => setShowSupplierAdvanced((value) => !value)}
                      >
                        {showSupplierAdvanced ? <EyeOff size={16} /> : <Eye size={16} />}
                        {showSupplierAdvanced ? t("supplier.hideAdvanced") : t("supplier.showAdvanced")}
                      </button>
                    </div>

                    {showSupplierAdvanced && (
                      <div className="advanced-panel supplier-debug drawer-section">
                        <h2>{t("supplier.showAdvanced")}</h2>
                        <p className="section-hint">{t("supplier.advancedHint")}</p>
                        <div className={`advanced-disclosure ${showSupplierSurfaceBindings ? "open" : ""}`}>
                          <button
                            className="advanced-disclosure-toggle"
                            type="button"
                            aria-expanded={showSupplierSurfaceBindings}
                            aria-label={showSupplierSurfaceBindings
                              ? t("supplier.advanced.collapse")
                              : t("supplier.advanced.expand")}
                            onClick={() => setShowSupplierSurfaceBindings((value) => !value)}
                          >
                            <span>
                              <strong>{t(selectedSourceDriver.subscriptionContract
                                ? "supplier.advanced.subscriptionInterfaceTitle" : "supplier.advanced.surfaceTitle")}</strong>
                              <small>{selectedSourceDriver.executor.type === "retained_subscription"
                                ? subscriptionTransportLabel(selectedSourceDriver.executor.provider)
                                : selectedSurfaceBindings.map((binding) => surfaceLabel(binding.surface)).join(" / ") || t("supplier.advanced.notConfigured")}</small>
                            </span>
                            <ChevronDown className="advanced-disclosure-chevron" aria-hidden="true" size={17} />
                          </button>
                          {showSupplierSurfaceBindings && (
                            <div className="advanced-disclosure-body surface-binding-list">
                              {selectedChannel.source_driver !== "custom_endpoint" ? (
                                <SupplierSurfaceConfig
                                  mode="readonly"
                                  bindings={selectedSurfaceBindings}
                                  driver={selectedSourceDriver}
                                />
                              ) : selectedSurfaceBindings.map((binding) => (
                                  <div className="surface-binding-row surface-binding-row-operations" key={binding.surface}>
                                    <div className="surface-binding-heading">
                                      <strong>{surfaceLabel(binding.surface)}</strong>
                                      <span>{binding.operation_overrides.length > 0
                                        ? t("supplier.advanced.operationCount", {
                                          count: binding.operation_overrides.length,
                                        })
                                        : t("supplier.advanced.defaultEndpoints")}</span>
                                    </div>
                                      <div className="surface-operation-editor">
                                        <div className="surface-operation-heading">
                                          <span>{t("supplier.advanced.operationOverrides")}</span>
                                          <button
                                            className="icon-button compact"
                                            title={t("supplier.advanced.addOperation")}
                                            onClick={() => addSupplierOperationOverride(binding.surface)}
                                          >
                                            <Plus size={15} />
                                          </button>
                                        </div>
                                        {binding.operation_overrides.map((endpoint, index) => (
                                          <div className="surface-operation-row" key={`${endpoint.operation}-${index}`}>
                                            <select
                                              aria-label={t("supplier.advanced.operation")}
                                              value={endpoint.operation}
                                              onChange={(event) => {
                                                const option = surfaceOperationOptions(binding.surface)
                                                  .find((item) => item.operation === event.target.value);
                                                updateSupplierOperationOverride(binding.surface, index, {
                                                  operation: event.target.value,
                                                  method: option?.method ?? endpoint.method,
                                                  url: defaultSurfaceOperationUrl(
                                                    binding.base_url,
                                                    binding.surface,
                                                    event.target.value,
                                                  ),
                                                });
                                              }}
                                            >
                                              {surfaceOperationOptions(binding.surface).map((option) => (
                                                <option key={option.operation} value={option.operation}>
                                                  {option.label}
                                                </option>
                                              ))}
                                            </select>
                                            <select
                                              aria-label={t("supplier.advanced.httpMethod")}
                                              value={endpoint.method.toUpperCase()}
                                              onChange={(event) => updateSupplierOperationOverride(binding.surface, index, { method: event.target.value })}
                                            >
                                              {['GET', 'POST', 'PUT', 'PATCH', 'DELETE'].map((method) => (
                                                <option key={method} value={method}>{method}</option>
                                              ))}
                                            </select>
                                            <input
                                              aria-label={t("supplier.advanced.fullUrl")}
                                              value={endpoint.url}
                                              placeholder="https://api.example.com/path"
                                              onChange={(event) => updateSupplierOperationOverride(binding.surface, index, { url: event.target.value })}
                                            />
                                            <button
                                              className="icon-button compact"
                                              title={t("supplier.advanced.removeOperation")}
                                              onClick={() => removeSupplierOperationOverride(binding.surface, index)}
                                            >
                                              <Trash2 size={15} />
                                            </button>
                                          </div>
                                        ))}
                                        <small>{t("supplier.advanced.operationHint")}</small>
                                      </div>
                                  </div>
                                ))}
                            </div>
                          )}
                        </div>
                        <div className={`advanced-disclosure ${showSupplierProtocolDeclaration ? "open" : ""}`}>
                          <button
                            className="advanced-disclosure-toggle"
                            type="button"
                            aria-expanded={showSupplierProtocolDeclaration}
                            aria-label={showSupplierProtocolDeclaration
                              ? t("supplier.advanced.collapse")
                              : t("supplier.advanced.expand")}
                            onClick={() => setShowSupplierProtocolDeclaration((value) => !value)}
                          >
                            <span>
                              <strong>{t("supplier.advanced.capabilityEvidence")}</strong>
                              <small>{t("supplier.advanced.capabilityEvidenceHint")}</small>
                            </span>
                            <ChevronDown className="advanced-disclosure-chevron" aria-hidden="true" size={17} />
                          </button>
                          {showSupplierProtocolDeclaration && (
                            <div className="advanced-disclosure-body capability-overview">
                              <CapabilityProfileList
                                profiles={selectedChannel.capability_profiles ?? []}
                                subscription={Boolean(selectedSourceDriver.subscriptionContract)}
                              />
                              <React.Suspense fallback={null}>
                                <OperationCapabilityMatrix driver={selectedSourceDriver} />
                              </React.Suspense>
                            </div>
                          )}
                        </div>
                        <div className="grid">
                          <label>
                            {t("supplier.advanced.internalSourceType")}
                            <input
                              value={channelKindLabel(selectedChannel.kind)}
                              aria-label={channelKindLabel(selectedChannel.kind)}
                              disabled
                              readOnly
                            />
                            <span className="field-hint">{t("supplier.advanced.internalSourceTypeHint")}</span>
                          </label>
                          <label>
                            {t("supplier.advanced.publicModel")}
                            <input value={selectedChannel.upstream_model} disabled readOnly />
                            <span className="field-hint">{t("supplier.advanced.publicModelHint")}</span>
                          </label>
                          {!selectedSourceDriver.fixedConnection && selectedChannel.kind !== "custom_endpoint" && selectedChannel.kind !== "subscription_adapter" && (<label>
                            {t("supplier.advanced.primaryUpstreamProtocol")}
                            <select
                              value={selectedApiFormat}
                              disabled={selectedPrimaryProtocolOptions.length <= 1}
                              onChange={(e) => {
                                selectCustomSupplierDefaultProtocol(e.target.value as DebugProtocol);
                              }}
                            >
                              {selectedPrimaryProtocolOptions.map((option) => (
                                <option key={option.value} value={option.value}>{option.label}</option>
                              ))}
                            </select>
                            <span className="field-hint">{t("supplier.advanced.primaryUpstreamProtocolHint")}</span>
                          </label>)}
                          {((selectedSourceDriver.executor.type === "http_surface" && selectedSourceDriver.category !== "subscription")
                            || selectedChannel.source_driver === "openai_subscription") && (
                            <label>
                              {t("supplier.advanced.userAgentProfile")}
                              <select
                                value={selectedChannel.user_agent_profile ?? ""}
                                onChange={(event) => updateSupplier({ user_agent_profile: event.target.value })}
                              >
                                {selectedChannel.source_driver === "openai_subscription" ? <>
                                  <option value="">{t("supplier.advanced.codexDesktopDefault")}</option>
                                  <option value="codex_tui">Codex TUI</option>
                                  <option value="codex_cli">Codex CLI</option>
                                  <option value="codex_exec">Codex Exec</option>
                                </> : <>
                                  <option value="">{t("supplier.advanced.userAgentProfileDefault")}</option>
                                  <option value="claude_code">Claude Code</option>
                                  <option value="codex">Codex</option>
                                  <option value="opencode">OpenCode</option>
                                </>}
                              </select>
                              <span className="field-hint">{t(selectedChannel.source_driver === "openai_subscription" ? "supplier.advanced.codexProfileHint" : "supplier.advanced.userAgentProfileHint")}</span>
                            </label>
                          )}
                          <div className="checkbox-field">
                            <span>{t("supplier.advanced.networkConnection")}</span>
                            <span className="model-equivalence-check supplier-connection-control">
                              <input type="checkbox"
                                checked={selectedChannel.use_system_proxy ?? false}
                                aria-label={t("supplier.advanced.useSystemProxy")}
                                aria-describedby="channel-proxy-hint"
                                onChange={(event) => updateSupplier({ use_system_proxy: event.target.checked })} />
                              <span>{t("supplier.advanced.useSystemProxy")}</span>
                            </span>
                            <span id="channel-proxy-hint" className="field-hint">{t("supplier.advanced.useSystemProxyHint")}</span>
                          </div>
                          {selectedChannel.kind === "subscription_adapter" && (
                            <>
                              {selectedChannel.source_driver === "gemini_subscription" && (
                                <div className="checkbox-field">
                                  <span>{t("supplier.advanced.subscriptionConnection")}</span>
                                  <span className="model-equivalence-check supplier-connection-control">
                                    <input type="checkbox" checked disabled
                                      aria-label={t("supplier.advanced.antigravityAgy")}
                                      aria-describedby="antigravity-agy-hint" />
                                    <span>{t("supplier.advanced.antigravityAgy")}</span>
                                  </span>
                                  <span id="antigravity-agy-hint" className="field-hint">{t("supplier.advanced.antigravityAgyHint")}</span>
                                  <label className="model-equivalence-check supplier-connection-control">
                                    <input type="checkbox" checked={selectedChannel.subscription.agy_forward_system ?? false}
                                      aria-describedby="agy-forward-system-hint"
                                      onChange={(event) => updateSupplier({
                                        subscription: { ...selectedChannel.subscription, agy_forward_system: event.target.checked },
                                      })} />
                                    <span>{t("supplier.advanced.agyForwardSystem")}</span>
                                  </label>
                                  <span id="agy-forward-system-hint" className="field-hint">{t("supplier.advanced.agyForwardSystemHint")}</span>
                                </div>
                              )}
                              {selectedChannel.source_driver === "claude_subscription" && (
                                <div>
                                  <TrackSwitch label={t("supplier.advanced.claudeFast")} describedBy="claude-fast-hint"
                                    checked={selectedChannel.subscription.claude_fast_enabled ?? false}
                                    onChange={(checked) => updateSupplier({
                                      subscription: { ...selectedChannel.subscription, claude_fast_enabled: checked },
                                    })} />
                                  <p id="claude-fast-hint" className="field-hint">{t("supplier.advanced.claudeFastHint")}</p>
                                </div>
                              )}
                              <label className="supplier-subscription-reference">
                                {t("supplier.advanced.subscriptionPlatform")}
                                <div className="readonly-field-value">
                                  {selectedChannel.subscription.platform === "claude"
                                    ? "Claude"
                                    : selectedChannel.subscription.platform === "grok"
                                      ? "Grok"
                                    : selectedChannel.subscription.platform === "kiro"
                                      ? "Kiro"
                                    : selectedChannel.subscription.platform === "cursor"
                                      ? "Grok Build"
                                    : selectedChannel.subscription.platform === "opencode"
                                      ? "OpenCode"
                                    : selectedChannel.subscription.platform === "opendesign"
                                      ? "OpenDesign"
                                    : selectedChannel.subscription.platform === "antigravity"
                                      ? "Antigravity"
                                      : selectedChannel.subscription.platform === "gemini"
                                        ? t("supplier.advanced.legacyGemini")
                                        : "OpenAI"}
                                </div>
                              </label>
                              <div
                                className="readonly-copy-field readonly-copy-field-singleline supplier-subscription-reference"
                                title={selectedChannel.subscription.credential_ref
                                  ? t("supplier.advanced.credentialReferenceHint", {
                                    path: selectedChannel.subscription.credential_ref,
                                  })
                                  : t("common.notSet")}
                              >
                                <span>{t("supplier.advanced.credentialReference")}</span>
                                <div className="readonly-copy-value">
                                  <span title={selectedChannel.subscription.credential_ref}>
                                    {selectedChannel.subscription.credential_ref || t("common.notSet")}
                                  </span>
                                  <button
                                    type="button"
                                    className={`copy-feedback-button${copiedField === "supplier-credential-reference" ? " copied" : ""}`}
                                    title={copiedField === "supplier-credential-reference"
                                      ? t("common.copied")
                                      : t("supplier.advanced.copyCredentialReference")}
                                    aria-label={copiedField === "supplier-credential-reference"
                                      ? t("common.copied")
                                      : t("supplier.advanced.copyCredentialReference")}
                                    onClick={() => void copyValue(
                                      "supplier-credential-reference",
                                      t("supplier.advanced.credentialReference"),
                                      selectedChannel.subscription.credential_ref,
                                    )}
                                  >
                                    {copiedField === "supplier-credential-reference"
                                      ? <Check size={15} />
                                      : <Copy size={15} />}
                                  </button>
                                </div>
                              </div>
                            </>
                          )}
                        </div>
                        {channels.length > 1 && (
                          <div className="supplier-danger-zone">
                            <div>
                              <strong>{t("supplier.deleteChannel")}</strong>
                              <span>{t("supplier.deleteChannelHint")}</span>
                            </div>
                            <button
                              type="button"
                              className="danger"
                              disabled={selectedChannelBusy}
                              onClick={() => removeSelectedChannel(selectedChannel.id)}
                            >
                              {selectedChannelOperation === "deleting"
                                ? <LoaderCircle className="spin-icon" size={16} />
                                : <Trash2 size={16} />}
                              {selectedChannelOperation === "deleting" ? t("supplier.deleteChannelProgress") : t("supplier.deleteChannel")}
                            </button>
                          </div>
                        )}
                      </div>
                    )}
                  </DialogPanel>
                </DialogBackdrop>
              )}

              {supplierModelPoolOpen && supplierDetailOpen && (
                <React.Suspense fallback={null}><SupplierModelPoolDialog
                  key={selectedChannel.id}
                  channelName={selectedChannelDisplayName}
                  observedModels={selectedChannel.models.length > 0
                    ? selectedChannel.models
                    : [selectedChannelModel].filter(Boolean)}
                  routeStatus={selectedChannelRouteStatus}
                  platformRegistered={selectedChannel.share_enabled && selectedChannelTransport?.platform_registered === true}
                  loadWorkspaceMedia={selectedChannel.source_driver === "opendesign_api"
                    ? () => invoke("opendesign_workspace_media_models", { channelId: selectedChannel.id })
                    : undefined}
                  onClose={() => setSupplierModelPoolOpen(false)}
                  onCopy={copyText}
                /></React.Suspense>
              )}
            </>
          ) : tab === "account" ? (
            <React.Suspense fallback={<div className="boot-state">{t("common.loading")}</div>}>
              <AccountPage
                controller={account}
                notify={showToast}
                requestedView={requestedAccountView}
                onRequestedViewHandled={() => setRequestedAccountView(null)}
                showDevelopmentTools={clientModePolicy.presentation.showDevelopmentTools}
              />
            </React.Suspense>
          ) : (
            <>
              <header className="about-page-header">
                <h1>{t("about.title")}</h1>
                <p>{t("about.subtitle")}</p>
                <div className="actions page-header-actions about-legal-links" aria-label={t("about.legalFiles")}>
                  <button className="quiet about-legal-link" type="button" onClick={() => setLegalDocumentOpen("agreement")}>
                    {t("about.agreement")}
                  </button>
                  <button className="quiet about-legal-link" type="button" onClick={() => setLegalDocumentOpen("privacy")}>
                    {t("about.privacy")}
                  </button>
                </div>
              </header>

              <div className="about-panel">
                <div className="about-section">
                  <div className="section-title-row compact-title-row about-status-header">
                    <div>
                      <h2>{t("about.appStatusAndSettings")}</h2>
                      <p className="section-hint">{t("about.appStatusAndSettingsHint")}</p>
                    </div>
                    <div className="actions about-status-actions">
                      <button className="quiet" onClick={() => setLogOpen(true)}>
                        <Terminal size={16} />{t("about.runtimeLog")}
                      </button>
                      {RELEASE_UPDATES_SUPPORTED && (showInstallUpdateAction ? (
                        <button
                          className="start"
                          onClick={installPreparedUpdate}
                          disabled={updateState.status === "ready_waiting_idle" || updateState.status === "installing"}
                        >
                          <RotateCw size={16} />{
                            updateState.status === "installing"
                              ? t("about.updating")
                              : updateState.status === "ready_waiting_idle"
                                ? t("about.waitingIdle")
                                : t("about.restartUpdate")
                          }
                        </button>
                      ) : (
                        <button
                          className="quiet"
                          onClick={() => void checkAndDownloadUpdate(false)}
                          disabled={updateState.status === "checking" || updateState.status === "downloading"}
                          title={clientModePolicy.capabilities.releaseUpdates ? t("about.automaticUpdatesHint") : t("about.devUpdateCheckHint")}
                        >
                          <Download size={16} />
                          {updateState.status === "checking"
                            ? t("about.checking")
                            : updateState.status === "downloading"
                              ? t("about.downloading")
                              : t("about.checkUpdate")}
                        </button>
                      ))}
                    </div>
                  </div>
                  <div className={`about-info-sheet ${updateReady ? "highlight" : ""}`}>
                    {clientModePolicy.preview.available && (
                      <div className={`about-info-row about-presentation-preview ${clientModePolicy.preview.active ? "active" : ""}`}>
                        <span className="about-info-label">{t("about.productionPresentationPreview")}</span>
                        <div className="about-info-value">
                          <strong id="production-presentation-preview-hint">
                            {t("about.productionPresentationPreviewHint")}
                          </strong>
                        </div>
                        <TrackSwitch label={t("about.productionPresentationPreview")} describedBy="production-presentation-preview-hint"
                          checked={clientModePolicy.preview.active} onChange={setProductionPresentationPreview}>
                          {clientModePolicy.preview.active
                            ? t("about.productionPresentationPreviewEnabled")
                            : t("about.productionPresentationPreviewDisabled")}
                        </TrackSwitch>
                      </div>
                    )}
                    <div className="about-info-row">
                      <span className="about-info-label">{t("about.clientVersion")}</span>
                      <div className="about-info-value">
                        <strong>v{appMeta.currentVersion}{clientModePolicy.presentation.showDevelopmentBranding ? " · Dev" : ""}</strong>
                        {RELEASE_UPDATES_SUPPORTED && (clientModePolicy.capabilities.releaseUpdates || updateCheckedAt || updateState.status !== "idle") && (
                          <>
                            <span className="about-info-status">{aboutUpdateHeadline}</span>
                            {aboutUpdateDetail && <small>{aboutUpdateDetail}</small>}
                          </>
                        )}
                      </div>
                      {clientModePolicy.capabilities.releaseUpdates && (
                        <div className="about-info-source">
                          <span>{t("about.updateSource")}</span>
                          <strong>{updateSourceLabel(appMeta)}</strong>
                          {updateSourceNote(appMeta) && (
                            <small title={appMeta.updateLastError}>{updateSourceNote(appMeta)}</small>
                          )}
                        </div>
                      )}
                    </div>
                    {false && (<div className="about-info-row">
                      <span className="about-info-label">{t("about.platformEndpoint")}</span>
                      <div className="about-info-value">
                        <strong>{aboutServerLabel(status, config)}</strong>
                        <small>{supplierNetworkState(supplierStatus)} · {endpointNetworkState(status)}</small>
                      </div>
                      <div className="about-info-source">
                        <span>{t("about.endpointSource")}</span>
                        <strong>{endpointRegistrySourceLabel(appMeta, config)}</strong>
                        {aboutEndpointSourceNote && (
                          <small title={appMeta.endpointLastError || appMeta.endpointRefreshWarning}>
                            {aboutEndpointSourceNote}
                          </small>
                        )}
                        {appMeta.endpointStatus === "error" && (
                          <button className="inline-text-link" type="button" onClick={() => void refreshEndpointRegistry()}>
                            {t("diagnostics.actions.refreshEndpoints")}
                          </button>
                        )}
                      </div>
                    </div>)}
                    {clientModePolicy.capabilities.developmentEndpoint
                      && clientModePolicy.presentation.showDevelopmentTools && (
                      <div className="about-info-row about-development-endpoint-row">
                        <span className="about-info-label">{t("about.developmentEndpoint")}</span>
                        <div className="about-info-value">
                          <select
                            className="about-development-endpoint-select"
                            value={config.development_endpoint || DEFAULT_DEVELOPMENT_ENDPOINT}
                            disabled={developmentEndpointBusy}
                            onChange={(event) => void changeDevelopmentEndpoint(event.target.value)}
                          >
                            <option value="auto">{t("about.developmentEndpointAuto")}</option>
                            {config.development_endpoint !== "auto"
                              && !config.endpoints.some((endpoint) => endpoint.name === config.development_endpoint) && (
                                <option value={config.development_endpoint}>
                                  {t("about.developmentEndpointUnavailable", {
                                    endpoint: config.development_endpoint,
                                  })}
                                </option>
                              )}
                            {config.endpoints.map((endpoint) => (
                              <option key={endpoint.name} value={endpoint.name}>
                                {endpoint.name === "local-dev"
                                  ? t("about.developmentEndpointLocal", { url: endpoint.base_url })
                                  : `${endpoint.name} (${endpoint.base_url})`}
                              </option>
                            ))}
                          </select>
                          <small>{developmentEndpointBusy
                            ? t("about.developmentEndpointChanging")
                            : t("about.developmentEndpointHint")}</small>
                        </div>
                      </div>
                    )}
                    <div
                      className="about-info-row"
                      title={modelCatalogVersionDetails(appMeta.modelCatalog)}
                    >
                      <span className="about-info-label">{t("about.catalogVersion")}</span>
                      <div className="about-info-value">
                        <strong>{modelCatalogVersionLabel(appMeta.modelCatalog)}</strong>
                        <small>{modelCatalogVersionHint(appMeta)}</small>
                      </div>
                      <div className="about-info-source">
                        <span>{t("about.catalogSource")}</span>
                        <strong>{modelCatalogSourceLabel(appMeta.modelCatalog)}</strong>
                        {aboutModelCatalogSourceNote && (
                          <small title={appMeta.modelCatalogLastError}>
                            {aboutModelCatalogSourceNote}
                          </small>
                        )}
                      </div>
                    </div>
                  </div>
                  <div className="about-preference-bar">
                      <div className="about-preference-toggles">
                        <span className="about-info-label">{t("about.startupAndUpdates")}</span>
                        <div className="about-preference-options">
                          <div className="about-compact-toggle" title={clientModePolicy.runtime.developmentProfile && !releasePreferencesPreviewOnly ? t("about.releasePreferencesDevHint") : undefined}>
                            <input
                              type="checkbox"
                              checked={releasePreferencesPreviewOnly
                                ? previewAutostartEnabled
                                : autostartEnabled}
                              aria-label={t("about.launchAtLogin")}
                              disabled={!releasePreferencesPreviewOnly && (!clientModePolicy.capabilities.releasePreferences || autostartBusy)}
                              onChange={(event) => {
                                if (releasePreferencesPreviewOnly) {
                                  setPreviewAutostartEnabled(event.target.checked);
                                } else {
                                  void changeAutostart(event.target.checked);
                                }
                              }}
                            />
                            <span>{!releasePreferencesPreviewOnly && autostartBusy
                              ? t("about.changing")
                              : t("about.launchAtLogin")}</span>
                          </div>
                          {config.sleep_prevention_supported && (
                            <div className="about-compact-toggle" title={t("about.sleepPreventionHint")}>
                              <input
                                type="checkbox"
                                checked={config.prevent_sleep_while_supplying === true}
                                aria-label={t("about.preventSleepWhileSupplying")}
                                aria-description={t("about.sleepPreventionHint")}
                                disabled={sleepPreventionBusy}
                                onChange={(event) => void changeSleepPrevention(event.target.checked)}
                              />
                              <span>{t("about.preventSleepWhileSupplying")}</span>
                            </div>
                          )}
                        </div>
                      </div>
                    <div className="about-appearance-controls">
                      <span className="about-info-label">{t("about.interfaceSettings")}</span>
                      <div className="about-appearance-options">
                        <div className="about-theme-choice">
                          <div className="theme-segmented" role="group" aria-label={t("about.themeAria")}>
                            {THEME_OPTIONS.map((option) => {
                              const Icon = option.icon;
                              return (
                                <button
                                  key={option.id}
                                  type="button"
                                  className={themePreference === option.id ? "active" : ""}
                                  aria-pressed={themePreference === option.id}
                                  onClick={() => setThemePreference(option.id)}
                                >
                                  <Icon size={15} aria-hidden="true" />
                                  {t(`about.${option.id}`)}
                                </button>
                              );
                            })}
                          </div>
                        </div>
                        <div className="about-theme-choice about-language-choice">
                          <div className="theme-segmented" role="group" aria-label={t("about.languageAria")}>
                            {(["en-US", "zh-CN"] as SupportedLanguage[]).map((language) => (
                              <button
                                key={language}
                                type="button"
                                className={activeLanguage === language ? "active" : ""}
                                aria-pressed={activeLanguage === language}
                                onClick={() => void changeAppLanguage(language)}
                              >
                                {t(`language.${language}`)}
                              </button>
                            ))}
                          </div>
                        </div>
                      </div>
                    </div>
                  </div>
                  <div className="about-reset-row">
                    <span className="about-info-label">{t("about.localData")}</span>
                    <div className="about-reset-copy">
                      <span>{t("about.resetLocalDataHint")}</span>
                      {resetLocalDataError ? (
                        <small className="error-text">{t("about.resetLocalDataFailed", { error: resetLocalDataError })}</small>
                      ) : null}
                    </div>
                    <button
                      className="danger"
                      type="button"
                      disabled={resetLocalDataBusy}
                      onClick={() => setResetLocalDataConfirmOpen(true)}
                    >
                      <Trash2 size={16} aria-hidden="true" />
                      {resetLocalDataBusy ? t("about.resettingLocalData") : t("about.resetLocalDataAction")}
                    </button>
                  </div>
                </div>
                <DiagnosticsPanel issues={applicationDiagnostics} onAction={handleDiagnosticAction} />
              </div>
            </>
          )}
          {clientModePolicy.capabilities.debugConsole
            && clientModePolicy.presentation.showDebugConsole
            && debugConsoleOpen && (
            <DialogBackdrop aria-labelledby="debug-console-title" className="debug-modal-backdrop">
              <div className="modal-panel debug-modal-panel">
                <div className="debug-modal-header">
                  <div>
                    <h2 id="debug-console-title">{t("debugConsole.title")}</h2>
                    <p>{t("debugConsole.subtitle")}</p>
                  </div>
                  <ModalCloseButton onClick={() => setDebugConsoleOpen(false)} />
                </div>

                <div className="debug-modal-body">
                  <div className="debug-console">
                    <div className="debug-target-browser">
                      <div className="section-title-row compact">
                        <div>
                          <h2>{t("debugConsole.testTargets")}</h2>
                          <p className="section-hint">{t("debugConsole.testTargetsHint")}</p>
                          <span className={`debug-refresh-status ${debugEndpointError ? "error-text" : ""}`}>
                            {debugEndpointStatusText}{debugEndpointError ? `：${debugEndpointError}` : ""}
                          </span>
                        </div>
                        <button className="quiet" type="button" onClick={() => refreshAccount()} disabled={debugEndpointRefreshing}>
                        <RefreshCw className={debugEndpointRefreshing ? "spin-icon" : undefined} size={16} />{debugEndpointRefreshing
                          ? t("common.refreshing")
                          : t("debugConsole.refreshEndpointData")}
                        </button>
                      </div>
                      <div className="debug-target-groups">
                        <div className="debug-target-header">
                        <span>{t("debugConsole.columns.target")}</span>
                        <span>{t("common.status")}</span>
                        <span>{t("supplier.model")}</span>
                        <span>{t("debugConsole.columns.execution")}</span>
                        </div>
                        {debugTargetGroups.map((group) => {
                          const expanded = expandedDebugTargetGroups.includes(group.type);
                          const shouldLimit = group.type !== "platform_auto" && !expanded && group.targets.length > 5;
                          const visibleTargets = shouldLimit ? group.targets.slice(0, 5) : group.targets;
                          return (
                            <div className="debug-target-group" key={group.type}>
                              <div className="debug-target-group-title">
                                <strong>{group.title}</strong>
                                {group.type !== "platform_auto" && group.targets.length > 5 ? (
                                  <button className="inline-text-button" type="button" onClick={() => toggleDebugTargetGroup(group.type)}>
                                  {expanded
                                    ? t("debugConsole.collapse")
                                    : t("debugConsole.showAll", { count: group.targets.length })}
                                  </button>
                                ) : null}
                              </div>
                              {group.targets.length === 0 ? (
                                <span className="empty-target">{debugEmptyTargetText(group.type, debugEndpointLastRefresh)}</span>
                              ) : (
                                visibleTargets.map((target) => (
                                  <button
                                    className={debugTargetType === group.type && effectiveDebugTargetId === target.id ? "debug-target-row selected" : "debug-target-row"}
                                    key={`${group.type}-${target.id || "auto"}`}
                                    type="button"
                                    onClick={() => selectDebugTarget(group.type, target)}
                                  >
                                    <span>
                                      <b>{target.name}</b>
                                      <small>{target.subtitle}</small>
                                    </span>
                                    <span>{target.status}</span>
                                    <span>{target.models.slice(0, 3).join(" / ") || "-"}</span>
                                  <span>{group.type === "platform_auto"
                                    ? t("debugConsole.execution.platform")
                                    : group.type === "local_channel"
                                      ? t("debugConsole.execution.local")
                                      : t("debugConsole.execution.supplier")}</span>
                                  </button>
                                ))
                              )}
                            </div>
                          );
                        })}
                      </div>
                    </div>

                    <div className="debug-current-target">
                    <span>{t("debugConsole.currentTarget")}</span>
                      <strong>{selectedDebugTarget?.name ?? "-"}</strong>
                    <small>{debugTargetTypeLabel(debugTargetType)} · {selectedDebugTarget?.status ?? "-"} · {t("debugConsole.executeSelectedProtocol")}</small>
                    </div>

                    <div className="debug-experiments" aria-labelledby="debug-experiments-title">
                      <div className="debug-section-title">
                        <h2 id="debug-experiments-title">{t("debugConsole.experimental.title")}</h2>
                        <p className="section-hint">{t("debugConsole.experimental.hint")}</p>
                      </div>
                      <div className="debug-experiment-row">
                        <div>
                          <strong>{t("debugConsole.experimental.claudeCompaction.title")}</strong>
                          <small id="debug-claude-compaction-hint">
                            {t("debugConsole.experimental.claudeCompaction.hint")}
                          </small>
                        </div>
                        <TrackSwitch label={t("debugConsole.experimental.claudeCompaction.title")} describedBy="debug-claude-compaction-hint"
                          checked={debugClaudeServerSideCompaction} onChange={changeDebugClaudeServerSideCompaction}>
                          {debugClaudeServerSideCompaction
                            ? t("debugConsole.experimental.enabled")
                            : t("debugConsole.experimental.disabled")}
                        </TrackSwitch>
                      </div>
                    </div>

                    <div className="debug-section-title">
                    <h2>{t("debugConsole.requestSettings")}</h2>
                    <p className="section-hint">{t("debugConsole.requestSettingsHint")}</p>
                    </div>

                    <div className="debug-console-controls">
                      <label>
                      {t("supplier.model")}
                        <ModelInput value={effectiveDebugModel} models={debugModelOptions} onChange={setDebugModel} />
                      </label>
                      <label>
                      {t("debugConsole.inboundProtocol")}
                        <select
                          value={debugInboundProtocol}
                          disabled={debugClaudeServerSideCompaction}
                          onChange={(event) => updateDebugInboundProtocol(event.target.value as DebugProtocol)}
                        >
                          {debugProtocolOptions().map((protocol) => (
                            <option key={protocol} value={protocol}>{protocolLabel(protocol)}</option>
                          ))}
                        </select>
                      </label>
                      <label>
                      {t("debugConsole.targetProtocol")}
                        <div className="debug-protocol-row">
                          <select
                            value={debugTargetProtocol}
                            disabled={debugClaudeServerSideCompaction}
                            onChange={(event) => setDebugTargetProtocol(event.target.value as DebugProtocol)}
                          >
                            {debugProtocolOptions().map((protocol) => (
                              <option key={protocol} value={protocol}>{protocolLabel(protocol)}</option>
                            ))}
                          </select>
                          <button
                            className="quiet"
                            type="button"
                            disabled={debugClaudeServerSideCompaction}
                            onClick={() => setDebugTargetProtocol(recommendedDebugTargetProtocol)}
                          >
                          <Undo2 size={16} />{t("debugConsole.recommended")}
                          </button>
                        </div>
                        <span className="field-hint">{debugTargetProtocolHint(selectedDebugTarget, debugTargetProtocol, debugInboundProtocol, debugTargetType)}</span>
                      </label>
                      <label className="debug-prompt-field">
                        {t("debugConsole.prompt")}
                        <textarea
                          rows={4}
                          value={debugPrompt}
                          onChange={(event) => setDebugPrompt(event.target.value)}
                        />
                      </label>
                    </div>

                    <div className="debug-switches">
                      <div className="check">
                        <input type="checkbox" aria-label="stream" checked={debugStream} onChange={(event) => setDebugStream(event.target.checked)} />
                        stream
                      </div>
                      <div className="check">
                        <input type="checkbox" aria-label={t("debugConsole.skipLocalShortCircuit")} checked={debugSkipLocalShortCircuit} onChange={(event) => setDebugSkipLocalShortCircuit(event.target.checked)} />
                        {t("debugConsole.skipLocalShortCircuit")}
                      </div>
                    </div>

                    <div className="route-preview debug-preview">
                    <span>{t("debugConsole.preview.inbound")}: {protocolLabel(debugInboundProtocol)}</span>
                    <span>{t("debugConsole.preview.targetProtocol")}: {protocolLabel(debugTargetProtocol)}</span>
                    <span>{t("debugConsole.preview.conversion")}: {debugConversionText}</span>
                    <span>{t("supplier.model")}: {effectiveDebugModel}</span>
                    </div>

                    <div className={debugTargetType === "platform_auto" ? "route-decision-panel" : "route-decision-panel muted"}>
                      <div className="route-decision-title">
                        <div>
                        <strong>{t("debugConsole.route.title")}</strong>
                          <small>
                            {routePlanUnavailableReason || routePlanSourceText}
                          </small>
                        </div>
                        <button
                          className="quiet"
                          type="button"
                          onClick={() => refreshRoutePlan()}
                          disabled={routePlanState.status === "loading" || Boolean(routePlanUnavailableReason)}
                        >
                        <RefreshCw className={routePlanState.status === "loading" ? "spin-icon" : undefined} size={16} />{routePlanState.status === "loading"
                          ? t("common.refreshing")
                          : t("debugConsole.route.refresh")}
                        </button>
                      </div>

                      {routePlanUnavailableReason ? (
                        <p className="route-decision-empty">{routePlanUnavailableReason}</p>
                      ) : routePlanState.status === "idle" ? (
                      <p className="route-decision-empty">{t("debugConsole.route.idleHint")}</p>
                      ) : routePlanState.status === "loading" ? (
                      <p className="route-decision-empty">{t("debugConsole.route.loading")}</p>
                      ) : routePlanState.status === "error" || routePlanState.status === "unavailable" ? (
                      <p className="route-decision-empty error-text">{routePlanState.error || t("debugConsole.route.unavailable")}</p>
                      ) : routePlanState.decision ? (
                        <>
                          <div className="test-meta route-decision-meta">
                        <span>{routePlanState.decision.selected
                          ? t("debugConsole.route.selected")
                          : t("debugConsole.route.notSelected")}</span>
                        <span>{t("debugConsole.route.node")}: {routeNodeLabel(routePlanState.decision.selected_node)}</span>
                        <span>{t("debugConsole.route.reason")}: {routePlanState.decision.selection_reason || "-"}</span>
                        <span>{t("debugConsole.route.protocol")}: {routePlanState.decision.selected_protocol ? protocolLabel(routePlanState.decision.selected_protocol) : "-"}</span>
                        <span>{t("debugConsole.route.upstreamModel")}: {routePlanState.decision.selected_upstream_model || routePlanState.decision.selected_node?.upstream_model || "-"}</span>
                        <span>{t("debugConsole.route.price")}: {routePlanState.decision.selected_price_ratio === undefined
                          ? "-"
                          : `${formatRouteScore(routePlanState.decision.selected_price_ratio)}× / ${routePlanState.decision.best_price_ratio === undefined
                            ? "-"
                            : `${formatRouteScore(routePlanState.decision.best_price_ratio)}×`}`}</span>
                        <span>{t("debugConsole.route.priceReason")}: {routePlanState.decision.price_selection_reason || "-"}</span>
                        <span>{t("debugConsole.preview.conversion")}: {routePlanState.decision.conversion_level || "-"}</span>
                        <span>{t("debugConsole.route.sticky")}: {routePlanStickyText(routePlanState.decision)}</span>
                        <span>{t("debugConsole.route.cachedRoute")}: {routePlanCacheText(routePlanState.decision)}</span>
                          </div>
                          <div className="route-candidate-list">
                            <div className="route-candidate-header">
                            <span>{t("debugConsole.route.node")}</span>
                            <span>{t("supplier.model")}</span>
                            <span>{t("debugConsole.route.protocol")}</span>
                            <span>{t("debugConsole.route.filter")}</span>
                            <span>{t("debugConsole.route.score")}</span>
                            <span>{t("debugConsole.route.healthQuota")}</span>
                            </div>
                            {(routePlanState.decision.candidates ?? []).length > 0 ? (
                              (routePlanState.decision.candidates ?? []).map((candidate) => (
                                <div
                                  className={candidate.node_id === routePlanState.decision?.selected_node?.node_id ? "route-candidate-row selected" : "route-candidate-row"}
                                  key={candidate.node_id}
                                >
                                  <span title={candidate.cache_domain_id || undefined}>{candidate.node_id || "-"}</span>
                                  <span>{candidate.public_model || "-"}</span>
                                  <span>{routeCandidateProtocolText(candidate)}</span>
                                  <span>{routeCandidateFilterText(candidate)}</span>
                                  <span>{formatRouteScore(candidate.score)}</span>
                                  <span>{routeCandidateHealthText(candidate)}</span>
                                </div>
                              ))
                            ) : (
                            <p className="route-decision-empty">{t("debugConsole.route.noCandidates")}</p>
                            )}
                          </div>
                        </>
                      ) : null}
                    </div>

                    <div className="actions debug-actions">
                      <button className="quiet" type="button" onClick={() => runProtocolDebug(false)} disabled={debugRunning !== "idle"}>
                      <Eye size={16} />{debugRunning === "preview"
                        ? t("debugConsole.previewing")
                        : t("debugConsole.previewOnly")}
                      </button>
                      <button className="primary" type="button" onClick={() => runProtocolDebug(true)} disabled={debugRunning !== "idle"}>
                      <MessageSquareText size={16} />{debugRunning === "execute"
                        ? t("debugConsole.sending")
                        : t("debugConsole.convertAndSend")}
                      </button>
                    </div>
                  </div>

                  <div className={`debug-result ${debugOutcome === "request_failed" ? "error" : debugResult?.executed ? "success" : ""}`}>
                    <div className="section-title-row">
                      <div>
                      <h2>{t("debugConsole.result.title")}</h2>
                      <p className="section-hint">{t("debugConsole.result.hint")}</p>
                      </div>
                    </div>
                    {debugOutcomeCopy && (
                      <div className={`debug-outcome ${debugOutcomeCopy.tone}`} role="status">
                        <strong>{debugOutcomeCopy.title}</strong>
                        <span>{debugOutcomeCopy.detail}</span>
                      </div>
                    )}
                    <div className="test-meta">
                    <span>{t("debugConsole.preview.conversion")}: {debugResult?.conversion_level ?? "-"}</span>
                      <span>HTTP: {debugResult?.http_status ?? "-"}</span>
                    <span>{t("debugConsole.result.latency")}: {debugResult?.latency_ms ? `${debugResult.latency_ms}ms` : "-"}</span>
                    <span>{t("debugConsole.result.path")}: {debugResult?.path ?? "-"}</span>
                    <span>{t("debugConsole.result.errorLayer")}: {debugResult?.error_layer || "-"}</span>
                    <span>{t("debugConsole.result.request")}: {formatByteCount(debugMetrics?.request_body_bytes)}</span>
                    <span>{t("debugConsole.result.responseType")}: {responseKindLabel(debugMetrics?.response_kind)}</span>
                    <span>{t("debugConsole.result.toolCalls")}: {debugMetrics?.tool_call_count ?? "-"}</span>
                      <span>Finish: {debugMetrics?.finish_reason || "-"}</span>
                    <span>{t("debugConsole.result.rawResponse")}: {formatByteCount(debugMetrics?.response_raw_bytes)}</span>
                    <span>{t("debugConsole.result.responseContent")}: {formatByteCount(debugMetrics?.response_content_bytes)}</span>
                    <span>{t("debugConsole.result.contentChars")}: {debugMetrics?.response_content_chars ?? "-"}</span>
                    <span>{t("debugConsole.result.sseEvents")}: {debugMetrics?.response_sse_events ?? "-"}</span>
                    <span>{t("debugConsole.result.sseDone")}: {debugMetrics?.response_sse_done ? t("common.yes") : t("common.no")}</span>
                    <span>{t("debugConsole.result.sseLast")}: {debugMetrics?.response_sse_last_event_type || "-"}</span>
                    <span>{t("debugConsole.result.rawLines")}: {debugMetrics?.response_raw_lines ?? "-"}</span>
                    </div>
                    <div className="debug-result-grid">
                      <div>
                      <strong>{t("debugConsole.result.requestHeaders")}</strong>
                      {debugResult ? <pre>{JSON.stringify(debugResult.request_headers, null, 2)}</pre> : <p className="debug-empty">{t("debugConsole.waitingPreview")}</p>}
                      </div>
                      <div>
                      <strong>{t("debugConsole.result.requestBody")}</strong>
                      {debugResult ? <pre>{JSON.stringify(debugResult.request_body, null, 2)}</pre> : <p className="debug-empty">{t("debugConsole.waitingPreview")}</p>}
                      </div>
                      <div>
                      <strong>{t("debugConsole.result.conversionDiagnostics")}</strong>
                        {debugResult ? <pre>{JSON.stringify({
                          unsupported_fields: debugResult.unsupported_fields,
                          lossy_warnings: debugResult.lossy_warnings,
                          requested_model: debugResult.requested_model,
                          upstream_model: debugResult.upstream_model,
                          content_type: debugResult.content_type,
                      }, null, 2)}</pre> : <p className="debug-empty">{t("debugConsole.waitingPreview")}</p>}
                      </div>
                      <div>
                      <strong>{t("debugConsole.result.responseContent")}</strong>
                      {debugResult?.executed ? <pre>{debugResponseContent}</pre> : <p className="debug-empty">{t("debugConsole.waitingExecute")}</p>}
                      </div>
                      {debugRawResponse ? (
                        <div className="debug-raw-response">
                        <strong>{t("debugConsole.result.rawResponse")}</strong>
                          <pre>{debugRawResponse}</pre>
                        </div>
                      ) : null}
                    </div>
                  </div>
                </div>
              </div>
            </DialogBackdrop>
          )}
          {marketPricesContext && (
            <React.Suspense fallback={null}><MarketPricesModal
              key={marketPriceScope}
              cache={marketPriceCache}
              cacheScope={marketPriceScope}
              platformAvailable={account.status.state === "signed_in"}
              starting={!account.statusReady || account.status.state === "refreshing" || !localEntryStatusReady
                || !!supplierStatus.starting || pendingSupplierChannelIds.length > 0
                || (status.running && !!modelCompatibilityPolicy.localModelReadinessPending)}
              supplyKey={JSON.stringify([status.running, supplierStatus.running,
                supplierStatus.channel_transports?.filter((channel) => channel.platform_registered)
                  .map((channel) => channel.channel_id).sort(), modelCompatibilityPolicy.localAvailableModels.length])}
              cnyPerUSD={account.status.display_cny_per_usd}
              initialView={marketPricesContext.initialView}
              channelContext={marketPricesContext.channel}
              onClose={() => setMarketPricesContext(null)}
            /></React.Suspense>
          )}
          {activeCallLog && (
            <CallLogModal
              key={activeCallLog.source}
              log={activeCallLog}
              localChannels={savedChannels}
              localClientId={config.client_id}
              cnyPerUSD={account.status.display_cny_per_usd}
              onClose={closeCallLog}
            />
          )}
          {logOpen && (
            <DialogBackdrop aria-labelledby="runtime-log-title">
              <div className="modal-panel log-panel">
                <div className="log-header">
                  <div>
                    <h2 id="runtime-log-title">{t("runtimeLog.title")}</h2>
                    <p>{t("runtimeLog.hint")}</p>
                  </div>
                  <div className="actions log-header-actions">
                    <button className="quiet" onClick={() => copyText(logText(), t("runtimeLog.copied"))} disabled={appLogs.length === 0}>
                      <Copy size={16} />{t("common.copy")}
                    </button>
                    <button className="quiet" onClick={() => setAppLogs([])} disabled={appLogs.length === 0}>
                      <Trash2 size={16} />{t("runtimeLog.clear")}
                    </button>
                  </div>
                  <ModalCloseButton onClick={() => setLogOpen(false)} />
                </div>
                <div className="log-list">
                  {appLogs.length === 0 ? (
                    <div className="empty-log">{t("runtimeLog.empty")}</div>
                  ) : (
                    appLogs.map((entry) => (
                      <div className={`log-entry ${entry.tone}`} key={entry.id}>
                        <span>{entry.time}</span>
                        <strong>{entry.tone}</strong>
                        <p>{entry.text}</p>
                      </div>
                    ))
                  )}
                </div>
              </div>
            </DialogBackdrop>
          )}
          {confirmDialog && (
            <BlockingConfirmDialog dialog={confirmDialog} onResolve={resolveConfirmDialog} />
          )}
          {resetLocalDataConfirmOpen && (
            <ResetLocalDataDialog
              busy={resetLocalDataBusy}
              onCancel={() => setResetLocalDataConfirmOpen(false)}
              onConfirm={() => void resetLocalAppData()}
            />
          )}
          {legalDocumentOpen && (
            <LegalNotice
              mode="review"
              initialDocument={legalDocumentOpen}
              onClose={() => setLegalDocumentOpen(null)}
            />
          )}
          {guidanceNoticeCount ? (
            <div
              className={`guidance-notice-stack${guidanceNoticeCount > 1 ? " is-scrollable" : ""}${visibleOnboardingGuideState && onboardingGuideRenderedCollapsed && !visibleGuidanceNotice ? " is-bubble-only" : ""}`}
              role="region"
              aria-label={t("notifications.region")}
            >
              {visibleGuidanceNotice ? (
                <GuidanceNoticeCard
                  key={visibleGuidanceNotice.dedupeKey}
                  variant="tray"
                  notice={visibleGuidanceNotice}
                  dismissLabel={t("notifications.close")}
                  onAction={(actionId) => {
                    if (actionId === "open_account_funds") {
                      dismissGuidanceNotice(visibleGuidanceNotice.dedupeKey);
                      openAccountFunds("insufficient_balance");
                    }
                  }}
                  onDismiss={() => {
                    if (visibleGuidanceNotice.announcement) {
                      dismissPlatformAnnouncement(visibleGuidanceNotice.announcement);
                    }
                    dismissGuidanceNotice(visibleGuidanceNotice.dedupeKey);
                  }}
                />
              ) : null}
              {visibleOnboardingGuideState ? (
                <OnboardingGuide
                  variant="tray"
                  state={visibleOnboardingGuideState}
                  balanceLabel={usageBalanceLabel}
                  collapsed={onboardingGuideRenderedCollapsed}
                  onRegister={startRegistration}
                  onChooseLocal={chooseLocalMode}
                  onAddModelChannel={() => {
                    setTab("supplier");
                    window.requestAnimationFrame(() => setSupplierAddOpen(true));
                  }}
                  onReviewModelChannel={() => {
                    setTab("supplier");
                    const channel = displayChannels[0];
                    if (channel) {
                      window.requestAnimationFrame(() => void openSupplierChannel(channel.id));
                    }
                  }}
                  onOpenFunds={openAccountFunds}
                  onReturnToUse={tab === "access" ? undefined : () => setTab("access")}
                  onCollapse={() => setOnboardingGuideCollapsed(true)}
                  onExpand={() => setOnboardingGuideCollapsed(false)}
                />
              ) : null}
            </div>
          ) : null}
          {toast ? (
            <button className={`toast ${toast.tone}`} type="button" onClick={() => setLogOpen(true)} title={t("runtimeLog.open")}>
              {toast.text}
            </button>
          ) : null}
        </section>
      </main>
    );
}

type LegalGateState = "checking" | "required" | "accepted";
type LegalNoticeStatus = {
  accepted: boolean;
  previously_accepted: boolean;
  agreement_version: number;
  agreement_sha256: string;
  privacy_version: number;
  privacy_sha256: string;
};

function DesktopWindowFrame({
  children,
  applicationDisplayName = APPLICATION_DISPLAY_NAME,
}: {
  children: React.ReactNode;
  applicationDisplayName?: string;
}) {
  const { t } = useTranslation();
  const [isWindowMaximized, setIsWindowMaximized] = useState(false);

  useEffect(() => {
    if (!hasTauriRuntime()) return;

    const appWindow = getCurrentWindow();
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const syncMaximizedState = () => {
      void appWindow.isMaximized()
        .then((maximized) => {
          if (!disposed) setIsWindowMaximized(maximized);
        })
        .catch(() => undefined);
    };

    syncMaximizedState();
    void appWindow.onResized(syncMaximizedState)
      .then((stopListening) => {
        if (disposed) stopListening();
        else unlisten = stopListening;
      })
      .catch(() => undefined);

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const runWindowCommand = (command: (appWindow: ReturnType<typeof getCurrentWindow>) => Promise<void>) => {
    if (!hasTauriRuntime()) return;
    void command(getCurrentWindow()).catch(() => undefined);
  };

  return (
    <>
      <div
        className="native-titlebar-surface"
        data-tauri-drag-region
        aria-label={applicationDisplayName}
      >
        <div className="native-window-controls">
          <button
            type="button"
            aria-label={t("windowControls.minimize")}
            title={t("windowControls.minimize")}
            onClick={() => runWindowCommand((appWindow) => appWindow.minimize())}
          >
            <Minus size={16} aria-hidden="true" />
          </button>
          <button
            type="button"
            aria-label={isWindowMaximized ? t("windowControls.restore") : t("windowControls.maximize")}
            title={isWindowMaximized ? t("windowControls.restore") : t("windowControls.maximize")}
            onClick={() => runWindowCommand((appWindow) => appWindow.toggleMaximize())}
          >
            {isWindowMaximized
              ? <Copy size={14} aria-hidden="true" />
              : <Square size={13} aria-hidden="true" />}
          </button>
          <button
            className="native-window-close"
            type="button"
            aria-label={t("windowControls.closeToBackground")}
            title={t("windowControls.closeToBackground")}
            onClick={() => runWindowCommand((appWindow) => appWindow.close())}
          >
            <X size={17} aria-hidden="true" />
          </button>
        </div>
      </div>
      <PageFindBar
        enabled={hasTauriRuntime() && document.documentElement.dataset.platform === "macos"}
      />
      {children}
    </>
  );
}

function App() {
  const { t, i18n } = useTranslation();
  const tauriRuntime = hasTauriRuntime();
  const clientMode = useClientModePolicy({
    developmentProfile: DEVELOPMENT_PROFILE,
    viteDevelopment: import.meta.env.DEV,
  });
  const presentationDisplayName = clientMode.policy.presentation.showDevelopmentBranding
    ? APPLICATION_DISPLAY_NAME
    : PRODUCT_DISPLAY_NAME;
  const [gateState, setGateState] = useState<LegalGateState>(() => tauriRuntime ? "checking" : "accepted");
  const [gateBusy, setGateBusy] = useState(false);
  const [gateError, setGateError] = useState("");
  const [firstUseRegistration, setFirstUseRegistration] = useState(false);

  useEffect(() => {
    if (!tauriRuntime) return;
    void invoke("sync_native_language", {
      language: i18n.resolvedLanguage === "zh-CN" ? "zh-CN" : "en-US",
    }).catch(() => {
      // Native labels are secondary; renderer localization remains available.
    });
  }, [i18n.resolvedLanguage, tauriRuntime]);

  useEffect(() => {
    if (!tauriRuntime) return;
    let cancelled = false;
    void invoke<LegalNoticeStatus>("legal_notice_status")
      .then((status) => {
        if (cancelled) return;
        setFirstUseRegistration(!status.previously_accepted);
        if (
          status.agreement_version !== USER_AGREEMENT_VERSION
          || status.agreement_sha256 !== USER_AGREEMENT_SHA256
          || status.privacy_version !== PRIVACY_POLICY_VERSION
          || status.privacy_sha256 !== PRIVACY_POLICY_SHA256
        ) {
          setGateError(t("legal.versionMismatch"));
          setGateState("required");
          return;
        }
        setGateState(status.accepted ? "accepted" : "required");
      })
      .catch((error) => {
        if (cancelled) return;
        setFirstUseRegistration(true);
        setGateError(t("legal.readStatusFailed", { error: localizedError(error) }));
        setGateState("required");
      });
    return () => {
      cancelled = true;
    };
  }, [tauriRuntime]);

  async function acceptLegalDocuments() {
    setGateBusy(true);
    setGateError("");
    try {
      await invoke("accept_legal_notice", {
        agreementVersion: USER_AGREEMENT_VERSION,
        agreementSha256: USER_AGREEMENT_SHA256,
        privacyVersion: PRIVACY_POLICY_VERSION,
        privacySha256: PRIVACY_POLICY_SHA256,
      });
      setGateState("accepted");
    } catch (error) {
      setGateError(t("legal.saveFailed", { error: localizedError(error) }));
    } finally {
      setGateBusy(false);
    }
  }

  async function declineLegalDocuments() {
    setGateBusy(true);
    setGateError("");
    try {
      await invoke("decline_legal_notice");
    } catch (error) {
      setGateError(t("legal.exitFailed", { error: localizedError(error) }));
      setGateBusy(false);
      try {
        await getCurrentWindow().close();
      } catch {
        // The native process may already be exiting.
      }
    }
  }

  if (gateState === "checking") {
    return (
      <DesktopWindowFrame applicationDisplayName={presentationDisplayName}>
        <LegalNoticeLoading />
      </DesktopWindowFrame>
    );
  }
  if (gateState === "required") {
    return (
      <DesktopWindowFrame applicationDisplayName={presentationDisplayName}>
        <LegalNotice
          mode="gate"
          busy={gateBusy}
          error={gateError}
          onAccept={() => void acceptLegalDocuments()}
          onDecline={() => void declineLegalDocuments()}
        />
      </DesktopWindowFrame>
    );
  }
  return (
    <DesktopWindowFrame applicationDisplayName={presentationDisplayName}>
      <ProductApp
        initialTab={firstUseRegistration ? "account" : "access"}
        initialAccountAuthMode={firstUseRegistration ? "register" : "password"}
        clientModePolicy={clientMode.policy}
        setProductionPresentationPreview={clientMode.setProductionPresentationPreview}
      />
    </DesktopWindowFrame>
  );
}

async function renderApplication() {
  await initializeI18n();
  const rootElement = document.getElementById("root")!;
  appWindow.__CONST_API_ROOT__ ??= createRoot(rootElement);
  startupConsoleInfo("[const-api][startup][ui] root render start in %dms", Math.round(performance.now() - UI_SCRIPT_STARTED_AT));
  startupLogFromUi("root render start");
  appWindow.__CONST_API_ROOT__.render(
    <AppErrorBoundary fallback={<DesktopWindowFrame><RendererFailure /></DesktopWindowFrame>}>
      <App />
    </AppErrorBoundary>,
  );
  startupConsoleInfo("[const-api][startup][ui] root render scheduled in %dms", Math.round(performance.now() - UI_SCRIPT_STARTED_AT));
  startupLogFromUi("root render scheduled");
}

void renderApplication();
