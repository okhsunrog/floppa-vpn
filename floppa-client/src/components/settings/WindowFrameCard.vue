<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import type { WindowDecorationMode } from '../../bindings'
import { useWindowStore } from '../../stores/windowStore'

/**
 * Whether the desktop draws a title bar around the window.
 *
 * A choice the user makes, never a guess: the desktop's name and the screen's width say nothing
 * reliable about whether a shell will draw an empty title bar (Phosh does, on a phone). Shown only
 * where there is a frame to choose — Android answers `null`.
 */
const { t } = useI18n()
const windowStore = useWindowStore()

const items = computed(() => [
  {
    value: 'native',
    label: t('settings.windowFrameNative'),
    description: t('settings.windowFrameNativeHint'),
  },
  {
    value: 'borderless',
    label: t('settings.windowFrameBorderless'),
    description: t('settings.windowFrameBorderlessHint'),
  },
])

const mode = computed({
  get: () => windowStore.decorations?.mode ?? 'native',
  set: (next: WindowDecorationMode) => void windowStore.setMode(next),
})
</script>

<template>
  <UCard v-if="windowStore.decorations" class="mb-4">
    <template #header>
      <div class="flex items-center gap-2">
        <UIcon name="i-lucide-panel-top" class="size-5" />
        <span class="font-semibold">{{ t('settings.windowFrame') }}</span>
      </div>
    </template>

    <p class="text-xs text-(--ui-text-muted) mb-3">
      {{ t('settings.windowFrameDescription') }}
    </p>
    <URadioGroup v-model="mode" :items="items" :disabled="windowStore.saving" />
    <UAlert
      v-if="windowStore.decorations.restart_required"
      color="info"
      variant="soft"
      icon="i-lucide-rotate-ccw"
      :title="t('settings.windowFrameRestart')"
      class="mt-3"
    />
    <UAlert
      v-if="windowStore.error"
      color="error"
      variant="soft"
      :title="t('settings.windowFrameSaveFailed')"
      :description="windowStore.error"
      class="mt-3"
    />
  </UCard>
</template>
