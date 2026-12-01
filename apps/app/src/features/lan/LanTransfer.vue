<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, shallowRef, watch, type Component } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { revealItemInDir } from '@tauri-apps/plugin-opener';
import { native, FilePickerMode, type DroppedFiles } from '@cliproam/ui/native';
import { getDeviceIdentity, saveDeviceAlias } from '@cliproam/ui/device-identity';
import { isMobile, showNotification } from '@cliproam/ui/platform';
import { ArrowDownLeft, ArrowLeft, ArrowUpRight, Ban, ChevronRight, CircleAlert, CircleSlash, Clock3, File, FileUp, FolderOpen, History, Pencil, Radio, RefreshCw, Send, Copy, Download, Trash2 } from 'lucide-vue-next';
import LanUnreadBadge from './LanUnreadBadge.vue';
import type { LanSnapshot, LanConnection, LanRecord, LanHistoryDevice, LanHistoryPage } from './types';
const visible = ref(false);
const snapshot = ref<LanSnapshot>({ running: false, addresses: [], peers: [], incoming: [], records: [], cancellable: [], historyRevision: 0 });
const name = ref('');
const nameDraft = ref<string | null>(null);
const nameInput = ref<HTMLInputElement>();
const target = ref('');
const connection = ref<LanConnection>();
const text = ref('');
const error = ref('');
const historyError = ref('');
const busy = ref(false);
const scanning = ref(false);
const connecting = ref(false);
const pickingFiles = ref(false);
let textSubmission = 0;
const confirming = ref(false);
const exportBusy = ref('');
const cancelling = reactive(new Set<string>());
const deleteRequest = ref<{ key: string; record: LanRecord }>();
const deleting = ref(false);
const incoming = computed(() => snapshot.value.incoming[0]);
interface Conversation { key: string; name: string; addresses: string[] }
const selected = ref<Conversation>();
const conversationViewport = ref<HTMLElement>();
const hasNewMessages = ref(false);
const pageSize = 30;
const shownCount = ref(pageSize);
const historyLoading = ref(false);
const savedDevices = shallowRef<LanHistoryDevice[]>([]);
const historyDevicesByKey = computed(() => new Map(savedDevices.value.map(device => [device.key, device])));
const unreadTotal = computed(() => savedDevices.value.reduce((total, device) => total + device.unread, 0));
defineExpose({ open: () => { visible.value = true; }, handleFileDrop, unreadTotal });
const savedRecords = shallowRef<LanRecord[]>([]);
const nextCursor = ref<number | null>(null);
let historySelection = 0;
let deviceListRequest = 0;
const markingRead = new Set<string>();
const expandedText = reactive(new Map<string, string>());
const active = computed(() => snapshot.value.records.some(r => r.status === 'queued' || r.status === 'transferring' || r.status === 'waiting'));
const deviceKey = (id: string) => `device:${id}`;
const recordKey = (record: LanRecord) => record.peerId ? deviceKey(record.peerId) : `legacy:${record.peer}`;
const isLegacy = (conversation: Conversation) => conversation.key.startsWith('legacy:');
const nearby = computed(() => {
  const devices = new Map<string, Conversation>();
  for (const peer of snapshot.value.peers) {
    const key = deviceKey(peer.id);
    const device = devices.get(key);
    if (!device) devices.set(key, { key, name: peer.name, addresses: [peer.address] });
    else if (!device.addresses.includes(peer.address)) device.addresses.push(peer.address);
  }
  return devices;
});
const pastDevices = computed(() => {
  const devices = new Map<string, Pick<LanHistoryDevice, 'key' | 'name' | 'latestAt'>>(historyDevicesByKey.value);
  for (const record of snapshot.value.records) {
    const key = recordKey(record);
    const saved = devices.get(key);
    if (!saved || record.createdAt > saved.latestAt) {
      devices.set(key, { key, name: record.peer, latestAt: record.createdAt });
    }
  }
  return [...devices.values()]
    .filter(device => !nearby.value.has(device.key))
    .sort((a, b) => b.latestAt - a.latestAt)
    .map(device => ({ key: device.key, name: device.name, addresses: [] }));
});
const selectedAddresses = computed(() => {
  if (!selected.value) return [];
  return nearby.value.get(selected.value.key)?.addresses ?? selected.value.addresses;
});
const conversationRecords = computed(() => {
  const key = selected.value?.key;
  if (!key) return [];
  const records = new Map(savedRecords.value.map(record => [record.id, record]));
  for (const record of snapshot.value.records) {
    if (recordKey(record) === key) records.set(record.id, record);
  }
  return [...records.values()].sort((a, b) => b.createdAt - a.createdAt || b.id.localeCompare(a.id));
});
const visibleRecords = computed(() => conversationRecords.value.slice(0, shownCount.value).reverse());
const readableUnread = computed(() => {
  const key = selected.value?.key;
  const latestId = key && historyDevicesByKey.value.get(key)?.latestUnreadId;
  return latestId && conversationRecords.value.some(record => record.id === latestId && record.status === 'completed') ? latestId : null;
});
const timestamp = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
const textEncoder = new TextEncoder();
const fileDropLifetime = new AbortController();
let disposed = false;
let timer: ReturnType<typeof setTimeout> | undefined;
let snapshotRequest = 0;
let appliedSnapshotRequest = 0;
const preferenceKey = 'cliproam.lan.enabled';
let deviceId = '';
let discoveryRequest: Promise<void> | undefined;
function message(e: unknown) { return e instanceof Error ? e.message : String(e); }
function bytes(n: number) { return n < 1024 ? `${n} B` : n < 1024 ** 2 ? `${(n / 1024).toFixed(1)} KB` : n < 1024 ** 3 ? `${(n / 1024 ** 2).toFixed(1)} MB` : `${(n / 1024 ** 3).toFixed(1)} GB`; }
const transferStatus: Record<LanRecord['status'], { label: string; icon?: Component }> = {
  queued: { label: '排队中' },
  waiting: { label: '等待对方确认' },
  transferring: { label: '传输中' },
  completed: { label: '已完成' },
  failed: { label: '传输失败', icon: CircleAlert },
  cancelled: { label: '已取消', icon: CircleSlash },
  rejected: { label: '已拒绝', icon: Ban },
  expired: { label: '确认超时', icon: Clock3 },
};
function canDelete(record: LanRecord) {
  return record.status !== 'queued' && record.status !== 'waiting' && record.status !== 'transferring';
}
function isNearBottom(viewport: HTMLElement) {
  return viewport.scrollHeight - viewport.clientHeight - viewport.scrollTop <= 48;
}
function scrollToLatest() {
  const viewport = conversationViewport.value;
  if (viewport) viewport.scrollTop = viewport.scrollHeight;
  hasNewMessages.value = false;
  void markConversationRead();
}
function onTimelineScroll() {
  if (conversationViewport.value && isNearBottom(conversationViewport.value)) {
    hasNewMessages.value = false;
    void markConversationRead();
  }
}
async function markConversationRead() {
  const key = selected.value?.key;
  const latestId = readableUnread.value;
  const viewport = conversationViewport.value;
  if (!visible.value || deleteRequest.value || !key || !latestId || !viewport || !isNearBottom(viewport)
    || document.hidden || !document.hasFocus() || markingRead.has(latestId)) return;
  markingRead.add(latestId);
  try {
    await invoke('native_lan_history_mark_read', { deviceId, key, latestId });
    await loadDevices();
  } catch (e) {
    historyError.value = `更新未读消息失败：${message(e)}`;
  } finally { markingRead.delete(latestId); }
}
watch([readableUnread, deleteRequest], () => { void markConversationRead(); }, { flush: 'post' });
watch([visible, () => selected.value?.key, () => conversationRecords.value[0]?.id], async ([show, key, latest], [wasShown, oldKey, previous]) => {
  if (!show || !key || !latest) return;
  const viewport = conversationViewport.value;
  if (!wasShown || key !== oldKey || !previous || !viewport || isNearBottom(viewport)) {
    await nextTick();
    if (visible.value && selected.value?.key === key) scrollToLatest();
  } else {
    const arrivals = conversationRecords.value.findIndex(record => record.id === previous);
    if (arrivals > 0) {
      shownCount.value += arrivals;
      hasNewMessages.value = true;
    }
  }
});
async function loadDevices() {
  if (!deviceId) return;
  const request = ++deviceListRequest;
  try {
    const devices = await invoke<LanHistoryDevice[]>('native_lan_history_devices', { deviceId });
    if (request === deviceListRequest) savedDevices.value = devices;
  } catch (e) {
    if (visible.value && request === deviceListRequest) historyError.value = `读取设备记录失败：${message(e)}`;
  }
}
watch(() => snapshot.value.historyRevision, () => { void loadDevices(); });
async function loadPage(key: string, cursor: number | null, selection: number) {
  historyLoading.value = true;
  historyError.value = '';
  try {
    const page = await invoke<LanHistoryPage>('native_lan_history_page', { deviceId, key, cursor });
    if (selection !== historySelection) return;
    savedRecords.value = cursor === null ? page.records : [...savedRecords.value, ...page.records];
    nextCursor.value = page.nextCursor;
    if (cursor !== null) shownCount.value += pageSize;
    else {
      await nextTick();
      if (selection === historySelection) scrollToLatest();
    }
  } catch (e) {
    if (selection === historySelection) historyError.value = `读取会话记录失败：${message(e)}`;
  } finally {
    if (selection === historySelection) historyLoading.value = false;
  }
}
async function loadOlder() {
  const key = selected.value?.key;
  if (!key || historyLoading.value) return;
  const viewport = conversationViewport.value;
  const scrollTop = viewport?.scrollTop ?? 0;
  const height = viewport?.scrollHeight ?? 0;
  if (nextCursor.value !== null) await loadPage(key, nextCursor.value, historySelection);
  else shownCount.value += pageSize;
  await nextTick();
  if (viewport && viewport === conversationViewport.value && selected.value?.key === key) {
    viewport.scrollTop = scrollTop + viewport.scrollHeight - height;
  }
}
watch([visible, () => selected.value?.key], ([show, key]) => {
  const selection = ++historySelection;
  savedRecords.value = [];
  expandedText.clear();
  nextCursor.value = null;
  shownCount.value = pageSize;
  hasNewMessages.value = false;
  historyLoading.value = false;
  historyError.value = '';
  if (!show) return;
  if (key) void loadPage(key, null, selection);
  else void loadDevices();
}, { flush: 'sync' });
watch(visible, show => {
  if (show && deviceId && !busy.value) void discover();
  if (!show && !busy.value) nameDraft.value = null;
});
async function refresh() {
  const request = ++snapshotRequest;
  try {
    const result = await invoke<LanSnapshot>('native_lan_snapshot');
    if (request > appliedSnapshotRequest) {
      appliedSnapshotRequest = request;
      snapshot.value = result;
    }
  }
  catch (e) { error.value = message(e); }
}
async function poll() {
  if (disposed) return;
  await refresh();
  if (!disposed) timer = setTimeout(poll, visible.value || snapshot.value.running || active.value ? 1000 : 3000);
}
async function readIdentity() {
  const identity = await getDeviceIdentity();
  deviceId = identity.deviceId;
  name.value = identity.deviceInfo.deviceAlias?.trim() || identity.deviceInfo.deviceName?.trim() || 'ClipRoam';
}
async function registration() {
  if (!deviceId) await readIdentity();
  return { deviceId, name: name.value };
}
function discover() {
  discoveryRequest ??= (async () => {
    try {
      await readIdentity();
      await invoke('native_lan_prepare', { deviceId, name: name.value });
      await refresh();
    } catch (e) { error.value = message(e); }
  })().finally(() => { discoveryRequest = undefined; });
  return discoveryRequest;
}
async function editName() {
  nameDraft.value = name.value;
  await nextTick();
  nameInput.value?.focus();
  nameInput.value?.select();
}
async function saveName() {
  const label = nameDraft.value?.trim();
  if (busy.value || scanning.value || !label || label === name.value) return;
  busy.value = true;
  error.value = '';
  try {
    await discoveryRequest;
    const current = await registration();
    await invoke('native_lan_prepare', { ...current, name: label });
    try {
      await saveDeviceAlias(label);
    } catch (e) {
      await invoke('native_lan_prepare', current).catch(() => undefined);
      throw e;
    }
    name.value = label;
    nameDraft.value = null;
    showNotification({ message: '设备名称已保存', tone: 'success' });
    await refresh();
  } catch (e) { error.value = `保存设备名称失败：${message(e)}`; }
  finally { busy.value = false; }
}
async function rescan() {
  if (scanning.value) return;
  scanning.value = true;
  error.value = '';
  try {
    await discoveryRequest;
    await invoke('native_lan_prepare', await registration());
    await invoke('native_lan_rescan');
    await refresh();
  } catch (e) { error.value = `重新扫描失败：${message(e)}`; }
  finally { scanning.value = false; }
}
async function start() {
  busy.value = true; error.value = '';
  try {
    await invoke('native_lan_start', await registration()); await refresh();
    try { localStorage.setItem(preferenceKey, 'true'); } catch { /* Optional preference. */ }
  } catch (e) { error.value = message(e); }
  finally { busy.value = false; }
}
async function stop() {
  busy.value = true; error.value = '';
  try {
    await invoke('native_lan_stop');
    try { localStorage.setItem(preferenceKey, 'false'); } catch { /* Optional preference. */ }
    await refresh();
  } catch (e) { error.value = message(e); }
  finally { busy.value = false; }
}
function selectConversation(device?: Conversation) {
  if (selected.value?.key === device?.key) return;
  selected.value = device;
  connection.value = undefined;
  text.value = '';
  error.value = '';
}
function openDevice(device: Conversation) {
  selectConversation({ ...device, addresses: [] });
  if (device.addresses.length && !connecting.value) void connect(device.addresses, device.key);
}
async function connect(addresses: string[] = [target.value], expectedKey?: string) {
  if (connecting.value) return;
  const currentSelection = selected.value?.key;
  connecting.value = true;
  error.value = '';
  connection.value = undefined;
  try {
    await invoke('native_lan_prepare', await registration());
    let failure: unknown;
    for (const address of addresses) {
      if (selected.value?.key !== currentSelection) return;
      try {
        const result = await invoke<LanConnection>('native_lan_connect', { target: address });
        if (selected.value?.key !== currentSelection) return;
        const key = deviceKey(result.device.id);
        if (expectedKey && key !== expectedKey) throw new Error('地址对应的设备已更换');
        if (!expectedKey) {
          target.value = address;
          selectConversation({ key, name: result.device.name, addresses: [address] });
        }
        connection.value = result;
        await refresh();
        return;
      } catch (e) { failure = e; }
    }
    if (selected.value?.key === currentSelection && failure) throw failure;
  }
  catch (e) { error.value = `连接失败：${message(e)}`; }
  finally { connecting.value = false; }
}
async function decide(accept: boolean) {
  const request = incoming.value; if (!request) return;
  confirming.value = true;
  try { await invoke('native_lan_decide', { id: request.id, accept }); await refresh(); }
  catch (e) { error.value = message(e); }
  finally { confirming.value = false; }
}
async function sendText() {
  const destination = connection.value;
  if (!destination || !text.value) return;
  const content = text.value;
  if (textEncoder.encode(content).length > 1024 * 1024) {
    error.value = '文本最多支持 1 MiB';
    return;
  }
  const submission = ++textSubmission;
  const key = selected.value?.key;
  text.value = '';
  error.value = '';
  try {
    await invoke('native_lan_send', { connectionId: destination.connectionId, text: content, path: null });
  } catch (e) {
    if (!isDeclined(e)) {
      if (selected.value?.key === key && submission === textSubmission && !text.value) text.value = content;
      reportSendError(key, e);
    }
  } finally { await refresh(); }
}
function reportSendError(key: string | undefined, e: unknown) {
  if (selected.value?.key === key && visible.value) error.value = message(e);
  else showNotification({ message: `发送失败：${message(e)}`, tone: 'error' });
}
function isDeclined(e: unknown) {
  return ['对方已拒绝', '接收确认超时'].includes(message(e));
}
function handleFileDrop(picked: DroppedFiles): boolean {
  if (!visible.value && !incoming.value) return false;
  if (!visible.value || deleteRequest.value) {
    showNotification({ message: '请先处理当前确认窗口', tone: 'info' });
  } else if (!connection.value) {
    showNotification({ message: '请先连接要发送到的设备', tone: 'info' });
  } else {
    void sendFiles(picked);
  }
  return true;
}
function dragOver(event: DragEvent) {
  if (!isMobile.value || !event.dataTransfer?.types.includes('Files')) return;
  event.preventDefault();
  event.dataTransfer.dropEffect = connection.value ? 'copy' : 'none';
}
function dropBrowserFiles(event: DragEvent) {
  if (!isMobile.value || !event.dataTransfer?.types.includes('Files')) return;
  event.preventDefault();
  const files = Array.from(event.dataTransfer.files);
  if (files.length) handleFileDrop({ files });
}
async function sendFiles(dropped?: DroppedFiles) {
  if (!connection.value || (!dropped && pickingFiles.value)) return;
  const connectionId = connection.value.connectionId;
  const key = selected.value?.key;
  error.value = '';
  const staged: string[] = [];
  const tasks: Promise<void>[] = [];
  function launch(path: string) {
    tasks.push(invoke('native_lan_send', { connectionId, path, text: null })
      .then(() => undefined)
      .catch(e => {
        if (message(e) !== '已取消传输' && !isDeclined(e)) reportSendError(key, e);
      })
      .finally(refresh));
  }
  try {
    const picked = await (async () => {
      if (dropped) return typeof dropped === 'function' ? dropped(fileDropLifetime.signal) : dropped;
      pickingFiles.value = true;
      try { return await native.pickFiles(FilePickerMode.File, 'lan'); }
      finally { pickingFiles.value = false; }
    })();
    const { appDir } = await native.getPaths();
    const importedRoot = `${appDir}/histories/lan/files/picked/`;
    for (const path of picked.paths ?? []) {
      if (path.startsWith(importedRoot)) {
        const directory = path.slice(importedRoot.length).split('/')[0];
        if (directory) staged.push(`${importedRoot}${directory}`);
      }
      launch(path);
    }
    for (const file of picked.files ?? []) {
      if (file.size > 20 * 1024 ** 3) {
        reportSendError(key, `${file.name} 超过单文件 20 GiB 上限`);
        continue;
      }
      try {
        await native.createDirectory(`${appDir}/lan/outbox`);
        const folder = await native.createDirectory(`${appDir}/lan/outbox`, crypto.randomUUID());
        const path = `${folder}/${file.name.replace(/[\\/:*?"<>|\x00-\x1f]/g, '_')}`;
        staged.push(folder);
        if (!file.size) await native.writeFile(path, new Uint8Array(), false);
        for (let offset = 0; offset < file.size; offset += 1024 * 1024) {
          await native.writeFile(path, new Uint8Array(await file.slice(offset, offset + 1024 * 1024).arrayBuffer()), offset > 0);
        }
        launch(path);
      } catch (e) { reportSendError(key, `${file.name}：${message(e)}`); }
    }
  } catch (e) { reportSendError(key, e); }
  finally {
    await Promise.all(tasks);
    for (const path of new Set(staged)) await native.removeFile(path).catch(() => undefined);
  }
}
async function cancelTransfer(record: LanRecord) {
  if (cancelling.has(record.id)) return;
  cancelling.add(record.id);
  try { await invoke('native_lan_cancel', { id: record.id }); }
  catch (e) { error.value = message(e); }
  finally { await refresh(); cancelling.delete(record.id); }
}
async function reveal(record: LanRecord) {
  if (!record.path) return;
  try {
    if (!(await native.statFiles([record.path]))[0]) throw new Error('文件已移动或删除');
    await revealItemInDir(record.path);
  } catch (e) { error.value = `打开所在目录失败：${message(e)}`; }
}
async function deleteMessage() {
  const request = deleteRequest.value;
  if (!request || deleting.value) return;
  deleting.value = true;
  try {
    await invoke('native_lan_history_delete', { deviceId, key: request.key, id: request.record.id });
    deleteRequest.value = undefined;
    expandedText.delete(request.record.id);
    if (selected.value?.key === request.key) {
      const selection = ++historySelection;
      shownCount.value = pageSize;
      await refresh();
      await loadPage(request.key, null, selection);
    }
  } catch (e) {
    deleteRequest.value = undefined;
    error.value = `删除消息失败：${message(e)}`;
  } finally { deleting.value = false; }
}
async function copy(content: string) {
  try { await native.writeClipboard({ kind: 'text', text: content }, false); showNotification({ message: '已复制', tone: 'success' }); }
  catch (e) { error.value = message(e); }
}
async function copyRecord(record: LanRecord) {
  try { await copy(await readText(record)); }
  catch (e) { error.value = message(e); }
}
async function readText(record: LanRecord) {
  const expanded = expandedText.get(record.id);
  if (expanded !== undefined) return expanded;
  if (hasFullText(record)) return record.text ?? '';
  return invoke<string>('native_lan_history_text', { deviceId, key: recordKey(record), id: record.id });
}
async function expandText(record: LanRecord) {
  try { expandedText.set(record.id, await readText(record)); }
  catch (e) { error.value = message(e); }
}
function hasFullText(record: LanRecord) {
  return record.text != null && textEncoder.encode(record.text).length === record.size;
}
function canReadText(record: LanRecord) {
  return record.text != null && (hasFullText(record) || canDelete(record));
}
function canSave(record: LanRecord) {
  return record.direction === 'receive' && (Boolean(record.path)
    || (record.kind === 'text' && record.status === 'completed' && canReadText(record)));
}
async function save(record: LanRecord) {
  if (!canSave(record) || exportBusy.value) return;
  exportBusy.value = record.id;
  let staged: string | undefined;
  try {
    const destination = await native.selectSaveTarget(true, record.name);
    if (!destination) return;
    const name = destination.kind === 'documentTree' ? record.name : undefined;
    if (record.path) {
      await native.copyFile(record.path, destination.value, name);
    } else {
      const bytes = textEncoder.encode(await readText(record));
      if (destination.kind === 'path') {
        await native.writeFile(destination.value, bytes, false);
      } else {
        const { appDir } = await native.getPaths();
        staged = `${appDir}/lan/outbox/${crypto.randomUUID()}.txt`;
        await native.writeFile(staged, bytes, false);
        await native.copyFile(staged, destination.value, name);
      }
    }
    showNotification({ message: '已保存', tone: 'success' });
  } catch (e) { error.value = message(e); }
  finally {
    if (staged) await native.removeFile(staged).catch(() => undefined);
    exportBusy.value = '';
  }
}
onMounted(async () => {
  window.addEventListener('focus', markConversationRead);
  document.addEventListener('visibilitychange', markConversationRead);
  try { await readIdentity(); }
  catch (e) { error.value = message(e); }
  await Promise.all([loadDevices(), refresh()]);
  let autoStart = false;
  try { autoStart = localStorage.getItem(preferenceKey) === 'true'; } catch { /* Optional preference. */ }
  if (disposed) return;
  if (autoStart && !snapshot.value.running) await start();
  else if (visible.value) await discover();
  if (!disposed) void poll();
});
onBeforeUnmount(() => {
  disposed = true;
  fileDropLifetime.abort();
  window.removeEventListener('focus', markConversationRead);
  document.removeEventListener('visibilitychange', markConversationRead);
  if (timer) clearTimeout(timer);
});
</script>

