<script setup lang="ts">
import { appName } from "./branding";

import { errorMessage } from "./utils";
import { clientSessionManager, archiveKeyFor } from "./features/sync/clientSessionManager";
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { native, type DroppedFiles, type Unlisten } from "./platform/native";
import { DEFAULT_AUTO_RECEIVE_CLIPBOARD, DEFAULT_AUTO_UPLOAD_LIMIT_MB, DEFAULT_EXCLUDE_PATTERNS, DEFAULT_WATCH_CLIPBOARD } from "./config";
import { LoaderCircle } from "lucide-vue-next";
import WorkspaceLayout from "./components/WorkspaceLayout.vue";
import { openModalCount } from "@qingfeng346/ui-kit/components/SModal.vue";
import { authenticateAccount, verifyAccountSession } from "./features/sync/authApi";
import { applyServerSettings } from "./features/sync/serverSettings";
import { cancelSettingsRequests, initSettings } from "./features/settings/useSettings";
import { settingsVisible } from "./features/settings/useSettings";
import SettingsDialog from "./features/settings/SettingsDialog.vue";
import MobileSettingsDialog, { type MobileSettingsSection } from "./features/settings/MobileSettingsDialog.vue";
import HistoryView from "./features/history/HistoryView.vue";
import DownloadsView from "./features/downloads/DownloadsView.vue";
import DevicesView from "./features/devices/DevicesView.vue";
import UploadsView from "./features/uploads/UploadsView.vue";
import PendingUploadsView from "./features/pending-upload/PendingUploadsView.vue";
import SetupWizard from "./features/sync/SetupWizard.vue";
import type { SetupDraft } from "./features/sync/SetupWizard.vue";
import {
  activatingEntryIds,
  activateFromView,
  removeEntries,
  saveEntry,
  savingEntryId,
} from "./features/history/useEntryActions";
import EntryDownloadToasts from "./features/downloads/EntryDownloadToasts.vue";
import { useShareReceiver } from "./features/shares/useShareReceiver";
import { useFileDropUpload } from "./features/pending-upload/useFileDropUpload";
import { showNotification, isNative, isQuickPaste, usePlatform, useAppVersion, provideMobileLayout } from "./platform/runtime";
import { getDevice, readSavedAccounts, removeSavedAccounts } from "./platform/storage";
import { activeView, activeAccountSession, getAccountSession } from "./accountSession";
import { clipboardPlatform } from "./platform/clipboard";
import {
  fetchHistoryPage,
  fetchFavoritePage,
  focusSearchInput,
  initHistorySync,
} from "./features/history/useHistorySync";
import {
  cancelPendingRefresh,
  cancelUploadProgressFlush,
  uploadProgressByEntryId,
  pendingCount,
  pendingEntries,
  refreshPending,
  refreshPendingCount,
  removePendingEntry,
  retryPendingEntry,
  retryAllPendingEntries,
  retryingAllPending,
} from "./features/pending-upload/usePendingUploads";
import {
  activeDownloadCount,
  downloadRecords,
  cancelDownloadRecord,
  removeDownloadRecords,
  refreshDownloadTasks,
  stopAllDownloads,
  ensureLocalFiles,
} from "./features/downloads/useDownloads";
import type {
  AccountPreferences,
  SyncConfig,
} from "./types";

const props = defineProps<{
  mobileSettingsSections?: MobileSettingsSection[];
  handleFileDrop?: (picked: DroppedFiles) => boolean;
}>();

useFileDropUpload(picked => props.handleFileDrop?.(picked) ?? false);

watch(appName, (name) => { document.title = name; }, { immediate: true });

const {
  currentUsername,
  getActiveConfig,
  getActivePreferences,
  hasSavedSyncConfig,
  loadAccountPreferences,
  loadSyncConfig,
  persistAccountPreferences,
  persistSyncConfig,
  setActiveConfig,
  connected,
  connectionStatus,
  devicesById,
  initialize,
  setAutoUploadLimit,
  start,
  stop,
} = clientSessionManager;

