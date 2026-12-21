<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount } from 'vue'
import { useI18n } from 'vue-i18n'
import { useSettingsStore } from '../stores/settingsStore'
import { useTunnelOwner } from '../composables/useTunnelOwner'

// Mounted only on Linux. Uses the selected owner, not the connection phase:
// losing the service never makes this client a standalone owner.
const { t } = useI18n()
const settings = useSettingsStore()
const { owner, refresh, lockedOut } = useTunnelOwner()
const label = computed(() => {
  switch (owner.value?.kind) {
    case 'service':
      return t('settings.modeService')
    case 'service_unavailable':
      // Refused, not broken: the service is there and running, and this user may not use it.
      return t(lockedOut() ? 'settings.modeServiceNoAccess' : 'settings.modeServiceUnavailable')
    case 'in_process':
      return t('settings.modeStandalone')
    default:
      return t('settings.serviceChecking')
  }
})
const unavailable = computed(() => owner.value?.kind === 'service_unavailable')
function refreshOwner() {
  void refresh()
  if (settings.settingsReady && !settings.settingsError)
    void settings.reloadOwnerSettings().catch(() => {})
}
onMounted(() => {
  refreshOwner()
  window.addEventListener('focus', refreshOwner)
})
onBeforeUnmount(() => window.removeEventListener('focus', refreshOwner))
</script>

<template>
  <div class="flex items-center justify-center gap-2 text-xs text-(--ui-text-muted)" role="status">
    <UIcon
      :name="owner?.kind === 'in_process' ? 'i-lucide-app-window' : 'i-lucide-server'"
      :class="['size-4 shrink-0', { 'text-(--ui-warning)': unavailable }]"
    />
    <span>{{ label }}</span>
  </div>
  <!-- What to do about it, where the user is looking: the status below cannot say anything else. -->
  <UAlert
    v-if="lockedOut()"
    color="warning"
    variant="soft"
    icon="i-lucide-shield-alert"
    :title="t('settings.serviceLockedOut')"
    :description="t('settings.serviceLockedOutDetail')"
    class="w-full max-w-sm text-left"
  />
  <!-- With the socket refused, the settings failing to load is the same fact again, as raw JSON. -->
  <div v-else-if="settings.settingsError" class="text-xs text-(--ui-error)" role="alert">
    {{ settings.settingsError }}
    <UButton
      size="xs"
      variant="ghost"
      icon="i-lucide-refresh-cw"
      :label="t('settings.reloadSettings')"
      @click="settings.reloadOwnerSettings().catch(() => {})"
    />
  </div>
</template>
