import { describe, expect, it, vi } from 'vite-plus/test'
import { useFoldfinDiagnostics } from './useFoldfinDiagnostics'
import type { DiagnosticMode, DiagnosticStatus } from '../bindings'

const snapshot: DiagnosticStatus = {
  mode: 'research',
  reconnect_required: false,
  samples: 8,
  events: 12,
  window_minutes: 120,
}

describe('Foldfin diagnostics', () => {
  it('reads the tunnel owner on reopen without resetting its mode or exporting data', async () => {
    const read = vi.fn(async (_mode: DiagnosticMode | null, _clear: boolean) => ({
      status: 'ok' as const,
      data: snapshot,
    }))
    const save = vi.fn(async () => ({ status: 'ok' as const, data: false }))
    const card = useFoldfinDiagnostics({ foldfinDiagnostics: read, exportFoldfinReport: save })
    await card.refresh()
    expect(read).toHaveBeenCalledWith(null, false)
    expect(card.status.value).toEqual(snapshot)
    expect(save).not.toHaveBeenCalled()
    await card.refresh('detailed')
    expect(read).toHaveBeenLastCalledWith('detailed', false)
    await card.refresh(null, true)
    expect(read).toHaveBeenLastCalledWith(null, true)
    expect(await card.save()).toBe('cancelled')
    expect(card.busy.value).toBe(false)
  })
  it('does not silently fall back to the UI process when the service is unavailable', async () => {
    const card = useFoldfinDiagnostics({
      foldfinDiagnostics: async () => ({ status: 'error', error: 'offline' }),
      exportFoldfinReport: async () => {
        throw new Error('offline')
      },
    })
    await card.refresh()
    expect(card.failed.value).toBe(true)
    expect(card.status.value).toBeUndefined()
    expect(await card.save()).toBe('failed')
    expect(card.busy.value).toBe(false)
  })
})
