<script setup lang="ts">
import { appName } from "@cliproam/ui/branding";
import {
  iosShortcutsAvailable, iosShortcutsReady, iosShortcutsError, reconfigureIosShortcuts,
  iosUsesShortcutAutomations, iosSmsTemplateAvailable, iosShortcutsOpening, iosShortcutsOpenError, openIosShortcuts,
} from "../shortcuts/iosShortcuts";

defineProps<{ currentUsername: string }>();
</script>

<template>
  <SCard class="ios-shortcuts-card" v-if="iosShortcutsAvailable" title="自动同步">
    <SButton type="primary" :loading="iosShortcutsOpening === 'app'"
      :disabled="iosShortcutsOpening !== null" @click="openIosShortcuts('app')">打开系统快捷指令</SButton>
    <p v-if="iosShortcutsOpenError" class="settings-section-desc" role="alert">{{ iosShortcutsOpenError }}</p>
    <section class="shortcut-automation">
      <h3>短信自动同步</h3>
      <SButton v-if="iosSmsTemplateAvailable" :loading="iosShortcutsOpening === 'template'"
        :disabled="iosShortcutsOpening !== null" @click="openIosShortcuts('template')">快速添加短信自动同步</SButton>
      <p v-if="iosUsesShortcutAutomations" class="settings-section-desc">在系统“快捷指令”中新建快捷指令，添加“同步文本到 {{ appName }}”。在编辑器的“自动化”中添加“信息”触发条件，将系统提供的信息正文填入“文本”参数。</p>
      <p v-else class="settings-section-desc">在系统“快捷指令”中创建“收到信息”自动化，选择“立即运行”，添加“同步文本到 {{ appName }}”，将“文本”设为“快捷指令输入”（信息正文）。</p>
      <p class="settings-section-desc">按发件人或关键词设置接收范围，匹配的短信正文会同步到同账号设备的剪贴板历史。</p>
    </section>
    <section v-if="iosUsesShortcutAutomations" class="shortcut-automation">
      <h3>通知自动同步</h3>
      <p class="settings-section-desc">新建快捷指令，添加“同步通知到 {{ appName }}”。在编辑器的“自动化”中选择“通知”和来源 App，可按标题或正文筛选。</p>
      <p class="settings-section-desc">将系统提供的通知标题、副标题或正文填入对应参数。收到匹配的新通知后，已填写的内容会同步到同账号设备的剪贴板历史。</p>
    </section>
    <p v-if="iosUsesShortcutAutomations" class="settings-section-desc">检查触发条件后启用自动化。需要自动运行时，关闭“运行前确认”并完成首次运行授权。</p>
    <p v-if="iosShortcutsError" class="settings-section-desc" role="alert">快捷指令配置失败：{{ iosShortcutsError }}</p>
    <p v-else class="settings-section-desc" role="status">{{ iosShortcutsReady ? '账号已就绪，可在快捷指令中使用。' : `请先登录 ${appName}，登录后自动配置。` }}</p>
    <p class="settings-section-desc">快捷指令还提供“同步文件到 {{ appName }}”，可上传多文件及文件夹，图片可作为普通文件上传。</p>
    <p class="settings-section-desc">使用仅允许上传的独立凭证，保存在 iOS Keychain；不会读取短信列表。首次运行请解锁手机并完成系统授权，断网或凭证失效时会报告失败。</p>
    <SButton :disabled="!currentUsername || (!iosShortcutsReady && !iosShortcutsError)" @click="reconfigureIosShortcuts">重新配置</SButton>
  </SCard>
</template>

<style scoped>
.ios-shortcuts-card :deep(.s-card-body) { display: grid; gap: 12px; }
.shortcut-automation { display: grid; gap: 6px; }
.shortcut-automation h3 { margin: 0; font-size: 14px; font-weight: 600; }
.settings-section-desc { margin: 0; color: var(--sui-fg-secondary); font-size: 14px; line-height: 1.6; overflow-wrap: anywhere; }
</style>
