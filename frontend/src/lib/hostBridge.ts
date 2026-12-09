import { isTauriEnvironment, waitForTauriEnvironment } from './tauri'

export interface HostBridge {
  isDesktopHost: boolean
  canSelectDirectory: boolean
  canControlWindow: boolean
  selectDirectory(): Promise<string | null>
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
      return window.__ASTRCODE_BOOTSTRAP__?.serverOrigin ?? null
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
      if (typeof window === 'undefined') return ''
      return window.__ASTRCODE_BOOTSTRAP__?.serverOrigin ?? ''
    },
  }
}

function hasTauriHostHint(): boolean {
  if (typeof window === 'undefined') return false
  return (
    Boolean(window.__ASTRCODE_BOOTSTRAP__?.isDesktopHost) ||
    '__TAURI__' in window ||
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
  const shouldUseDesktop =
    isTauriEnvironment() ||
    (typeof window !== 'undefined' &&
      Boolean(window.__ASTRCODE_BOOTSTRAP__?.isDesktopHost))

  if (_bridge?.isDesktopHost) {
    return _bridge
  }

  if (_bridge && _bridge.isDesktopHost === shouldUseDesktop) {
    return _bridge
  }

  if (_bridge && !_bridge.isDesktopHost && !shouldUseDesktop) {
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