<template>
  <SModal :show="visible" title="局域网传输" width="760px" @update:show="visible = $event">
    <div class="lan-content" @dragover="dragOver" @drop="dropBrowserFiles">
      <section v-if="incoming" class="incoming-inline" aria-label="接收请求">
        <div class="incoming-summary">
          <strong>{{ incoming.offer.sender }} 请求发送{{ incoming.offer.kind === 'text' ? '文本' : '文件' }}</strong>
          <span class="hint">{{ incoming.offer.kind === 'file' ? incoming.offer.name + ' · ' : '' }}{{ bytes(incoming.offer.size) }}</span>
          <span v-if="snapshot.incoming.length > 1" class="hint">还有 {{ snapshot.incoming.length - 1 }} 个待确认请求</span>
        </div>
        <div class="row wrap">
          <SButton size="small" :disabled="confirming" @click="decide(false)">拒绝</SButton>
          <SButton size="small" type="primary" :disabled="confirming" @click="decide(true)">确认接收</SButton>
        </div>
      </section>
      <template v-if="!selected">
        <section class="local-card">
          <div class="local-overview">
            <div class="local-identity">
              <span class="local-icon"><Radio :size="20" aria-hidden="true" /></span>
              <div class="local-name">
                <span class="hint">本机设备</span>
                <div v-if="nameDraft === null" class="local-name-row">
                  <strong>{{ name }}</strong>
                  <SButton class="local-edit" size="small" text aria-label="修改名称" title="修改名称" :disabled="busy || scanning || !name" @click="editName">
                    <Pencil :size="15" aria-hidden="true" />
                  </SButton>
                </div>
              </div>
            </div>
            <SButton :type="snapshot.running ? 'default' : 'primary'" :disabled="busy" @click="snapshot.running ? stop() : start()">
              {{ snapshot.running ? '关闭接收' : '开启接收' }}
            </SButton>
          </div>
          <form v-if="nameDraft !== null" class="local-editor" @submit.prevent="saveName" @keydown.esc.stop.prevent="!busy && (nameDraft = null)">
            <input ref="nameInput" v-model="nameDraft" aria-label="设备名称" maxlength="80" :disabled="busy" />
            <div class="row wrap">
              <SButton size="small" type="primary" :disabled="busy || scanning || !nameDraft.trim() || nameDraft.trim() === name" @click="saveName">保存名称</SButton>
              <SButton size="small" :disabled="busy" @click="nameDraft = null">取消</SButton>
            </div>
          </form>
          <div class="local-addresses">
            <span class="hint">本机地址</span>
            <div v-if="snapshot.addresses.length" class="address-list">
              <SButton v-for="address in snapshot.addresses" :key="address" class="address-copy" size="small" :aria-label="`复制本机地址 ${address}`" @click="copy(address)">
                {{ address }}<Copy :size="13" aria-hidden="true" />
              </SButton>
            </div>
            <p v-else class="hint">未找到可用的 IPv4 地址，请检查网络连接。</p>
          </div>
          <p v-if="!snapshot.running" class="hint">接收已关闭，仍可查找设备和发送。</p>
          <p v-if="active" class="hint" role="status">有传输任务</p>
        </section>
        <section class="lan-section">
          <div class="row between">
            <strong>扫描到的设备</strong>
            <SButton size="small" :loading="scanning" :disabled="busy || !name" @click="rescan"><RefreshCw v-if="!scanning" :size="14" aria-hidden="true" />重新扫描</SButton>
          </div>
          <p v-if="snapshot.discoveryError" class="hint">{{ snapshot.discoveryError }}</p>
          <p v-else-if="!nearby.size" class="hint">正在查找附近设备。请在对方的 ClipRoam 中开启接收。</p>
          <ul v-if="nearby.size" class="peer-list" role="list">
            <li v-for="device in nearby.values()" :key="device.key">
              <SButton class="peer-button" block @click="openDevice(device)">
                <Radio :size="18" aria-hidden="true" />
                <span class="peer-details"><strong>{{ device.name }}</strong><span class="hint">{{ device.addresses.join(' · ') }}</span></span>
                <LanUnreadBadge class="peer-unread" :count="historyDevicesByKey.get(device.key)?.unread ?? 0" />
                <ChevronRight class="peer-chevron" :size="16" aria-hidden="true" />
              </SButton>
            </li>
          </ul>
          <details class="manual">
            <summary>手动连接</summary>
            <form class="row" @submit.prevent="connect()">
              <input v-model="target" aria-label="对方 IP 和端口" placeholder="192.168.1.10:53319" :disabled="connecting" />
              <SButton :disabled="connecting || !target.trim()" @click="connect()">{{ connecting ? '连接中…' : '连接' }}</SButton>
            </form>
          </details>
        </section>
        <section v-if="pastDevices.length" class="lan-section">
          <strong>曾传输的设备</strong>
          <ul class="peer-list" role="list">
            <li v-for="device in pastDevices" :key="device.key">
              <SButton class="peer-button" block @click="openDevice(device)">
                <History :size="18" aria-hidden="true" />
                <span class="peer-details"><strong>{{ device.name }}</strong><span class="hint">{{ isLegacy(device) ? '旧版记录' : '离线' }}</span></span>
                <LanUnreadBadge class="peer-unread" :count="historyDevicesByKey.get(device.key)?.unread ?? 0" />
                <ChevronRight class="peer-chevron" :size="16" aria-hidden="true" />
              </SButton>
            </li>
          </ul>
        </section>
      </template>
      <template v-else>
        <section class="conversation-header">
          <SButton class="back-button" text @click="selectConversation()"><ArrowLeft :size="16" aria-hidden="true" />设备列表<LanUnreadBadge :count="unreadTotal" /></SButton>
          <div class="row between">
            <div class="peer-details">
              <h3>{{ connection?.device.name ?? nearby.get(selected.key)?.name ?? selected.name }}</h3>
              <p v-if="connection" class="hint">已连接</p>
              <p v-else-if="connecting" class="hint" role="status">正在连接…</p>
              <p v-else-if="isLegacy(selected)" class="hint">旧版只记录了发送者名称。</p>
              <p v-else-if="!selectedAddresses.length" class="hint">设备离线</p>
              <p v-else class="hint">{{ selectedAddresses.join(' · ') }}</p>
            </div>
            <SButton
              v-if="selectedAddresses.length && !isLegacy(selected)"
              :disabled="connecting"
              @click="connect(selectedAddresses, selected.key)"
            >{{ connection ? '重新连接' : '连接' }}</SButton>
          </div>
        </section>
        <p v-if="historyLoading && !conversationRecords.length" class="hint" role="status">正在读取记录…</p>
        <p v-else-if="!historyError && !conversationRecords.length" class="hint empty-records">暂无聊天或文件传输记录</p>
        <section v-if="conversationRecords.length" ref="conversationViewport" class="conversation-records" tabindex="0" aria-label="聊天和文件传输记录" @scroll.passive="onTimelineScroll">
          <SButton v-if="nextCursor !== null || shownCount < conversationRecords.length" block :disabled="historyLoading" @click="loadOlder">加载更早的记录</SButton>
          <article v-for="record in visibleRecords" :key="record.id" class="record" :class="{ 'sent-record': record.direction === 'send' }" :data-status="record.status">
            <div class="row between wrap hint">
              <div class="record-meta">
                <strong class="record-direction">
                  <ArrowUpRight v-if="record.direction === 'send'" :size="14" aria-hidden="true" />
                  <ArrowDownLeft v-else :size="14" aria-hidden="true" />
                  {{ record.direction === 'send' ? '发送' : '收到' }}
                </strong>
                <time>{{ timestamp.format(record.createdAt) }}</time>
              </div>
              <span class="record-status" :class="{ 'record-status-marked': transferStatus[record.status].icon }">
                <component :is="transferStatus[record.status].icon" v-if="transferStatus[record.status].icon" :size="13" aria-hidden="true" />
                {{ transferStatus[record.status].label }}
              </span>
            </div>
            <pre v-if="record.kind === 'text' && record.text != null">{{ expandedText.get(record.id) ?? record.text }}</pre>
            <div v-else class="row record-file">
              <File v-if="record.kind === 'file'" :size="17" aria-hidden="true" />
              <strong>{{ record.name }}</strong>
              <span class="hint">{{ bytes(record.size) }}</span>
            </div>
            <template v-if="record.status === 'transferring'">
              <progress :max="record.size || 1" :value="record.transferred" />
              <span class="hint">{{ bytes(record.transferred) }} / {{ bytes(record.size) }}</span>
            </template>
            <p v-if="record.error" class="lan-error">{{ record.error }}</p>
            <div v-if="record.path || record.text != null || canDelete(record) || snapshot.cancellable.includes(record.id)" class="row wrap">
              <template v-if="record.kind === 'text'">
                <SButton v-if="canReadText(record) && !hasFullText(record) && !expandedText.has(record.id)" size="small" text @click="expandText(record)">查看全文</SButton>
                <SButton v-if="canReadText(record)" size="small" text @click="copyRecord(record)"><Copy :size="14" aria-hidden="true" />复制文本</SButton>
              </template>
              <SButton v-if="canSave(record)" size="small" text :disabled="Boolean(exportBusy)" @click="save(record)"><Download :size="14" aria-hidden="true" />另存为</SButton>
              <SButton v-if="record.kind === 'file' && record.status === 'completed' && record.path && !isMobile" size="small" text @click="reveal(record)"><FolderOpen :size="14" aria-hidden="true" />打开所在目录</SButton>
              <SButton v-if="snapshot.cancellable.includes(record.id)" size="small" text :disabled="cancelling.has(record.id)" @click="cancelTransfer(record)">取消传输</SButton>
              <SButton v-if="canDelete(record)" size="small" text @click="deleteRequest = { key: selected.key, record }"><Trash2 :size="14" aria-hidden="true" />删除消息</SButton>
            </div>
          </article>
        </section>
        <SButton v-if="hasNewMessages" size="small" class="jump-latest" @click="scrollToLatest">查看新消息</SButton>
        <section v-if="connection" class="composer">
          <textarea v-model="text" maxlength="250000" rows="3" aria-label="要发送的文本" placeholder="输入要发送的文本" />
          <div class="row wrap">
            <SButton :disabled="pickingFiles" @click="sendFiles()"><FileUp :size="15" aria-hidden="true" />选择并发送文件</SButton>
            <SButton type="primary" :disabled="!text" @click="sendText"><Send :size="15" aria-hidden="true" />发送文本</SButton>
            <span v-if="!isMobile" class="hint">也可直接拖入文件</span>
          </div>
        </section>
      </template>
      <p v-if="historyError" class="lan-error" role="alert">{{ historyError }}</p>
      <p v-if="error" class="lan-error" role="alert">{{ error }}</p>
    </div>
  </SModal>
  <SModal nested :show="Boolean(incoming) && !visible" title="接收局域网传输" width="480px" :closable="false" :mask-closable="false" :close-on-esc="false">
    <div v-if="incoming" class="lan-content">
      <p><strong>{{ incoming.offer.sender }}</strong>（{{ incoming.address }}）请求发送：</p>
      <p>{{ incoming.offer.kind === 'text' ? '文本' : incoming.offer.name }} · {{ bytes(incoming.offer.size) }}</p>
      <p class="hint">接受后将保存到本机。请求在 2 分钟后过期。</p>
    </div>
    <template #footer><SButton :disabled="confirming" @click="decide(false)">拒绝</SButton><SButton type="primary" :disabled="confirming" @click="decide(true)">确认接收</SButton></template>
  </SModal>
  <SModal nested :show="Boolean(deleteRequest)" title="删除消息" width="420px" :closable="!deleting" :mask-closable="!deleting" :close-on-esc="!deleting" @update:show="!$event && (deleteRequest = undefined)">
    <p v-if="deleteRequest?.record.kind === 'file' && deleteRequest.record.direction === 'receive' && deleteRequest.record.path">删除这条文件消息和本机保存的文件？对方设备上的副本会保留。</p>
    <p v-else-if="deleteRequest?.record.kind === 'file' && deleteRequest.record.direction === 'send'">删除这条文件消息的本机记录？原文件会保留。</p>
    <p v-else-if="deleteRequest?.record.kind === 'file'">删除这条文件消息的本机记录？</p>
    <p v-else>删除这条消息的本机记录和正文？对方设备上的副本会保留。</p>
    <template #footer>
      <SButton :disabled="deleting" @click="deleteRequest = undefined">取消</SButton>
      <SButton type="error" :loading="deleting" @click="deleteMessage">删除</SButton>
    </template>
  </SModal>
