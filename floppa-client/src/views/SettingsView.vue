<script setup lang="ts">
import { ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { isTauri } from 'floppa-web-shared'
import { useVpnStore } from '../stores/vpnStore'
import { useSettingsStore } from '../stores/settingsStore'
import ProtocolSettingsModal from '../components/ProtocolSettingsModal.vue'
import AndroidPermissionsCard from '../components/settings/AndroidPermissionsCard.vue'
import SplitTunnelingCard from '../components/settings/SplitTunnelingCard.vue'
import DiagnosticsCard from '../components/settings/DiagnosticsCard.vue'
import AboutCard from '../components/settings/AboutCard.vue'
import WindowCloseCard from '../components/settings/WindowCloseCard.vue'
import TunnelServiceCard from '../components/settings/TunnelServiceCard.vue'
import RouteExclusionsCard from '../components/settings/RouteExclusionsCard.vue'
import LocalNetworkCard from '../components/settings/LocalNetworkCard.vue'
import ConnectionDisplayCard from '../components/settings/ConnectionDisplayCard.vue'

const { t } = useI18n()
const vpn = useVpnStore()
const settings = useSettingsStore()
const isTauriRuntime = isTauri()

const protocolModalOpen = ref(false)

function openProtocolModal() {
  protocolModalOpen.value = true
}
</script>

<template>
  <div class="max-w-3xl mx-auto">
    <h1 class="text-2xl font-bold mb-6">{{ t('settings.title') }}</h1>

    <!-- Protocol selection (only when more than one protocol is available) -->
    <UCard v-if="vpn.availableProtocols.length > 1" class="mb-4">
      <template #header>
        <div class="flex items-center gap-2">
          <UIcon name="i-lucide-shuffle" class="size-5" />
          <span class="font-semibold">{{ t('settings.protocolSelection') }}</span>
        </div>
      </template>

      <div class="flex items-center justify-between gap-4">
        <div>
          <p class="text-sm font-medium">{{ t('settings.autoSelectProtocol') }}</p>
          <p class="text-xs text-[var(--ui-text-muted)]">
            {{ t('settings.autoSelectProtocolHint') }}
          </p>
        </div>
        <div class="flex items-center gap-2 shrink-0">
          <UButton
            :label="t('settings.configure')"
            icon="i-lucide-sliders-horizontal"
            color="neutral"
            variant="ghost"
            size="sm"
            @click="openProtocolModal"
          />
          <USwitch v-model="settings.autoSelect" :aria-label="t('settings.autoSelectProtocol')" />
        </div>
      </div>
    </UCard>

    <LocalNetworkCard />
    <RouteExclusionsCard />
    <ConnectionDisplayCard />

    <template v-if="vpn.isAndroid">
      <AndroidPermissionsCard />
      <SplitTunnelingCard />
    </template>

    <!-- Nothing here says "split tunnelling is Android-only": a card whose whole content is the
         absence of a feature is an empty shelf with a label. Android gets the real card above.

         The service card comes first because it decides what the one below it means: with the
         service holding the tunnel, closing the window and quitting both leave it up. -->
    <template v-else-if="isTauriRuntime">
      <TunnelServiceCard />
      <WindowCloseCard />
    </template>

    <DiagnosticsCard v-if="isTauriRuntime" />
    <AboutCard />

    <ProtocolSettingsModal v-model:open="protocolModalOpen" />
  </div>
</template>
