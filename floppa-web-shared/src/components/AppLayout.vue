<script setup lang="ts">
import { computed, ref, watch, onMounted, onUnmounted, nextTick } from 'vue'
import { useRouter, useRoute } from 'vue-router'
import type { RouteLocationNormalized } from 'vue-router'
import { useI18n } from 'vue-i18n'
import { useColorMode, useMediaQuery } from '@vueuse/core'
import { useQuery } from '@pinia/colada'
import { getMeQuery } from '../client/@pinia/colada.gen'
import { useAuthStore } from '../stores'
import ColorModeButton from './ColorModeButton.vue'
import AdminShell from './AdminShell.vue'
import { ADMIN_NAVIGATION, useAdminNavigation } from '../composables/adminNavigation'
import { isMiniApp as detectMiniApp } from '../utils/telegram'
import { useLocaleSwitch } from '../composables/localeSwitch'

const props = withDefaults(
  defineProps<{
    extraNavItems?: { label: string; icon: string; to: string }[]
    /**
     * The header stands in for a window frame the app drew without (the desktop client's
     * borderless mode): it is shown even before login, and dragging it moves the window. Only
     * meaningful inside Tauri, whose drag script reads `data-tauri-drag-region`; in a browser the
     * attribute does nothing. Pair with the `window-controls` slot for a close button.
     */
    windowDragRegion?: boolean
  }>(),
  {
    extraNavItems: () => [],
    windowDragRegion: false,
  },
)

const auth = useAuthStore()
const router = useRouter()
const route = useRoute()
const { t } = useI18n()
const { locale, locales, setLocale, toggleLocale, toggleLabel } = useLocaleSwitch()

const navLabel = computed(() => {
  const u = auth.user
  if (!u) return ''
  if (u.username) return `@${u.username}`
  if (u.first_name) return u.last_name ? `${u.first_name} ${u.last_name}` : u.first_name
  return t('common.userNumber', { id: u.id })
})

// Persistent nudge: a Telegram user with no backup login should set one while Telegram still works.
const { data: me } = useQuery({ ...getMeQuery(), enabled: () => auth.isAuthenticated })
const showBackupNudge = computed(
  () => auth.isAuthenticated && !!me.value?.telegram_linked && !me.value?.has_credential,
)

const isMiniApp = detectMiniApp()
const mobileMenuOpen = ref(false)
const desktopNavigation = useMediaQuery('(min-width: 1280px)')
watch(desktopNavigation, (desktop) => {
  if (desktop) mobileMenuOpen.value = false
})

// Android back button support for sidebar via history API.
//
// Open: push history state so back button has an entry to pop.
// Back button: popstate fires → close sidebar (entry already consumed).
// Manual close (X/overlay): history.back() to remove the entry.
// Navigation: beforeEach cancels nav, history.back() removes entry,
//   then popstate re-navigates to the original destination.
let closedByBackButton = false
let pendingNavigation: RouteLocationNormalized | null = null

watch(mobileMenuOpen, (open) => {
  if (open) {
    history.pushState({ mobileMenu: true }, '')
  } else if (!closedByBackButton) {
    history.back()
  }
  closedByBackButton = false
})

function onPopState() {
  if (mobileMenuOpen.value) {
    closedByBackButton = true
    mobileMenuOpen.value = false
  }
  if (pendingNavigation) {
    const dest = pendingNavigation
    pendingNavigation = null
    nextTick(() => router.push(dest))
  }
}

onMounted(() => window.addEventListener('popstate', onPopState))
onUnmounted(() => {
  window.removeEventListener('popstate', onPopState)
  removeBeforeEach()
})

// Intercept navigation while sidebar is open: close sidebar first,
// then re-navigate after the stale history entry is removed.
const removeBeforeEach = router.beforeEach((to) => {
  if (mobileMenuOpen.value) {
    pendingNavigation = to
    closedByBackButton = true
    mobileMenuOpen.value = false
    history.back()
    return false
  }
})

