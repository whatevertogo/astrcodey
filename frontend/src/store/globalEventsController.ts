import type { GlobalRuntimeEvent } from '../services/types'
import type { SessionStreamScheduler } from './sessionStreamController'

export type GlobalEventsConsumer = (
  onEvent: (event: GlobalRuntimeEvent) => void,
  signal: AbortSignal,
  onOpen: () => void
) => Promise<'ended' | 'aborted'>

export interface GlobalEventsHost {
  onEvent: (event: GlobalRuntimeEvent) => void
  onReconnectResync: () => void
}

interface GlobalEventsControllerOptions {
  consume: GlobalEventsConsumer
  host: GlobalEventsHost
  scheduler: SessionStreamScheduler
}

/**
 * Maintains the app-wide `/api/events` SSE connection with exponential backoff reconnect.
 * Any reconnect after an established session triggers a full state resync so events missed
 * while disconnected (sleep, daemon restart, transient drop) are reconciled automatically.
 */
export class GlobalEventsController {
  private readonly consume: GlobalEventsConsumer
  private readonly host: GlobalEventsHost
  private readonly scheduler: SessionStreamScheduler
  private abortController: AbortController | null = null
  private reconnectTimer: unknown = null
  private stopped = true
  private hasConnectedOnce = false
  private needsResyncOnOpen = false

  constructor(options: GlobalEventsControllerOptions) {
    this.consume = options.consume
    this.host = options.host
    this.scheduler = options.scheduler
  }

  start(): void {
    if (!this.stopped) return
    this.stopped = false
    void this.connect(0)
  }

  stop(): void {
    if (this.stopped) return
    this.stopped = true
    this.abortController?.abort()
    this.abortController = null
    if (this.reconnectTimer !== null) {
      this.scheduler.cancel(this.reconnectTimer)
      this.reconnectTimer = null
    }
  }

  private async connect(attempt: number): Promise<void> {
    if (this.stopped) return

    const abortController = new AbortController()
    this.abortController = abortController
    let opened = false

    try {
      const result = await this.consume(
        (event) => {
          if (this.stopped) return
          this.host.onEvent(event)
        },
        abortController.signal,
        () => {
          if (this.stopped) return
          opened = true
          if (this.hasConnectedOnce || this.needsResyncOnOpen) {
            this.needsResyncOnOpen = false
            this.host.onReconnectResync()
          }
          this.hasConnectedOnce = true
        }
      )
      if (result === 'ended' && !this.stopped) {
        this.needsResyncOnOpen = true
        this.scheduleReconnect(opened ? 0 : attempt + 1)
      }
    } catch {
      if (abortController.signal.aborted || this.stopped) return
      this.needsResyncOnOpen = true
      this.scheduleReconnect(opened ? 0 : attempt + 1)
    } finally {
      if (this.abortController === abortController) {
        this.abortController = null
      }
    }
  }

  private scheduleReconnect(attempt: number): void {
    if (this.stopped) return
    if (this.reconnectTimer !== null) {
      this.scheduler.cancel(this.reconnectTimer)
    }
    this.reconnectTimer = this.scheduler.schedule(() => {
      this.reconnectTimer = null
      void this.connect(attempt)
    }, this.scheduler.reconnectDelayMs(attempt))
  }
}
