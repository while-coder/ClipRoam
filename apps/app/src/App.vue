<script setup lang="ts">
import RustSettingsDialog from "./features/settings/RustSettingsDialog.vue";
import LanTransfer from "./features/lan/LanTransfer.vue";
import LanUnreadBadge from "./features/lan/LanUnreadBadge.vue";
import { Radio } from "lucide-vue-next";
import IosShortcutsCard from "./features/settings/IosShortcutsCard.vue";
import SharedApp from "@cliproam/ui/app";
import HistoryView from "@cliproam/ui/history";
import { isNative, isQuickPaste } from "@cliproam/ui/platform";
import UpdaterDialog from "./features/updater/UpdaterDialog.vue";
import { computed, nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import { invoke, addPluginListener } from "@tauri-apps/api/core";
import { native, type DroppedFiles } from "@cliproam/ui/native";
import { initializeBossKey } from "./features/settings/bossKey";
import { initializeStickyDesktop } from "./features/sticky/stickyWindows";
import { iosShortcutsAvailable, iosUsesShortcutAutomations, initializeIosShortcuts } from "./features/shortcuts/iosShortcuts";
import { initializeIosWidget } from "./features/sticky/iosWidget";
import { initializeAndroidWidget } from "./features/sticky/androidWidget";
import { initializeAndroidSms } from "./features/shortcuts/androidSms";

const quickPasteTabs = [
  { view: "history", label: "历史" },
  { view: "favorites", label: "收藏" },
  { view: "sticky", label: "便签" },
] as const;
const quickPasteView = ref<(typeof quickPasteTabs)[number]["view"]>("history");

async function switchQuickPasteTab(event: KeyboardEvent, index: number): Promise<void> {
  const count = quickPasteTabs.length;
  let target: number;
  switch (event.key) {
    case "ArrowLeft": target = (index + count - 1) % count; break;
    case "ArrowRight": target = (index + 1) % count; break;
    case "Home": target = 0; break;
    case "End": target = count - 1; break;
    default: return;
  }
  event.preventDefault();
  const tab = quickPasteTabs[target]!;
  quickPasteView.value = tab.view;
  await nextTick();
  document.getElementById(`quick-paste-tab-${tab.view}`)?.focus();
}

const mobileSettingsSections = computed(() => iosShortcutsAvailable.value ? [
  { id: "ios-shortcuts", title: "快捷指令", description: iosUsesShortcutAutomations.value
    ? "短信与通知自动同步、文本与文件上传" : "短信自动同步、文本与文件上传" },
] : []);

const sharedApp = ref<InstanceType<typeof SharedApp>>();
const lanTransfer = ref<InstanceType<typeof LanTransfer>>();
const lanUnread = computed(() => lanTransfer.value?.unreadTotal ?? 0);
function handleFileDrop(picked: DroppedFiles): boolean {
  return lanTransfer.value?.handleFileDrop(picked) ?? false;
}
let disposeWidgetNavigation: (() => void) | undefined;
async function initializeWidgetNavigation(android: boolean): Promise<void> {
  const consume = async () => {
    try {
      const request = await invoke<{ id?: string }>("native_pending_widget_entry");
      if (!disposed && request.id) sharedApp.value?.openWidgetEntry(request.id);
    } catch (error) { console.warn("读取小组件跳转失败", error); }
  };
  const stop = android
    ? await addPluginListener("cliproam-share-receiver", "widget-open", consume).then((listener) => () => listener.unregister())
    : await native.listen("cliproam://widget-open", consume);
  if (disposed) { stop(); return; }
  disposeWidgetNavigation = stop;
  await consume();
}

let disposeSticky: (() => void) | undefined;
let disposeIosShortcuts: (() => void) | undefined;
let disposeIosWidget: (() => void) | undefined;
let disposeAndroidWidget: (() => void) | undefined;
let disposeAndroidSms: (() => void) | undefined;
let disposed = false;
onBeforeUnmount(() => { disposed = true; disposeSticky?.(); disposeIosShortcuts?.(); disposeIosWidget?.(); disposeAndroidWidget?.(); disposeAndroidSms?.(); disposeWidgetNavigation?.(); });

onMounted(async () => {
  try {
    const capabilities = await native.getCapabilities();
    if (capabilities.mobile) {
      const device = await native.getDeviceInfo();
      await initializeWidgetNavigation(device.osType === "android");
      if (device.osType === "ios" && !disposed) {
        disposeIosShortcuts = initializeIosShortcuts(device.osVersion);
        disposeIosWidget = initializeIosWidget();
      } else if (device.osType === "android" && !disposed) {
        disposeAndroidWidget = initializeAndroidWidget();
        disposeAndroidSms = initializeAndroidSms();
      }
    }
    if (capabilities.globalShortcut) await initializeBossKey();
    if (isNative && !capabilities.mobile) {
      disposeSticky = await initializeStickyDesktop();
      if (disposed) disposeSticky();
    }
  } catch (error) {
    console.warn("桌面功能初始化失败", error);
  }
});
</script>

<template>
  <SharedApp ref="sharedApp" :mobile-settings-sections="mobileSettingsSections" :handle-file-drop="handleFileDrop">
    <template #setup-actions>
      <SButton v-if="isNative" block @click="lanTransfer?.open()"><Radio :size="16" />免登录 · 局域网传输<LanUnreadBadge :count="lanUnread" /></SButton>
    </template>
    <template #navigation-extra>
      <SButton v-if="isNative" @click="lanTransfer?.open()"><Radio :size="16" />局域网传输<LanUnreadBadge :count="lanUnread" /></SButton>
    </template>
    <template #quick-paste="{ bindings, register, fetchFavoritePage }">
      <div class="quick-paste-workspace">
        <div class="quick-paste-tabs" role="tablist" aria-label="快速粘贴内容" @mousedown.left.self="native.startWindowDrag()">
          <button v-for="(tab, index) in quickPasteTabs" :id="`quick-paste-tab-${tab.view}`" :key="tab.view"
            type="button" role="tab" aria-controls="quick-paste-panel" :aria-selected="quickPasteView === tab.view"
            :tabindex="quickPasteView === tab.view ? 0 : -1"
            @click="quickPasteView = tab.view" @keydown="switchQuickPasteTab($event, index)">
            {{ tab.label }}
          </button>
        </div>
        <div id="quick-paste-panel" class="quick-paste-panel" role="tabpanel" :aria-labelledby="`quick-paste-tab-${quickPasteView}`">
          <HistoryView :key="quickPasteView" :ref="register" v-bind="bindings" quick-paste
            :favorites="quickPasteView === 'favorites'" :sticky="quickPasteView === 'sticky'"
            :fetch-history-page="quickPasteView === 'favorites' ? fetchFavoritePage : bindings.fetchHistoryPage" />
        </div>
      </div>
    </template>
    <template #settings="{ currentUsername }">
      <RustSettingsDialog :current-username="currentUsername" />
    </template>
    <template #mobile-settings-content="{ currentUsername, section }">
      <IosShortcutsCard v-if="section === 'ios-shortcuts'" :current-username="currentUsername" />
    </template>
    <template #native-overlays>
      <LanTransfer v-if="isNative && !isQuickPaste" ref="lanTransfer" />
      <UpdaterDialog v-if="isNative && !isQuickPaste" />
    </template>
  </SharedApp>
</template>
