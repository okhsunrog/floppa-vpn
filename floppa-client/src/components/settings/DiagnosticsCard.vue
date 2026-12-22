<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import type { LogProfile } from '../../bindings'
import { commands, type Overview } from '../../bindings'
import { useLogConfig, type LogNotice } from '../../composables/useLogConfig'

const { t, te } = useI18n()
const toast = useToast()

const showAdvanced = ref(false)

const profileOptions = [
  { label: 'Normal', value: 'normal' as LogProfile },
  { label: 'Verbose', value: 'verbose' as LogProfile },
]

/** The one place a log-config event becomes a toast. */
function notify(notice: LogNotice) {
  switch (notice.kind) {
    case 'load_failed':
      toast.add({
        title: t('settings.logConfigLoadFailed'),
        description: notice.detail,
        color: 'error',
      })
      break
    case 'save_failed':
      toast.add({ title: t('settings.logConfigSaveFailed'), color: 'error' })
      break
    case 'capture_failed':
      toast.add({
        title: t('settings.logCaptureFailed'),
        description: notice.detail,
        color: 'error',
      })
      break
    case 'export_failed':
      toast.add({ title: t('settings.logsExportFailed'), color: 'error' })
      break
    case 'exported':
      toast.add({ title: t('settings.logsExported'), color: 'success' })
      break
  }
}

const {
  logConfig,
  captureStatus,
  customFilterInput,
  saving,
  captureBusy,
  exporting,
  load,
  setProfile,
  applyCustomFilter,
  setCustomFilterEnabled,
  clearCustomFilter,
  toggleCapture,
  exportLogs,
} = useLogConfig(notify)

const history = ref<Overview>()
const includeLogs = ref(false)
const busy = ref(false)
const unavailable = ref(false)

function describe(code: string) {
  const key = 'diagnosticHistory.terms.' + code
  return te(key) ? t(key) : code.replaceAll('_', ' ')
}

async function refresh(mark = false) {
  if (busy.value) return
  busy.value = true
  try {
    if (mark) await commands.markIncident()
    const reply = await commands.diagnosticHistory()
    unavailable.value = reply.status === 'error'
    if (reply.status === 'ok') history.value = reply.data
  } catch {
    unavailable.value = true
  } finally {
    busy.value = false
  }
}
async function save() {
  const attach =
    includeLogs.value && !captureStatus.value.active && !!captureStatus.value.capture_id
  includeLogs.value = false
  await exportLogs(attach)
}
onMounted(() => {
  void load()
  void refresh()
})
</script>

