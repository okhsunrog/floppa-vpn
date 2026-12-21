import { useSettingsStore } from './settingsStore'
import { computed, ref } from 'vue'
import { defineStore } from 'pinia'
import { getMyRegions, setMyRegion } from 'floppa-web-shared/client/sdk.gen'
import type { RegionInfo } from 'floppa-web-shared/client/types.gen'

function errorMessage(error: unknown): string {
  if (error instanceof Error) return error.message
  if (typeof error === 'object' && error !== null && 'message' in error) {
    const message = (error as { message?: unknown }).message
    if (typeof message === 'string') return message
  }
  return String(error)
}

export const useRegionStore = defineStore(
  'regions',
  () => {
    const regions = ref<RegionInfo[]>([])
    const cachedSelected = ref<RegionInfo | null>(null)
    const loading = ref(false)
    const changing = ref(false)
    const error = ref<string | null>(null)

    const availableRegions = computed(() => regions.value.filter((region) => region.available))
    const selected = computed(
      () =>
        regions.value.find((region) => region.selected) ??
        (regions.value.length === 0 ? cachedSelected.value : null),
    )
    const settings = useSettingsStore()
    const supportsVless = computed(
      () => selected.value?.supports_vless ?? !settings.regionExcludesVless,
    )
    const operation = ref<'GET /me/regions' | 'PUT /me/region' | 'VPN'>('GET /me/regions')

    async function applyRegionPolicy() {
      if (!selected.value) return
      await settings.loadOwnerSettings()
      settings.regionExcludesVless = !selected.value.supports_vless
      await settings.flushSettings()
    }

    async function syncPolicy(): Promise<boolean> {
      try {
        await applyRegionPolicy()
        return true
      } catch (e) {
        operation.value = 'VPN'
        error.value = errorMessage(e)
        return false
      }
    }

    async function refresh(): Promise<void> {
      if (loading.value || changing.value) return
      loading.value = true
      error.value = null
      try {
        const response = await getMyRegions({ throwOnError: true })
        regions.value = response.data
        cachedSelected.value = response.data.find((region) => region.selected) ?? null
      } catch (e) {
        operation.value = 'GET /me/regions'
        error.value = errorMessage(e)
      } finally {
        loading.value = false
      }
      await syncPolicy()
    }

    async function select(regionId: string): Promise<boolean> {
      const region = regions.value.find((item) => item.id === regionId)
      if (loading.value || changing.value || !region?.available || region.selected) return false

      changing.value = true
      error.value = null
      try {
        await setMyRegion({ body: { region_id: regionId }, throwOnError: true })
        regions.value = regions.value.map((item) => ({
          ...item,
          selected: item.id === regionId,
        }))
        cachedSelected.value = { ...region, selected: true }
      } catch (e) {
        operation.value = 'PUT /me/region'
        error.value = errorMessage(e)
        return false
      } finally {
        changing.value = false
      }
      return syncPolicy()
    }

    return {
      regions,
      cachedSelected,
      availableRegions,
      selected,
      operation,
      applyRegionPolicy,
      supportsVless,
      loading,
      changing,
      error,
      refresh,
      select,
    }
  },
  { persist: { pick: ['cachedSelected'] } },
)
