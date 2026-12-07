import { afterEach, describe, expect, it, vi } from 'vite-plus/test'
import { getTauriPlatform } from './tauriPlatform'

afterEach(() => vi.unstubAllGlobals())

describe('Tauri platform', () => {
  it('returns null in an ordinary browser', () => {
    vi.stubGlobal('window', {})
    expect(getTauriPlatform()).toBeNull()
  })

  it('returns null when Tauri is present without the OS plugin', () => {
    vi.stubGlobal('window', { __TAURI_INTERNALS__: {} })
    expect(getTauriPlatform()).toBeNull()
  })

  it.each(['linux', 'windows', 'android'] as const)(
    'reads the injected %s platform',
    (platform) => {
      vi.stubGlobal('window', {
        __TAURI_INTERNALS__: {},
        __TAURI_OS_PLUGIN_INTERNALS__: { platform },
      })
      expect(getTauriPlatform()).toBe(platform)
    },
  )
})