// Navigation away from the protected page is done by installAuthGuard's logout redirect, the
// same path the 401 interceptor takes — this keeps a single definition of "where logged-out
// users go" per app.
function logout() {
  auth.logout()
}

const { store: colorModeStore } = useColorMode()

const colorModes = [
  { value: 'light', icon: 'i-lucide-sun' },
  { value: 'dark', icon: 'i-lucide-moon' },
  { value: 'auto', icon: 'i-lucide-monitor' },
] as const

// Base nav shown to every authenticated user, plus any app-injected extras.
const baseNavItems = computed(() =>
  auth.isAuthenticated
    ? [
        { label: t('nav.dashboard'), icon: 'i-lucide-home', to: '/' },
        { label: t('nav.myConfigs'), icon: 'i-lucide-key', to: '/peers' },
        { label: t('nav.account'), icon: 'i-lucide-user-cog', to: '/account' },
        { label: t('nav.info'), icon: 'i-lucide-info', to: '/info' },
        ...props.extraNavItems,
      ]
    : [],
)

const adminSections = useAdminNavigation()
const adminNavItems = computed(() =>
  auth.isAuthenticated && auth.isAdmin ? adminSections.value : [],
)
// Desktop: admin links nested under a single "Admin" entry.
const navItems = computed(() => {
  if (!auth.isAuthenticated) return []
  const items: {
    label: string
    icon: string
    to?: string
    children?: { label: string; icon: string; to: string }[]
  }[] = [...baseNavItems.value]
  if (adminNavItems.value.length) {
    items.push(
      ADMIN_NAVIGATION === 'overview'
        ? { label: t('nav.admin'), icon: 'i-lucide-settings', children: adminNavItems.value }
        : { label: t('nav.admin'), icon: 'i-lucide-settings', to: '/admin' },
    )
  }
  return items
})
</script>

