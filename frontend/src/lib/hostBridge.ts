import { isTauriEnvironment, waitForTauriEnvironment } from './tauri'

export interface HostBridge {
  isDesktopHost: boolean
  canSelectDirectory: boolean
  canControlWindow: boolean
  selectDirectory(): Promise<string | null>
  openExternalUrl(url: string): Promise<void>
  minimizeWindow(): Promise<void>
  toggleMaximizeWindow(): Promise<void>
  closeWindow(): Promise<void>
  getServerOrigin(): string | null
}

function desktopBridge(): HostBridge {
  return {
    isDesktopHost: true,
    canSelectDirectory: true,
    canControlWindow: true,
    async selectDirectory() {
      await waitForTauriEnvironment()
      const { invoke } = await import('@tauri-apps/api/core')
      return invoke<string | null>('select_directory')
    },
    async openExternalUrl(url: string) {
      await waitForTauriEnvironment()
      const { invoke } = await import('@tauri-apps/api/core')
      await invoke<void>('open_external_url', { url })
    },
    async minimizeWindow() {
      await waitForTauriEnvironment()
      const { invoke } = await import('@tauri-apps/api/core')
      await invoke<void>('minimize_window')
    },
    async toggleMaximizeWindow() {
      await waitForTauriEnvironment()
      const { invoke } = await import('@tauri-apps/api/core')
      await invoke<void>('maximize_window')
    },
    async closeWindow() {
      await waitForTauriEnvironment()
      const { invoke } = await import('@tauri-apps/api/core')
      await invoke<void>('close_window')
    },
    getServerOrigin() {
      return null
    },
  }
}

function browserBridge(): HostBridge {
  return {
    isDesktopHost: false,
    canSelectDirectory: false,
    canControlWindow: false,
    selectDirectory() {
      return Promise.resolve(null)
    },
    openExternalUrl(url: string) {
      if (/^mailto:/i.test(url)) {
        window.location.assign(url)
        return Promise.resolve()
      }
      const opened = window.open(url, '_blank', 'noopener,noreferrer')
      if (!opened) {
        return Promise.reject(new Error('浏览器拦截了新标签页弹窗'))
      }
      return Promise.resolve()
    },
    minimizeWindow() {
      return Promise.resolve()
    },
    toggleMaximizeWindow() {
      return Promise.resolve()
    },
    closeWindow() {
      return Promise.resolve()
    },
    getServerOrigin() {
      return ''
    },
  }
}

function hasTauriHostHint(): boolean {
  if (typeof window === 'undefined') return false
  return (
    '__TAURI_INTERNALS__' in window ||
    window.location.protocol === 'tauri:' ||
    window.location.hostname === 'tauri.localhost' ||
    window.location.hostname.endsWith('.tauri.localhost')
  )
}

export function shouldExpectTauriHost(): boolean {
  return isTauriEnvironment() || hasTauriHostHint()
}

let _bridge: HostBridge | null = null

export function getHostBridge(): HostBridge {
  const shouldUseDesktop = isTauriEnvironment()

  if (_bridge?.isDesktopHost) {
    return _bridge
  }

  if (_bridge && _bridge.isDesktopHost === shouldUseDesktop) {
    return _bridge
  }

  _bridge = shouldUseDesktop ? desktopBridge() : browserBridge()
  return _bridge
}

export async function resolveHostBridge(): Promise<HostBridge> {
  if (isTauriEnvironment()) {
    return getHostBridge()
  }

  if (!hasTauriHostHint()) {
    return getHostBridge()
  }

  try {
    await waitForTauriEnvironment(1000)
  } catch {
    // Browser/dev mode has no Tauri IPC; fall back to the regular bridge.
  }

  return getHostBridge()
}
