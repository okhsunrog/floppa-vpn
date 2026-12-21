import { beforeEach, expect, it, vi } from 'vite-plus/test'
import { createPinia, setActivePinia } from 'pinia'
import { useRegionStore } from './regionStore'
import { useSettingsStore } from './settingsStore'

const { get, put, update } = vi.hoisted(() => ({ get: vi.fn(), put: vi.fn(), update: vi.fn() }))
vi.mock('floppa-web-shared/client/sdk.gen', () => ({ getMyRegions: get, setMyRegion: put }))
vi.mock('../bindings', () => ({
  commands: {
    tunnelGetSettings: async () => ({
      status: 'ok',
      data: {
        document: {
          revision: 1,
          protocols: { mode: 'auto', auto_order: ['vless', 'wireguard'], manual: 'vless' },
          routing: { allow_lan: false, excluded_routes: [], apps: { mode: 'all', items: [] } },
        },
      },
    }),
    tunnelUpdateSettings: update,
  },
}))
const dallas = {
  id: 'dallas',
  display_name: 'Dallas',
  available: true,
  selected: true,
  supports_vless: false,
}
const europe = {
  ...dallas,
  id: 'europe',
  display_name: 'Frankfurt',
  selected: false,
  supports_vless: true,
}
beforeEach(() => {
  setActivePinia(createPinia())
  get.mockReset().mockResolvedValue({ data: [dallas, europe] })
  put.mockReset().mockResolvedValue({})
  update.mockReset().mockImplementation(async (revision, settings) => ({
    status: 'ok',
    data: { document: { ...settings, revision: revision + 1 } },
  }))
})
it('enforces a cached region offline and clears the error after retry', async () => {
  get.mockRejectedValueOnce(new TypeError('connection refused'))
  const regions = useRegionStore()
  regions.cachedSelected = dallas
  await regions.refresh()
  expect(regions.operation).toBe('GET /me/regions')
  expect(regions.error).toBe('connection refused')
  expect(update.mock.calls[0]?.[1].protocols.region_excludes_vless).toBe(true)
  await regions.refresh()
  expect(regions.error).toBeNull()
  expect(update).toHaveBeenCalledTimes(1)
})
it('restores VLESS without changing saved preferences on a successful change only', async () => {
  const regions = useRegionStore()
  await regions.refresh()
  put.mockRejectedValueOnce(new Error('timeout'))
  expect(await regions.select('europe')).toBe(false)
  expect(regions.operation).toBe('PUT /me/region')
  expect(regions.supportsVless).toBe(false)
  expect(await regions.select('europe')).toBe(true)
  expect(useSettingsStore().regionExcludesVless).toBe(false)
  expect(update.mock.calls[1]?.[1].protocols).toEqual({
    mode: 'auto',
    auto_order: ['vless', 'wireguard'],
    manual: 'vless',
  })
})
it('distinguishes a local service failure from an API failure', async () => {
  const regions = useRegionStore()
  update.mockResolvedValueOnce({ status: 'error', error: { kind: 'unavailable' } })
  await regions.refresh()
  expect(regions.operation).toBe('VPN')
  expect(regions.error).toContain('unavailable')
  await expect(regions.applyRegionPolicy()).rejects.toThrow('unavailable')
})
