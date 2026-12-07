import { platform, type Platform } from '@tauri-apps/plugin-os'
import { isTauri } from 'floppa-web-shared/utils'

/** The OS plugin injects its own platform data into the Tauri webview. */
export function getTauriPlatform(): Platform | null {
  if (typeof window === 'undefined' || !isTauri()) return null
  try {
    return platform() ?? null
  } catch {
    return null
  }
}
