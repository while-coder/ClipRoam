<script setup lang="ts">
defineProps<{ count: number }>();
</script>

<template>
  <span v-if="count > 0" class="lan-unread-badge" role="img" :aria-label="`${count} 条未读消息`" :title="`${count} 条未读消息`">
    {{ count > 99 ? '99+' : count }}
  </span>
</template>

<style scoped>
.lan-unread-badge {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  box-sizing: border-box;
  min-width: 17px;
  height: 17px;
  padding-inline: 4px;
  border-radius: 999px;
  color: #fff;
  background: #dc2626;
  font-size: 11px;
  font-weight: 600;
  line-height: 1;
  font-variant-numeric: tabular-nums;
}
</style>
