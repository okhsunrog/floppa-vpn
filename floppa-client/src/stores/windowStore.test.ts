import { beforeEach, describe, expect, it, vi } from 'vite-plus/test'
import { createPinia, setActivePinia } from 'pinia'
import type { WindowDecorations } from '../bindings'
import { useWindowStore } from './windowStore'

const { get, set, close } = vi.hoisted(() => ({ get: vi.fn(), set: vi.fn(), close: vi.fn() }))
vi.mock('../bindings', () => ({
  commands: { getWindowDecorations: get, setWindowDecorationMode: set },
}))
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => ({ close }) }))

function frame(
  mode: WindowDecorations['mode'],
  active: WindowDecorations['active'] = mode,
): WindowDecorations {
  return { mode, active, restart_required: mode !== active }
}

beforeEach(() => {
  setActivePinia(createPinia())
  get.mockReset().mockResolvedValue(frame('native'))
  set.mockReset()
  close.mockReset().mockResolvedValue(undefined)
})

describe('window frame', () => {
  it('starts native and unknown until asked', async () => {
    const window = useWindowStore()
    expect(window.decorations).toBeNull()
    expect(window.borderless).toBe(false)
    await window.load()
    expect(window.decorations).toEqual(frame('native'))
    expect(window.borderless).toBe(false)
  })

  it('stays null where there is no frame to choose', async () => {
    get.mockResolvedValue(null)
    const window = useWindowStore()
    await window.load()
    expect(window.decorations).toBeNull()
    await window.setMode('borderless')
    expect(set).not.toHaveBeenCalled()
  })

  it('follows the window at once where the platform applies the change live', async () => {
    set.mockResolvedValue({ status: 'ok', data: frame('borderless') })
    const window = useWindowStore()
    await window.load()
    await window.setMode('borderless')
    expect(set).toHaveBeenCalledWith('borderless')
    expect(window.borderless).toBe(true)
    expect(window.decorations?.restart_required).toBe(false)
  })

  it('keeps the header as it is until a restart where the change waits for one (Wayland)', async () => {
    set.mockResolvedValue({ status: 'ok', data: frame('borderless', 'native') })
    const window = useWindowStore()
    await window.load()
    await window.setMode('borderless')
    expect(window.decorations?.mode).toBe('borderless')
    expect(window.decorations?.restart_required).toBe(true)
    // The window still has its frame: no drag region, no close button.
    expect(window.borderless).toBe(false)
  })

  it('reports a failed save and keeps what was there', async () => {
    set.mockResolvedValue({ status: 'error', error: 'disk full' })
    const window = useWindowStore()
    await window.load()
    await window.setMode('borderless')
    expect(window.error).toBe('disk full')
    expect(window.decorations).toEqual(frame('native'))
    expect(window.saving).toBe(false)
  })

  it('does not save the mode that is already saved', async () => {
    const window = useWindowStore()
    await window.load()
    await window.setMode('native')
    expect(set).not.toHaveBeenCalled()
  })

  it('closes through the window, so the close prompt still decides', async () => {
    const window = useWindowStore()
    await window.close()
    expect(close).toHaveBeenCalledOnce()
  })
})