</template>

<style scoped>
.lan-content, .lan-section, .local-card, .conversation-header, .conversation-records, .composer, .record, .field { display: flex; flex-direction: column; gap: 12px; min-width: 0; }
.lan-content { font-size: 14px; line-height: 1.6; }
.lan-content p { margin: 0; overflow-wrap: anywhere; }
.lan-section { padding: 12px 0; }
.incoming-inline { display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 8px 12px; padding: 10px 12px; border: 1px solid var(--sui-border); border-radius: 8px; background: var(--sui-bg-subtle); }
.incoming-summary { display: grid; gap: 2px; min-width: 0; overflow-wrap: anywhere; }
.local-card { gap: 10px; padding: 14px; background: var(--sui-bg-subtle); border: 1px solid var(--sui-border); border-radius: 12px; }
.local-overview { display: grid; grid-template-columns: minmax(0, 1fr) auto; align-items: center; gap: 12px; }
.local-identity { display: flex; align-items: center; gap: 10px; min-width: 0; }
.local-icon { display: grid; place-items: center; flex: none; width: 38px; height: 38px; border-radius: 10px; color: var(--sui-primary); background: color-mix(in srgb, var(--sui-primary) 12%, transparent); }
.local-name { display: grid; gap: 1px; min-width: 0; line-height: 1.3; }
.local-name-row { display: flex; align-items: center; gap: 4px; min-width: 0; }
.local-name-row strong { font-size: 16px; overflow-wrap: anywhere; }
.local-name .local-edit { flex: none; width: 28px; padding: 0; }
.local-editor { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
.local-editor input { flex: 1 1 12rem; padding: 6px 10px; }
.local-addresses { display: flex; align-items: baseline; flex-wrap: wrap; gap: 6px 12px; padding-top: 10px; border-top: 1px solid var(--sui-border); }
.address-list { display: flex; flex-wrap: wrap; gap: 6px; min-width: 0; }
.address-copy { font-variant-numeric: tabular-nums; }
.row { display: flex; align-items: center; gap: 10px; min-width: 0; }
.between { justify-content: space-between; }
.wrap { flex-wrap: wrap; }
.hint { color: var(--sui-fg-secondary); font-size: 12px; }
.peer-list { display: grid; gap: 8px; margin: 0; padding: 0; list-style: none; }
.peer-list li { min-width: 0; }
.peer-list .peer-button { justify-content: flex-start; gap: 10px; padding: 8px 12px; text-align: start; }
.peer-button svg { flex-shrink: 0; }
.peer-details { display: grid; gap: 2px; min-width: 0; white-space: normal; overflow-wrap: anywhere; }
.peer-chevron { margin-inline-start: auto; }
.peer-unread { margin-inline-start: auto; }
.peer-unread + .peer-chevron { margin-inline-start: 0; }
.manual summary { cursor: pointer; color: var(--sui-fg-secondary); }
.manual[open] form { margin-top: 8px; }
.back-button { align-self: flex-start; }
.conversation-header h3 { margin: 0; font-size: 18px; }
.empty-records { padding: 20px 0; text-align: center; }
.conversation-records { max-height: min(42vh, 420px); overflow-y: auto; overscroll-behavior: contain; }
.conversation-records > * { flex-shrink: 0; }
.jump-latest { align-self: flex-end; }
.composer { align-items: flex-start; padding-block: 12px 4px; border-top: 1px solid var(--sui-border); }
input, textarea { box-sizing: border-box; width: 100%; min-width: 0; border: 1px solid var(--sui-border, #ccc); border-radius: 8px; padding: 10px 12px; color: inherit; background: var(--sui-bg, transparent); font: inherit; }
textarea { resize: vertical; }
.lan-error { color: var(--sui-error, #c33); overflow-wrap: anywhere; }
.record {
  align-self: flex-start;
  box-sizing: border-box;
  inline-size: fit-content;
  min-inline-size: min(13rem, 88%);
  max-inline-size: 88%;
  padding: 10px 12px;
  border: 1px solid var(--sui-border);
  border-radius: 12px;
  border-start-start-radius: 4px;
  background: var(--sui-bg-secondary, rgba(128,128,128,.06));
}
.record.sent-record {
  align-self: flex-end;
  border-color: color-mix(in srgb, var(--sui-primary) 35%, var(--sui-border));
  border-start-start-radius: 12px;
  border-start-end-radius: 4px;
  background: color-mix(in srgb, var(--sui-primary) 14%, var(--sui-bg));
}
.record-meta { display: flex; align-items: center; flex-wrap: wrap; column-gap: 8px; }
.record-direction { display: inline-flex; align-items: center; gap: 3px; color: var(--sui-fg); }
.record[data-status="failed"] { --record-status-color: var(--sui-error-strong); }
.record[data-status="rejected"] { --record-status-color: var(--sui-warning-fg); }
.record[data-status="expired"] { --record-status-color: #c4b5fd; }
.record[data-status="cancelled"] { --record-status-color: #94a3b8; }
.record:is([data-status="failed"], [data-status="rejected"], [data-status="expired"], [data-status="cancelled"]) {
  background: color-mix(in srgb, var(--record-status-color) 11%, var(--sui-bg-page));
  border-color: color-mix(in srgb, var(--record-status-color) 36%, var(--sui-border));
}
.record-status { white-space: nowrap; }
.record-status-marked {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 1px 7px;
  border-radius: 999px;
  color: var(--record-status-color);
  background: color-mix(in srgb, var(--record-status-color) 14%, transparent);
  font-weight: 600;
}
.sent-record .record-direction svg { color: var(--sui-primary); }
.record-file { flex-wrap: wrap; overflow-wrap: anywhere; }
progress { width: 100%; }
pre { white-space: pre-wrap; overflow-wrap: anywhere; max-height: 180px; overflow: auto; margin: 0; font: inherit; }
@media (max-width: 600px) { .between { flex-wrap: wrap; } }
</style>
