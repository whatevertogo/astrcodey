const LEASE_RECONNECT_BASE_MS = 1000
const LEASE_RECONNECT_MAX_MS = 10_000

export interface ActiveDaemonLease {
  stop(): void
}

function buildLeaseWebSocketUrl(
  baseUrl: string,
  clientId: string
): string | null {
  if (typeof window === 'undefined') {
    return null
  }
  try {
    const parsed = new URL(
      baseUrl.trim() || window.location.origin,
      window.location.origin
    )
    const wsProtocol = parsed.protocol === 'https:' ? 'wss:' : 'ws:'
    return `${wsProtocol}//${parsed.host}/api/daemon/lease?clientKind=web&clientId=${encodeURIComponent(clientId)}`
  } catch {
    return null
  }
}

/**
 * Maintains a lightweight connection-bound WebSocket client lease for browser tabs so the shared
 * AstrCode daemon tracks foreground web subscribers and gracefully shuts down after the last
 * connected client leaves (surviving F5 reloads via the daemon's idle grace window).
 */
export function startWebDaemonLease(baseUrl: string): ActiveDaemonLease {
  if (typeof window === 'undefined' || typeof WebSocket === 'undefined') {
    return { stop: () => {} }
  }

  const clientId =
    typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? `web-${crypto.randomUUID()}`
      : `web-${Date.now()}-${Math.random().toString(16).slice(2, 10)}`

  let disposed = false
  let suspended = false
  let attempt = 0
  let socket: WebSocket | null = null
  let reconnectTimer: number | null = null

  function cleanup(): void {
    if (reconnectTimer !== null) {
      window.clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
    if (socket) {
      const current = socket
      socket = null
      current.onopen = null
      current.onclose = null
      current.onerror = null
      try {
        current.close()
      } catch {
        // Ignore close errors during teardown.
      }
    }
  }

  function scheduleReconnect(): void {
    if (disposed || suspended) return
    if (reconnectTimer !== null) {
      window.clearTimeout(reconnectTimer)
    }
    const delay = Math.min(
      LEASE_RECONNECT_MAX_MS,
      LEASE_RECONNECT_BASE_MS * 2 ** attempt
    )
    attempt += 1
    reconnectTimer = window.setTimeout(connect, delay)
  }

  function connect(): void {
    if (disposed || suspended) return
    const url = buildLeaseWebSocketUrl(baseUrl, clientId)
    if (!url) return

    try {
      const ws = new WebSocket(url)
      socket = ws
      ws.onopen = () => {
        attempt = 0
      }
      ws.onclose = () => {
        if (socket === ws) {
          socket = null
        }
        scheduleReconnect()
      }
      ws.onerror = () => {
        try {
          ws.close()
        } catch {
          // Ignore close errors.
        }
      }
    } catch {
      scheduleReconnect()
    }
  }

  function handlePageHide(): void {
    suspended = true
    cleanup()
  }

  function handlePageShow(event: PageTransitionEvent): void {
    if (disposed || !event.persisted) return
    suspended = false
    if (!socket) {
      attempt = 0
      connect()
    }
  }

  window.addEventListener('pagehide', handlePageHide)
  window.addEventListener('pageshow', handlePageShow)
  connect()

  return {
    stop() {
      disposed = true
      suspended = true
      window.removeEventListener('pagehide', handlePageHide)
      window.removeEventListener('pageshow', handlePageShow)
      cleanup()
    },
  }
}