const { platformCapabilities, setPlatformCapabilities } = usePlatform();
const mobileLayout = provideMobileLayout();
const { initAppVersion } = useAppVersion();
const uploadTasks = computed(() => getAccountSession()?.uploads.tasks.value ?? []);
const activeUploadCount = computed(() => getAccountSession()?.uploads.activeCount.value ?? 0);

const historyView = ref<InstanceType<typeof HistoryView>>();
const quickHistoryView = ref<InstanceType<typeof HistoryView>>();
function registerQuickHistoryView(view: unknown): void {
  quickHistoryView.value = (view ?? undefined) as InstanceType<typeof HistoryView> | undefined;
}

const setupWizard = ref<InstanceType<typeof SetupWizard>>();
const currentTime = ref(Date.now());
const initializing = ref(true);
const setupVisible = ref(false);
const setupError = ref("");
const accountRuntimeError = ref("");
const testingConnection = ref(false);
const verifyingSession = ref(false);
const savedSessionConfig = ref<SyncConfig>();
const savedAccounts = ref<SyncConfig[]>([]);
const savedConfigReadFailed = ref(false);
// Widget requests survive the login screen and open only in the ready account.
const pendingWidgetEntry = ref<string>();
function openWidgetEntry(id: string): void { pendingWidgetEntry.value = id; }
defineExpose({ openWidgetEntry });
watch([pendingWidgetEntry, initializing, setupVisible, hasSavedSyncConfig, activeAccountSession], async () => {
  const id = pendingWidgetEntry.value;
  const session = getAccountSession();
  if (!id || initializing.value || setupVisible.value || !hasSavedSyncConfig.value || !session) return;
  pendingWidgetEntry.value = undefined;
  try {
    const entries = await session.history.listSticky(true);
    if (session !== getAccountSession() || session.signal.aborted) return;
    const entry = entries.find((item) => item.id === id);
    if (!entry) throw new Error("该便签已被删除或不再可用");
    settingsVisible.value = false;
    activeView.value = "sticky";
    await nextTick();
    historyView.value?.openEntryPreview(entry);
  } catch (error) {
    if (!session.signal.aborted) showNotification({ message: `打开便签失败：${errorMessage(error)}`, tone: "error" });
  }
}, { flush: "post" });

let authenticationController: AbortController | undefined;
const { importingShare } = useShareReceiver(computed(() =>
  !initializing.value && hasSavedSyncConfig.value && !setupVisible.value && !isQuickPaste.value && Boolean(getActiveConfig()?.sessionToken),
));
let unlisteners: Unlisten[] = [];
let ageRefreshTimer: number | undefined;

// 搜索焦点操作通过当前历史视图执行。
initHistorySync({
  getHistoryView: () => isQuickPaste.value ? quickHistoryView.value : historyView.value,
});

// token 失效后的登录页处理留在本组件（setupVisible/setupError/setupWizard）；
// 会话管理器负责旧会话判断与停机，其余经回调交回。
initialize({
  onAuthenticationFailed: (message, config) => {
    const alreadyRelogging = setupVisible.value && !getActiveConfig()?.sessionToken;
    const expiredConfig = { ...config, sessionToken: "" };
    setActiveConfig(expiredConfig);
    currentUsername.value = expiredConfig.username;
    setupError.value = message;
    setupVisible.value = true;
    hasSavedSyncConfig.value = false;
    savedSessionConfig.value = undefined;
    if (!alreadyRelogging) {
      void persistSyncConfig(expiredConfig).then(refreshSavedAccounts).catch((error) => {
        if (getActiveConfig() === expiredConfig) showNotification({ message: errorMessage(error), tone: "error" });
      });
      void nextTick(() => setupWizard.value?.setFields(expiredConfig));
    }
  },
});

