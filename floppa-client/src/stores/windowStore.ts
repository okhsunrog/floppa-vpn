import { defineStore } from 'pinia'
import { computed, ref } from 'vue'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { commands, type WindowDecorationMode, type WindowDecorations } from '../bindings'

/**
 * The window's frame: the desktop's own title bar, or none (`src-tauri/src/decorations.rs`).
 *
 * Not persisted here, unlike the other window preference (`settingsStore.closeBehavior`): the
 * frame is chosen when the window is created, before there is a webview to ask, so Rust keeps it
 * in a file of its own and this store only mirrors what Rust says.
 *
 * A store rather than a composable because two places read it at once — the settings card that
 * changes it and the app header that becomes the drag region and grows a close button — and they
 * must agree.
 */
export const useWindowStore = defineStore('window', () => {
  /** `null` until asked, and for good on Android, where there is no frame to choose. */
  const decorations = ref<WindowDecorations | null>(null)
  const saving = ref(false)
  /** Why the last change could not be saved, in Rust's words; `null` when it could. */
  const error = ref<string | null>(null)

  /**
   * Whether the window on screen has no frame, which is what decides whether the header has to
   * stand in for one. The *active* mode, never the saved one: on Wayland a change waits for the
   * next launch, and until then the window still has the frame it was created with.
   */
  const borderless = computed(() => decorations.value?.active === 'borderless')

  async function load(): Promise<void> {
    try {
      decorations.value = await commands.getWindowDecorations()
    } catch (e) {
      console.warn('[window] could not read the window frame:', e)
    }
  }

  async function setMode(mode: WindowDecorationMode): Promise<void> {
    if (!decorations.value || decorations.value.mode === mode) return
    saving.value = true
    try {
      const result = await commands.setWindowDecorationMode(mode)
      if (result.status === 'ok') {
        decorations.value = result.data
        error.value = null
      } else {
        error.value = result.error
      }
    } finally {
      saving.value = false
    }
  }

  /**
   * The header's close button. Goes through the same path as the desktop's own close button —
   * Rust intercepts it and asks the app what closing means (`WindowClosePrompt.vue`) — so the
   * close-behaviour setting and the "nothing draws the tray, so closing quits" rule both hold.
   */
  async function close(): Promise<void> {
    await getCurrentWindow().close()
  }

  return { decorations, saving, error, borderless, load, setMode, close }
})