<template>
  <UApp>
    <header
      v-if="auth.isAuthenticated || windowDragRegion"
      class="sticky z-40 border-b border-[var(--ui-border)] bg-[var(--ui-bg)]"
      :style="{ top: 'var(--safe-area-inset-top, 0px)' }"
    >
      <!-- `deep`: a press anywhere in the bar drags, except on its buttons and links. -->
      <div
        class="max-w-7xl mx-auto px-4 h-14 flex items-center justify-between"
        :data-tauri-drag-region="windowDragRegion ? 'deep' : undefined"
      >
        <div class="flex items-center gap-2 md:gap-4">
          <!-- Mobile hamburger -->
          <UButton
            v-if="auth.isAuthenticated"
            class="xl:hidden"
            icon="i-lucide-menu"
            :aria-label="t('nav.openMenu')"
            color="neutral"
            variant="ghost"
            size="lg"
            @click="() => void (mobileMenuOpen = true)"
          />
          <span class="font-bold text-lg text-[var(--ui-primary)]">Floppa VPN</span>
          <!-- Desktop nav -->
          <nav class="hidden xl:flex">
            <UNavigationMenu :items="navItems" />
          </nav>
        </div>
        <div class="flex items-center gap-2">
          <div v-if="auth.isAuthenticated" class="hidden xl:flex items-center gap-2">
            <UAvatar :src="auth.avatarUrl" :alt="navLabel" icon="i-lucide-user" size="xs" />
            <span class="text-sm text-[var(--ui-text-muted)] max-w-36 truncate">{{
              navLabel
            }}</span>
            <ColorModeButton />
            <UButton
              :label="toggleLabel"
              color="neutral"
              variant="ghost"
              size="sm"
              @click="toggleLocale"
            />
            <UButton
              v-if="!isMiniApp"
              icon="i-lucide-log-out"
              :label="t('nav.logout')"
              color="neutral"
              variant="ghost"
              size="sm"
              @click="logout"
            />
          </div>
          <slot name="window-controls" />
        </div>
      </div>
    </header>

    <!-- Mobile nav slideover -->
    <USlideover
      v-model:open="mobileMenuOpen"
      side="left"
      :close="true"
      :description="t('nav.navigation')"
      :ui="{
        overlay: 'z-50',
        content: 'z-50 pt-[var(--safe-area-inset-top,0px)] pb-[var(--safe-area-inset-bottom,0px)]',
        close: 'top-[calc(1rem+var(--safe-area-inset-top,0px))]',
      }"
    >
      <template #title>
        <span class="font-bold text-lg text-[var(--ui-primary)]">Floppa VPN</span>
      </template>
      <template #body>
        <div class="flex flex-col h-full">
          <nav class="flex flex-col gap-1">
            <template
              v-for="section in (adminNavItems.length
                ? [{ items: baseNavItems }, { label: t('nav.admin'), items: adminNavItems }]
                : [{ items: baseNavItems }]) as {
                label?: string
                items: typeof baseNavItems
              }[]"
              :key="section.label ?? 'main'"
            >
              <div
                v-if="section.label"
                class="px-3 pt-4 pb-1 text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]"
              >
                {{ section.label }}
              </div>
              <RouterLink
                v-for="item in section.items"
                :key="item.to"
                :to="item.to"
                class="flex items-center gap-3 px-3 py-2.5 rounded-lg text-sm font-medium transition-colors"
                :class="
                  route.path === item.to
                    ? 'bg-[var(--ui-bg-elevated)] text-[var(--ui-primary)]'
                    : 'text-[var(--ui-text)] hover:bg-[var(--ui-bg-elevated)]'
                "
              >
                <UIcon :name="item.icon" class="size-5" />
                {{ item.label }}
              </RouterLink>
            </template>
          </nav>

          <div
            class="mt-auto pt-4 border-t border-[var(--ui-border)] flex flex-col gap-3 px-3 pb-2"
          >
            <UFieldGroup>
              <UButton
                v-for="mode in colorModes"
                :key="mode.value"
                :icon="mode.icon"
                :label="t(`nav.theme.${mode.value}`)"
                :color="colorModeStore === mode.value ? 'primary' : 'neutral'"
                :variant="colorModeStore === mode.value ? 'subtle' : 'ghost'"
                size="sm"
                @click="() => void (colorModeStore = mode.value)"
              />
            </UFieldGroup>
            <UFieldGroup>
              <UButton
                v-for="lang in locales"
                :key="lang.value"
                :label="lang.label"
                :color="locale === lang.value ? 'primary' : 'neutral'"
                :variant="locale === lang.value ? 'subtle' : 'ghost'"
                size="sm"
                @click="setLocale(lang.value)"
              />
            </UFieldGroup>
            <div class="flex items-center gap-2">
              <UAvatar :src="auth.avatarUrl" :alt="navLabel" icon="i-lucide-user" size="2xs" />
              <span class="text-sm text-[var(--ui-text-muted)] max-w-36 truncate">{{
                navLabel
              }}</span>
              <UButton
                v-if="!isMiniApp"
                icon="i-lucide-log-out"
                :label="t('nav.logout')"
                color="neutral"
                variant="ghost"
                size="sm"
                class="ml-auto"
                @click="logout"
              />
            </div>
          </div>
        </div>
      </template>
    </USlideover>

    <main class="max-w-7xl mx-auto p-4 md:p-6">
      <UAlert
        v-if="showBackupNudge"
        color="warning"
        variant="subtle"
        icon="i-lucide-shield-alert"
        :title="t('nav.backupNudgeTitle')"
        :description="t('nav.backupNudgeBody')"
        :actions="[
          {
            label: t('nav.backupNudgeAction'),
            color: 'warning',
            variant: 'solid',
            onClick: () => {
              router.push('/account')
            },
          },
        ]"
        class="mb-4"
      />
      <AdminShell v-if="route.meta.requiresAdmin"><slot /></AdminShell>
      <slot v-else />
    </main>
  </UApp>
</template>