// 设置弹窗（useSettings 单例）通过 bridge 调用会话管理器；页面回调仍由 App 提供。
initSettings({
  getActiveConfig,
  setActiveConfig,
  getActivePreferences,
  setUsername: (name) => { currentUsername.value = name; },
  persistSyncConfig,
  persistAccountPreferences,
  // 偏好热更新：自动上传档位是 账号连接创建时固化的，运行期经此下发。
  applyAutoUploadLimit: setAutoUploadLimit,
  disconnect: stop,
  markSignedOut: () => {
    hasSavedSyncConfig.value = false;
  },
  openSetup: ({ config, message, focus }) => {
    if (message !== undefined) setupError.value = message;
    setupVisible.value = true;
    // SetupWizard 挂载后才持有表单状态，setFields/focus 须等下一个 tick。
    void nextTick(() => {
      if (config) setupWizard.value?.setFields(config);
      if (focus === "password") setupWizard.value?.focusPasswordInput();
      else if (focus === "server") setupWizard.value?.focusServerInput();
    });
  },
  focusSearchInput,
});

watch(setupVisible, (visible) => {
  if (visible) void refreshSavedAccounts();
  if (visible && isQuickPaste.value) {
    void native.showMainWindow().catch((error) => showNotification({ message: errorMessage(error), tone: "error" }));
  }
});

async function refreshSavedAccounts(): Promise<void> {
  try {
    savedAccounts.value = await readSavedAccounts();
  } catch (error) {
    setupError.value = `无法读取登录记录：${errorMessage(error)}`;
  }
}

async function clearSavedAccounts(config?: SyncConfig, wholeServer = false): Promise<void> {
  if (testingConnection.value) return;
  testingConnection.value = true;
  try {
    await removeSavedAccounts(config, wholeServer);
    if (!config || (savedSessionConfig.value?.serverAddress === config.serverAddress
      && (wholeServer || savedSessionConfig.value?.username === config.username))) savedSessionConfig.value = undefined;
    setupError.value = "";
    await refreshSavedAccounts();
  } catch (error) {
    setupError.value = `清理登录记录失败：${errorMessage(error)}`;
  } finally {
    testingConnection.value = false;
  }
}

function closeSetup(): void {
  if (testingConnection.value || !hasSavedSyncConfig.value) return;
  setupVisible.value = false;
  setupError.value = "";
  void nextTick(focusSearchInput);
}

async function connectAndSave(draft: SetupDraft): Promise<void> {
  if (testingConnection.value) return;
  if (accountRuntimeError.value) { setupError.value = accountRuntimeError.value; return; }
  setupError.value = "";
  const { serverAddress, username, password } = draft;

  testingConnection.value = true;
  const controller = new AbortController();
  authenticationController = controller;
  let accountCreated = false;
  try {
    const device = await getDevice();
    const session = await authenticateAccount(
      serverAddress,
      username,
      password,
      draft.authMode,
      device,
      controller.signal,
    );
    savedConfigReadFailed.value = false;
    controller.signal.throwIfAborted();
    accountCreated = draft.authMode === "register";
    // 推送通道不设登录门槛：连不上只影响实时推送，登录后的常驻连接会自行
    // 重连并以 toast 报告状态。
    const config: SyncConfig = {
      serverAddress,
      username: session.user.username,
      sessionToken: session.sessionToken,
    };
    // 重登同一账号档案保留它的偏好；换账号从默认开始，避免跨账号污染。
    const sameArchive = archiveKeyFor(getActiveConfig()) === archiveKeyFor(config);
    await persistSyncConfig(config);
    setActiveConfig(config);
    currentUsername.value = config.username;
    const accountPreferences = await loadAccountPreferences();
    const preferences: AccountPreferences = applyServerSettings({
      ...accountPreferences,
      // 自动上传档位不能超过服务器单文件上限：登录响应带回，随偏好持久化。
      autoUploadLimitMb: DEFAULT_AUTO_UPLOAD_LIMIT_MB,
      autoReceiveClipboardText: sameArchive ? accountPreferences.autoReceiveClipboardText : DEFAULT_AUTO_RECEIVE_CLIPBOARD,
      autoReceiveClipboardImage: sameArchive ? accountPreferences.autoReceiveClipboardImage : DEFAULT_AUTO_RECEIVE_CLIPBOARD,
      watchClipboardText: sameArchive ? accountPreferences.watchClipboardText : DEFAULT_WATCH_CLIPBOARD,
      watchClipboardImage: sameArchive ? accountPreferences.watchClipboardImage : DEFAULT_WATCH_CLIPBOARD,
      watchClipboardFiles: sameArchive ? accountPreferences.watchClipboardFiles : DEFAULT_WATCH_CLIPBOARD,
      excludePatterns: sameArchive
        ? accountPreferences.excludePatterns
        : [...DEFAULT_EXCLUDE_PATTERNS],
    }, session.settings);
    await persistAccountPreferences(preferences);
    refreshPending();
    // HTTP 登录成功后准备客户端，设备表和首页查询不等待 WebSocket。
    await start(config);
    await enableAccountShortcuts();
    controller.signal.throwIfAborted();
    savedSessionConfig.value = undefined;
    hasSavedSyncConfig.value = true;
    setupVisible.value = false;
    await nextTick();
    await focusSearchInput();
  } catch (error) {
    await stop();
    hasSavedSyncConfig.value = false;
    if (controller.signal.aborted) return;
    const message = errorMessage(error);
    if (accountCreated) {
      setupWizard.value?.setAuthMode("login");
      setupError.value = `账号已创建，但同步连接失败：${message}。请重新登录`;
    } else {
      setupError.value = message;
    }
  } finally {
    testingConnection.value = false;
    if (authenticationController === controller) authenticationController = undefined;
  }
}

