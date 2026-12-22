<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import type { DiagnosticMode } from '../../bindings'
import { useFoldfinDiagnostics } from '../../composables/useFoldfinDiagnostics'

const { t } = useI18n()
const toast = useToast()
const { status, busy, failed, refresh, save } = useFoldfinDiagnostics()
const clearing = ref(false)
const modes = computed(() =>
  (['normal', 'detailed', 'research'] as const).map((value) => ({
    value,
    label: t('foldfinReport.' + value),
  })),
)
let timer: ReturnType<typeof setInterval>
onMounted(() => {
  void refresh()
  timer = setInterval(() => {
    if (!document.hidden && !failed.value) void refresh()
  }, 10000)
})
onUnmounted(() => clearInterval(timer))

async function report() {
  const result = await save()
  if (result === 'saved') toast.add({ title: t('foldfinReport.saved'), color: 'success' })
  if (result === 'failed') toast.add({ title: t('settings.logsExportFailed'), color: 'error' })
}
</script>
<template>
  <div class="flex flex-col gap-3">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="flex items-center gap-2">
        <UIcon name="i-lucide-activity" class="size-5 text-primary" />
        <span class="font-medium">Foldfin</span>
      </div>
      <USelect
        v-if="status"
        :model-value="status.mode"
        :items="modes"
        value-key="value"
        size="sm"
        :aria-label="t('foldfinReport.mode')"
        :disabled="busy"
        @update:model-value="(value: DiagnosticMode) => refresh(value)"
      />
    </div>
    <div v-if="failed" class="flex items-center gap-2">
      <span class="text-xs">{{ t('foldfinReport.unavailable') }}</span>
      <UButton
        size="sm"
        variant="outline"
        icon="i-lucide-refresh-cw"
        :aria-label="t('foldfinReport.retry')"
        @click="refresh()"
      />
    </div>
    <template v-if="status">
      <p class="text-sm">{{ t('foldfinReport.' + status.mode + 'Hint') }}</p>
      <UAlert
        v-if="status.reconnect_required"
        color="warning"
        variant="soft"
        :title="t('foldfinReport.reconnect')"
      />
      <p class="text-xs text-[var(--ui-text-muted)]">{{ t('foldfinReport.privacy') }}</p>
      <div
        class="flex flex-wrap items-center gap-2 text-xs tabular-nums text-[var(--ui-text-muted)]"
      >
        <span>{{
          t('foldfinReport.history', { samples: status.samples, events: status.events })
        }}</span>
        <UButton
          size="xs"
          color="neutral"
          variant="ghost"
          icon="i-lucide-trash-2"
          :label="t('foldfinReport.clear')"
          :disabled="busy || !(status.events || status.samples)"
          @click="clearing = !clearing"
        />
      </div>
      <div v-if="clearing" class="flex flex-wrap items-center gap-2">
        <UButton
          color="error"
          variant="soft"
          size="sm"
          :label="t('foldfinReport.confirm')"
          @click="
            clearing = false;
            refresh(null, true)
          "
        />
        <UButton
          color="neutral"
          variant="ghost"
          size="sm"
          :label="t('foldfinReport.cancel')"
          @click="clearing = false"
        />
      </div>
      <UButton
        block
        variant="soft"
        icon="i-lucide-file-down"
        :disabled="busy || !(status.events || status.samples)"
        :label="t('foldfinReport.report')"
        @click="report"
      />
    </template>
  </div>
  <USeparator class="my-1" />
</template>