<template>
  <UCard class="mt-4">
    <template #header>
      <div class="flex items-center gap-2">
        <UIcon name="i-lucide-stethoscope" class="size-5" />
        <span class="font-semibold">{{ t('settings.diagnostics') }}</span>
      </div>
    </template>

    <p class="text-sm text-[var(--ui-text-muted)] mb-4">
      {{ t('diagnosticHistory.description') }}
    </p>

    <div class="flex flex-col gap-4">
      <div class="flex flex-wrap items-center gap-2">
        <UButton
          icon="i-lucide-bookmark"
          color="neutral"
          variant="outline"
          :label="t('diagnosticHistory.mark')"
          :disabled="busy"
          @click="refresh(true)"
        />
        <UButton
          icon="i-lucide-download"
          :label="t('diagnosticHistory.save')"
          :loading="exporting"
          @click="save"
        />
      </div>
      <UAlert
        v-if="unavailable || history?.service_missing"
        color="warning"
        variant="soft"
        :title="t('diagnosticHistory.missing')"
      />
      <UAlert
        v-if="history?.storage_failed || history?.incomplete"
        color="warning"
        variant="soft"
        :title="t(history?.storage_failed ? 'diagnosticHistory.disk' : 'diagnosticHistory.partial')"
      />
      <div>
        <div class="mb-2 flex items-center justify-between">
          <span class="text-sm font-medium">{{ t('diagnosticHistory.latest') }}</span>
          <UButton
            color="neutral"
            variant="ghost"
            size="xs"
            icon="i-lucide-refresh-cw"
            :aria-label="t('diagnosticHistory.refresh')"
            :loading="busy"
            @click="refresh()"
          />
        </div>
        <ol class="max-h-64 overflow-y-auto divide-y divide-default text-sm" aria-live="polite">
          <li v-for="(row, i) in history?.events" :key="i" class="flex gap-3 py-2">
            <div class="shrink-0 text-xs tabular-nums text-muted">
              <time :title="new Date(row.at ?? 0).toLocaleString()">{{
                new Date(row.at ?? 0).toLocaleTimeString()
              }}</time>
              <div>{{ row.source.toUpperCase() }} {{ row.protocol }}</div>
            </div>
            <div class="min-w-0 break-words">
              <div class="font-medium">{{ describe(row.name) }}</div>
              <div class="text-xs text-muted">
                {{ describe(row.result) }} <span v-if="row.detail">· {{ row.detail }}</span>
              </div>
            </div>
          </li>
        </ol>
      </div>
      <USeparator />
      <details>
        <summary class="cursor-pointer text-sm font-medium">
          {{ t('diagnosticHistory.advanced') }}
        </summary>
        <div class="mt-4 flex flex-col gap-4">
          <div class="flex items-center justify-between gap-4">
            <div>
              <p class="text-sm font-medium">{{ t('settings.logProfile') }}</p>
              <p class="text-xs text-[var(--ui-text-muted)]">
                {{ t('settings.logProfileDescription') }}
              </p>
            </div>
            <USelect
              :model-value="logConfig.profile"
              :items="profileOptions"
              value-key="value"
              class="w-32 shrink-0"
              size="sm"
              :disabled="saving || captureStatus.active"
              @update:model-value="(v: string) => setProfile(v as LogProfile)"
            />
          </div>

          <USeparator class="my-1" />

          <button
            class="flex items-center gap-2 text-sm text-[var(--ui-text-muted)] cursor-pointer"
            @click="showAdvanced = !showAdvanced"
          >
            <UIcon
              :name="showAdvanced ? 'i-lucide-chevron-down' : 'i-lucide-chevron-right'"
              class="size-4"
            />
            {{ t('settings.advancedLogFilter') }}
          </button>

          <div v-if="showAdvanced" class="flex flex-col gap-3">
            <p class="text-xs text-[var(--ui-text-muted)]">
              {{ t('settings.advancedLogFilterDescription') }}
            </p>
            <USwitch
              :model-value="logConfig.custom_filter_enabled"
              :label="t('settings.customFilterEnabled')"
              :disabled="!logConfig.custom_filter || saving || captureStatus.active"
              @update:model-value="(v: boolean) => setCustomFilterEnabled(v)"
            />
            <div class="flex gap-2">
              <UInput
                v-model="customFilterInput"
                :placeholder="t('settings.customFilterPlaceholder')"
                class="flex-1"
                size="sm"
              />
              <UButton
                :label="t('settings.apply')"
                size="sm"
                :loading="saving"
                :disabled="captureStatus.active"
                @click="applyCustomFilter"
              />
              <UButton
                v-if="logConfig.custom_filter"
                icon="i-lucide-x"
                :aria-label="t('settings.clearCustomFilter')"
                size="sm"
                variant="ghost"
                :disabled="captureStatus.active"
                @click="clearCustomFilter"
              />
            </div>
            <UAlert
              v-if="logConfig.custom_filter_enabled"
              color="info"
              variant="soft"
              :title="t('settings.customFilterActive')"
              class="text-xs"
            />
          </div>

          <USeparator class="my-1" />

          <div class="flex items-center justify-between gap-4">
            <div>
              <p class="text-sm font-medium">{{ t('settings.logCapture') }}</p>
              <p class="text-xs text-[var(--ui-text-muted)]">
                {{
                  captureStatus.active
                    ? t('settings.logCaptureActive', { id: captureStatus.capture_id })
                    : t('settings.logCaptureDescription')
                }}
              </p>
            </div>
            <UButton
              :label="
                captureStatus.active ? t('settings.stopLogCapture') : t('settings.startLogCapture')
              "
              :icon="captureStatus.active ? 'i-lucide-square' : 'i-lucide-circle-dot'"
              :color="captureStatus.active ? 'error' : 'primary'"
              variant="soft"
              size="sm"
              :loading="captureBusy"
              @click="toggleCapture"
            />
          </div>

          <UCheckbox
            v-if="!captureStatus.active && captureStatus.capture_id"
            v-model="includeLogs"
            :label="t('diagnosticHistory.include')"
            :description="t('diagnosticHistory.sensitive')"
          />
        </div>
      </details>
    </div>
  </UCard>
</template>