async function retrySavedConfig(): Promise<void> {
  if (testingConnection.value || accountRuntimeError.value) return;
  testingConnection.value = true;
  setupError.value = "";
  let recovered = false;
  try {
    const config = await loadSyncConfig();
    savedConfigReadFailed.value = false;
    setActiveConfig(config ?? undefined);
    currentUsername.value = config?.username ?? "";
    savedSessionConfig.value = config?.sessionToken ? config : undefined;
    setupWizard.value?.setFields(config ?? undefined);
    recovered = Boolean(savedSessionConfig.value);
    if (!recovered) setupError.value = "未找到可恢复的登录状态，请输入密码登录。";
  } catch (error) {
    savedConfigReadFailed.value = true;
    setupError.value = `无法读取连接设置：${errorMessage(error)}`;
  } finally {
    testingConnection.value = false;
  }
  if (recovered) await restoreSavedSession();
}

async function restoreSavedSession(selectedConfig?: SyncConfig): Promise<void> {
  if (accountRuntimeError.value) { setupError.value = accountRuntimeError.value; return; }
  const config = selectedConfig ?? savedSessionConfig.value;
  if (!config || testingConnection.value) return;
  setupError.value = "";
  testingConnection.value = true;
  verifyingSession.value = true;
  const controller = new AbortController();
  authenticationController = controller;
  try {
    const verified = await verifyAccountSession(config, await getDevice(), controller.signal);
    controller.signal.throwIfAborted();
    const verifiedConfig = { ...config, username: verified.user.username, sessionToken: verified.sessionToken };
    await persistSyncConfig(verifiedConfig);
    setActiveConfig(verifiedConfig);
    currentUsername.value = verifiedConfig.username;
    const preferences = await loadAccountPreferences();
    await persistAccountPreferences(applyServerSettings(preferences, verified.settings));
    await start(verifiedConfig);
    await enableAccountShortcuts();
    controller.signal.throwIfAborted();
    savedSessionConfig.value = undefined;
    hasSavedSyncConfig.value = true;
    setupVisible.value = false;
    await nextTick();
    await focusSearchInput();
  } catch (error) {
    await stop();
    hasSavedSyncConfig.value = false;
    if (controller.signal.aborted) return;
    const message = errorMessage(error);
    setupError.value = message;
    if (message.startsWith("服务器尚未支持登录状态验证")) showNotification({ message: message, tone: "error" });
    if (message === "登录已失效，请重新登录" || message === "设备与登录会话不匹配，请重新登录") {
      const expiredConfig = { ...config, sessionToken: "" };
      savedSessionConfig.value = undefined;
      setActiveConfig(expiredConfig);
      try {
        await persistSyncConfig(expiredConfig);
        await refreshSavedAccounts();
      } catch (clearError) {
        setupError.value = `${message}；${errorMessage(clearError)}`;
      }
      setupWizard.value?.focusPasswordInput();
    }
  } finally {
    testingConnection.value = false;
    verifyingSession.value = false;
    if (authenticationController === controller) authenticationController = undefined;
  }
}

