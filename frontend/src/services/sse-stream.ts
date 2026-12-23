import { errorMessage } from '../lib/utils'
import { openConversationStream, openGlobalEventsStream } from './api'
import {
  decodeConversationStreamEnvelope,
  decodeGlobalRuntimeEvent,
} from './protocol'
import {
  GlobalEventStreamProtocolError,
  SessionStreamNotFoundError,
  SessionStreamProtocolError,
} from './streamErrors'
import type { ConversationStreamEnvelope, GlobalRuntimeEvent } from './types'

export type SseEventHandler = (envelope: ConversationStreamEnvelope) => void
export type GlobalRuntimeEventHandler = (event: GlobalRuntimeEvent) => void
export type SseOpenHandler = () => void

function isAbortError(err: unknown): boolean {
  return err instanceof DOMException && err.name === 'AbortError'
}

async function fetchSseResponse(
  open: (signal: AbortSignal) => Promise<Response>,
  logTag: string,
  signal: AbortSignal
): Promise<Response | 'aborted'> {
  try {
    return await open(signal)
  } catch (err) {
    if (signal.aborted || isAbortError(err)) {
      return 'aborted'
    }
    console.error(`[${logTag}] fetch failed`, err)
    throw err
  }
}

async function readSseStream(
  response: Response,
  signal: AbortSignal,
  onOpen: SseOpenHandler,
  onRawEvent: (eventType: string, payload: string) => void
): Promise<'ended' | 'aborted'> {
  if (!response.body) {
    throw new Error('SSE response has no body')
  }

  onOpen()
  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ''
  let scanPos = 0
  let dataLines: string[] = []
  let eventType = 'message'

  const flushEvent = () => {
    if (dataLines.length === 0) {
      eventType = 'message'
      return
    }
    const payload = dataLines.length === 1 ? dataLines[0] : dataLines.join('\n')
    const currentType = eventType
    dataLines = []
    eventType = 'message'
    onRawEvent(currentType, payload)
  }

  const stripSingleLeadingSpace = (value: string): string =>
    value.startsWith(' ') ? value.slice(1) : value

  const processLine = (rawLine: string) => {
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine
    if (line === '') {
      flushEvent()
      return
    }
    if (line.startsWith(':')) return
    if (line.startsWith('id:')) return
    if (line.startsWith('event:')) {
      const nextType = stripSingleLeadingSpace(line.slice(6))
      eventType = nextType || 'message'
      return
    }
    if (line.startsWith('data:')) {
      dataLines.push(stripSingleLeadingSpace(line.slice(5)))
    }
  }

  const drainCompleteLines = () => {
    let lineStart = 0
    let nl = buffer.indexOf('\n', scanPos)
    while (nl !== -1) {
      processLine(buffer.slice(lineStart, nl))
      lineStart = nl + 1
      nl = buffer.indexOf('\n', lineStart)
    }
    if (lineStart > 0) {
      buffer = buffer.slice(lineStart)
    }
    scanPos = buffer.length
  }

  try {
    while (!signal.aborted) {
      let chunk: ReadableStreamReadResult<Uint8Array>
      try {
        chunk = await reader.read()
      } catch (err) {
        if (signal.aborted || isAbortError(err)) {
          return 'aborted'
        }
        throw err
      }

      const { value, done } = chunk
      if (done) break

      buffer += decoder.decode(value, { stream: true })
      drainCompleteLines()
    }

    buffer += decoder.decode()
    drainCompleteLines()
    if (buffer) {
      processLine(buffer)
    }
    flushEvent()

    return signal.aborted ? 'aborted' : 'ended'
  } catch (error) {
    await reader.cancel(error).catch(() => undefined)
    throw error
  } finally {
    reader.releaseLock()
  }
}

function parseSessionNotFoundMessage(text: string): string | null {
  try {
    const parsed = JSON.parse(text) as { code?: string; message?: string }
    if (parsed.code === 'session_not_found') {
      return parsed.message || 'Session not found'
    }
  } catch {
    // Non-JSON error body; fall back to generic SSE error.
  }
  return null
}

export async function consumeSseStream(
  sessionId: string,
  cursor: string | null,
  onEnvelope: SseEventHandler,
  signal: AbortSignal,
  onOpen: SseOpenHandler
): Promise<'ended' | 'aborted'> {
  const response = await fetchSseResponse(
    (abortSignal) => openConversationStream(sessionId, cursor, abortSignal),
    'sse',
    signal
  )
  if (response === 'aborted') {
    return 'aborted'
  }

  if (!response.ok) {
    const text = await response.text().catch(() => '')
    if (response.status === 404) {
      const notFoundMessage = parseSessionNotFoundMessage(text)
      if (notFoundMessage !== null) {
        throw new SessionStreamNotFoundError(notFoundMessage)
      }
    }
    console.error('[sse] non-ok response', {
      status: response.status,
      body: text,
    })
    throw new Error(`SSE ${response.status}: ${text}`)
  }

  return readSseStream(response, signal, onOpen, (eventType, payload) => {
    if (eventType !== 'conversation') return
    try {
      const envelope = decodeConversationStreamEnvelope(JSON.parse(payload))
      if (envelope.sessionId !== sessionId) {
        throw new Error(
          `SSE session mismatch: expected ${sessionId}, received ${envelope.sessionId}`
        )
      }
      onEnvelope(envelope)
    } catch (err) {
      throw new SessionStreamProtocolError(errorMessage(err))
    }
  })
}

export async function consumeGlobalEventsStream(
  onEvent: GlobalRuntimeEventHandler,
  signal: AbortSignal,
  onOpen: SseOpenHandler
): Promise<'ended' | 'aborted'> {
  const response = await fetchSseResponse(
    openGlobalEventsStream,
    'global-sse',
    signal
  )
  if (response === 'aborted') {
    return 'aborted'
  }

  if (!response.ok) {
    const text = await response.text().catch(() => '')
    console.error('[global-sse] non-ok response', {
      status: response.status,
      body: text,
    })
    throw new Error(`Global SSE ${response.status}: ${text}`)
  }

  return readSseStream(response, signal, onOpen, (eventType, payload) => {
    if (eventType !== 'runtime') return
    try {
      onEvent(decodeGlobalRuntimeEvent(JSON.parse(payload)))
    } catch (err) {
      throw new GlobalEventStreamProtocolError(errorMessage(err))
    }
  })
}
