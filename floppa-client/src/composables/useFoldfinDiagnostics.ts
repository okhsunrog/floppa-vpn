import { ref } from 'vue'
import { commands, type DiagnosticMode, type DiagnosticStatus } from '../bindings'

type Api = Pick<typeof commands, 'foldfinDiagnostics' | 'exportFoldfinReport'>

export function useFoldfinDiagnostics(api: Api = commands) {
  const status = ref<DiagnosticStatus>()
  const busy = ref(false)
  const failed = ref(false)

  async function refresh(mode: DiagnosticMode | null = null, clear = false) {
    if (busy.value) return
    busy.value = true
    try {
      const result = await api.foldfinDiagnostics(mode, clear)
      if (result.status !== 'ok') throw new Error()
      status.value = result.data
      failed.value = false
    } catch {
      failed.value = true
    } finally {
      busy.value = false
    }
  }

  async function save() {
    if (busy.value) return
    busy.value = true
    try {
      const result = await api.exportFoldfinReport()
      if (result.status !== 'ok') return 'failed'
      return result.data ? 'saved' : 'cancelled'
    } catch {
      return 'failed'
    } finally {
      busy.value = false
    }
  }
  return { status, busy, failed, refresh, save }
}