function handleContextMenu(event: MouseEvent): void {
  event.preventDefault();
}

function handleKeys(event: KeyboardEvent): void {
  // SModal（图片预览、嵌套 confirm 等）开着时键盘归模态栈：Esc 只关栈顶弹窗，
  // Tab 在弹窗内循环，不再落到下面触发 hideWindow。
  if (openModalCount.value > 0) return;
  if (setupVisible.value) {
    if (event.key === "Escape" && hasSavedSyncConfig.value) {
      event.preventDefault();
      closeSetup();
    }
    return;
  }
  if (event.key === "Escape") {
    event.preventDefault();
    void native.hideWindow();
  }
}

function withStartupTimeout<T>(promise: Promise<T>, message: string): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => reject(new Error(message)), 5_000);
    promise.then(
      (value) => {
        window.clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        window.clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function readableStartupError(error: unknown): string {
  const message = errorMessage(error);
  if (message.includes("state not managed for field `state`")) {
    return `应用初始化尚未完成，请从托盘退出 ${appName.value} 后重新启动`;
  }
  return message || "未知错误";
}

async function initializeNativeServices(): Promise<void> {
  if (!isNative) return;
  const listenerResults = await Promise.allSettled([
    clipboardPlatform.subscribe((capture) => {
      const session = getAccountSession();
      if (session?.client && !session.signal.aborted) session.capture.receive(capture);
    }),
    native.listen("cliproam://show-paste", () => {
      if (setupVisible.value || openModalCount.value > 0) return;
      void native.showPasteWindow().catch((error) => showNotification({ message: errorMessage(error), tone: "error" }));
    }),
    native.listen("cliproam://show-main", () => {
      void native.showMainWindow().catch((error) => showNotification({ message: errorMessage(error), tone: "error" }));
    }),
    // 兜底：窗口隐藏期间（macOS 对不可见 WKWebView 有节流）可能错过事件，
    // 重新获焦时主动拉一次全量快照，保证「下载」页与行内进度不失真。
    native.onFocusChanged((focused) => {
      if (focused) {
        void refreshDownloadTasks().catch(() => undefined);
      }
    }),
  ]);
  unlisteners = listenerResults.flatMap((result) => result.status === "fulfilled" ? [result.value] : []);
  const listenerError = listenerResults.find((result) => result.status === "rejected");
  if (listenerError?.status === "rejected") {
    showNotification({ message: `部分后台事件监听初始化失败：${String(listenerError.reason)}`, tone: "error" });
  }

  // 窗口打开时先拉一次全量任务快照（此后靠上面的事件跟进）。
  await refreshDownloadTasks().catch(() => undefined);
}

async function enableAccountShortcuts(): Promise<void> {
  if (platformCapabilities.value.globalShortcut) {
    const registered = await native.quickPasteShortcut?.initialize();
    if (!registered) showNotification({ message: native.quickPasteShortcut?.status.value.message ?? "快捷键初始化失败", tone: "error" });
  }
}

function preventPagePinch(event: Event): void {
  // 触控板捏合在 Chromium 中表现为带 ctrlKey 的 wheel，WebKit 使用 gesturestart。
  if (event.type === "gesturestart" || (event as WheelEvent).ctrlKey) event.preventDefault();
}

onMounted(async () => {
  ageRefreshTimer = window.setInterval(() => { currentTime.value = Date.now(); }, 10_000);
  document.addEventListener("keydown", handleKeys);
  document.addEventListener("contextmenu", handleContextMenu);
  document.addEventListener("wheel", preventPagePinch, { passive: false });
  document.addEventListener("gesturestart", preventPagePinch, { passive: false });

  let config: SyncConfig | null = null;
  let startupWarning = "";
  const platformPromise = withStartupTimeout(native.getCapabilities(), "读取平台能力超时");
  const [capabilitiesResult, configResult] = await Promise.allSettled([
    platformPromise,
    withStartupTimeout(loadSyncConfig(), "读取连接配置超时"),
  ]);
  if (capabilitiesResult.status === "fulfilled") {
    setPlatformCapabilities(capabilitiesResult.value);
  } else {
    startupWarning = `平台能力读取失败：${readableStartupError(capabilitiesResult.reason)}`;
  }
  if (capabilitiesResult.status === "fulfilled") {
    try {
      await native.showMainWindow({ focusSearch: false });
    } catch (error) {
      startupWarning = `恢复主窗口失败：${errorMessage(error)}`;
    }
  }
  if (configResult.status === "fulfilled") {
    config = configResult.value;
  } else {
    savedConfigReadFailed.value = true;
    setupError.value = `无法读取连接设置：${readableStartupError(configResult.reason)}`;
    startupWarning = setupError.value;
  }

  if (config) {
    setActiveConfig(config);
    currentUsername.value = config.username;
    // 保存的 token 必须经服务器验证，才能进入主界面。
    hasSavedSyncConfig.value = false;
    if (config.username && config.sessionToken) savedSessionConfig.value = config;
  }
  setupVisible.value = true;
  initializing.value = false;

  if (startupWarning) showNotification({ message: startupWarning, tone: "error" });
  void initAppVersion();
  // The history view subscribes and fetches when activated;
  // only the pending badge needs an initial query here.
  void refreshPendingCount();
  if (!accountRuntimeError.value) {
    await initializeNativeServices();
  }

  await nextTick();
  setupWizard.value?.setFields(config ?? undefined);
  if (savedSessionConfig.value && !accountRuntimeError.value) await restoreSavedSession();
  else setupWizard.value?.focusServerInput();
});

onBeforeUnmount(() => {
  authenticationController?.abort();
  cancelSettingsRequests();
  if (ageRefreshTimer !== undefined) window.clearInterval(ageRefreshTimer);
  cancelPendingRefresh();
  cancelUploadProgressFlush();
  document.removeEventListener("keydown", handleKeys);
  document.removeEventListener("contextmenu", handleContextMenu);
  document.removeEventListener("wheel", preventPagePinch);
  document.removeEventListener("gesturestart", preventPagePinch);
  unlisteners.forEach((unlisten) => unlisten());
  void stop();
  void native.quickPasteShortcut?.dispose();
});
</script>

<template>
  <main v-if="initializing" class="setup-shell setup-loading" :class="{ 'mobile-shell': mobileLayout }">
    <section class="setup-loading-content" role="status" aria-live="polite">
      <span class="setup-icon" aria-hidden="true"><LoaderCircle :size="24" class="spin" /></span>
      <strong>{{ appName }}</strong>
      <span>正在读取连接配置…</span>
    </section>
  </main>

  <main v-else-if="setupVisible" class="setup-shell" :class="{ 'mobile-shell': mobileLayout }">
    <SetupWizard
      ref="setupWizard"
      :has-saved-sync-config="hasSavedSyncConfig"
      :busy="testingConnection"
      :error="setupError"
      :verifying-session="verifyingSession"
      :saved-accounts="savedAccounts"
      :can-retry-saved-config="savedConfigReadFailed"
      @submit="connectAndSave"
      @retry-session="restoreSavedSession"
      @remove-account="clearSavedAccounts"
      @remove-server="clearSavedAccounts($event, true)"
      @clear-accounts="clearSavedAccounts()"
      @retry-saved-config="retrySavedConfig"
      @close="closeSetup"
      @reset-error="setupError = ''"
    >
      <template #extra-actions><slot name="setup-actions" /></template>
    </SetupWizard>
  </main>

  <WorkspaceLayout v-else :key="activeAccountSession?.id ?? 'signed-out'"
    v-model:active-view="activeView"
    :mobile="mobileLayout"
    :quick-paste="isQuickPaste"
    :pending-count="pendingCount"
    :active-upload-count="activeUploadCount"
    :active-download-count="activeDownloadCount"
    :connected="connected"
    :connection-status="connectionStatus"
  >
    <template v-if="$slots['navigation-extra']" #navigation-extra><slot name="navigation-extra" /></template>
    <KeepAlive>
      <HistoryView
        v-if="activeView === 'history' || activeView === 'favorites' || activeView === 'sticky'"
        :key="activeView"
        :favorites="activeView === 'favorites'"
        :sticky="activeView === 'sticky'"
        v-show="!isQuickPaste"
        ref="historyView"
        :fetch-history-page="activeView === 'favorites' ? fetchFavoritePage : fetchHistoryPage"
        :active="!isQuickPaste"
        :devices-by-id="devicesById"
        :current-time="currentTime"
        :importing-share="importingShare"
        :activating-entry-ids="activatingEntryIds"
        :saving-entry-id="savingEntryId"
        :ensure-local-files="ensureLocalFiles"
        :remove-entries="removeEntries"
        @activate="activateFromView"
        @save="saveEntry"
      />
    </KeepAlive>

    <PendingUploadsView
      v-if="activeView === 'pending-upload'"
      v-show="!isQuickPaste"
      :entries="pendingEntries"
      :devices-by-id="devicesById"
      :current-time="currentTime"
      :upload-progress-by-entry-id="uploadProgressByEntryId"
      :retrying-all="retryingAllPending"
      @remove="removePendingEntry"
      @retry="retryPendingEntry"
      @retry-all="retryAllPendingEntries"
    />

    <UploadsView
      v-else-if="activeView === 'uploads'"
      v-show="!isQuickPaste"
      :serve-tasks="uploadTasks"
    />

    <DevicesView
      v-else-if="activeView === 'devices'"
      v-show="!isQuickPaste"
      :current-time="currentTime"
    />

    <DownloadsView
      v-else-if="activeView === 'downloads'"
      v-show="!isQuickPaste"
      :records="downloadRecords"
      @cancel-record="cancelDownloadRecord($event)"
      @cancel-all="stopAllDownloads()"
      @remove-record="removeDownloadRecords($event)"
      @clear-finished="removeDownloadRecords()"
    />

    <slot v-if="isQuickPaste" name="quick-paste"
      :register="registerQuickHistoryView"
      :fetch-favorite-page="fetchFavoritePage"
      :bindings="{
        fetchHistoryPage, devicesById, currentTime, importingShare: false,
        activatingEntryIds, savingEntryId, ensureLocalFiles, removeEntries,
        onActivate: activateFromView, onSave: saveEntry,
      }"
    />

    <EntryDownloadToasts v-if="mobileLayout && !isQuickPaste" mobile />

    <template #overlays>
      <slot v-if="!isQuickPaste && !mobileLayout && settingsVisible" name="settings" :current-username="currentUsername">
        <SettingsDialog :current-username="currentUsername" />
      </slot>
      <MobileSettingsDialog v-if="!isQuickPaste && mobileLayout && settingsVisible" :current-username="currentUsername" :sections="mobileSettingsSections">
        <template #default="{ section }">
          <slot name="mobile-settings-content" :current-username="currentUsername" :section="section" />
        </template>
      </MobileSettingsDialog>
    </template>
  </WorkspaceLayout>

  <slot name="native-overlays" />

  <EntryDownloadToasts v-if="!mobileLayout" />
  <SMessageHost />
</template>
