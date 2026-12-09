import assert from 'node:assert/strict'
import {
  SessionStreamController,
  SessionStreamProtocolError,
} from '../../target/frontend-session-stream/sessionStreamController.js'
import { PendingAskUserPoller } from '../../target/frontend-session-stream/pendingAskUserPoller.js'
import {
  applyPromptSubmitResponse,
  PendingQueueFlusher,
} from '../../target/frontend-session-stream/pendingQueue.js'

function deferred() {
  let resolve
  const promise = new Promise((next) => {
    resolve = next
  })
  return { promise, resolve }
}

function testScheduler() {
  const timers = []
  return {
    timers,
    scheduler: {
      schedule(callback, delayMs) {
        const timer = { callback, delayMs, cancelled: false }
        timers.push(timer)
        return timer
      },
      cancel(timer) {
        timer.cancelled = true
      },
      reconnectDelayMs(attempt) {
        return 1000 * (attempt + 1)
      },
    },
    runNext() {
      const timer = timers.find((candidate) => !candidate.cancelled)
      assert.ok(timer, 'expected a scheduled reconnect')
      timer.cancelled = true
      timer.callback()
    },
  }
}

async function flushMicrotasks() {
  await Promise.resolve()
  await Promise.resolve()
}

{
  const timers = []
  const scheduler = {
    schedule(callback, delayMs) {
      const timer = { callback, delayMs, cancelled: false }
      timers.push(timer)
      return timer
    },
    cancel(timer) {
      timer.cancelled = true
    },
  }
  const runNext = () => {
    const timer = timers.find((candidate) => !candidate.cancelled)
    assert.ok(timer, 'expected a scheduled pending ask-user refresh')
    timer.cancelled = true
    timer.callback()
  }
  const state = {
    connectionStatus: 'connected',
    activeSessionId: null,
    sessionStreamStatus: 'disconnected',
    askUserExtensionAvailable: null,
    pendingAskUserRefreshInFlight: false,
  }
  let refreshCount = 0
  const poller = new PendingAskUserPoller({
    readState: () => state,
    refresh: () => {
      refreshCount += 1
    },
    scheduler,
  })

  poller.start()
  assert.equal(timers[0].delayMs, 5000)
  runNext()
  assert.equal(refreshCount, 1)

  state.activeSessionId = 'session-1'
  state.sessionStreamStatus = 'connecting'
  runNext()
  assert.equal(refreshCount, 2)
  state.sessionStreamStatus = 'connected'
  runNext()
  state.activeSessionId = null
  state.pendingAskUserRefreshInFlight = true
  runNext()
  state.pendingAskUserRefreshInFlight = false
  state.connectionStatus = 'disconnected'
  runNext()
  assert.equal(refreshCount, 2)

  state.connectionStatus = 'connected'
  runNext()
  assert.equal(refreshCount, 3)
  state.askUserExtensionAvailable = false
  runNext()
  assert.equal(refreshCount, 3)
  poller.stop()
  assert.equal(timers.at(-1).cancelled, true)
}

{
  const connection = deferred()
  const calls = []
  const statuses = []
  const scheduler = testScheduler()
  let rehydrateCount = 0

  const controller = new SessionStreamController({
    sessionId: 'session-1',
    initialCursor: '1',
    consume: async (sessionId, cursor, onEnvelope, signal, onOpen) => {
      calls.push({ sessionId, cursor, signal })
      onOpen()
      onEnvelope({
        sessionId,
        cursor: { value: '3' },
        delta: {
          kind: 'updateControlState',
          control: {
            phase: 'idle',
            canSubmitPrompt: true,
            canRequestCompact: true,
          },
        },
      })
      signal.addEventListener('abort', () => connection.resolve('aborted'), {
        once: true,
      })
      return connection.promise
    },
    host: {
      isActive: () => true,
      applyEnvelope: () => undefined,
      rehydrate: async () => {
        rehydrateCount += 1
        return '3'
      },
      updateStatus: (status, error) => statuses.push({ status, error }),
    },
    scheduler: scheduler.scheduler,
  })

  controller.start()
  await flushMicrotasks()
  assert.deepEqual(
    statuses.map(({ status }) => status),
    ['connecting', 'connected']
  )

  connection.resolve('ended')
  await flushMicrotasks()
  assert.equal(statuses.at(-1).status, 'reconnecting')
  assert.equal(scheduler.timers[0].delayMs, 1000)

  scheduler.runNext()
  await flushMicrotasks()
  assert.equal(rehydrateCount, 1)
  assert.equal(calls[1].cursor, '3')

  controller.stop()
  const pendingReconnect = scheduler.timers.at(-1)
  assert.equal(pendingReconnect.cancelled, true)
  pendingReconnect.callback()
  await flushMicrotasks()
  assert.equal(calls.length, 2, 'stopped controller must not reconnect again')
}

{
  const calls = []
  const statuses = []
  const scheduler = testScheduler()
  const recoveredConnection = deferred()
  let rehydrateCount = 0

  const controller = new SessionStreamController({
    sessionId: 'session-2',
    initialCursor: '4',
    consume: async (sessionId, cursor, _onEnvelope, signal, onOpen) => {
      calls.push({ cursor, signal })
      if (calls.length === 1) {
        throw new SessionStreamProtocolError('invalid conversation delta')
      }
      onOpen()
      signal.addEventListener(
        'abort',
        () => recoveredConnection.resolve('aborted'),
        { once: true }
      )
      return recoveredConnection.promise
    },
    host: {
      isActive: () => true,
      applyEnvelope: () => undefined,
      rehydrate: async () => {
        rehydrateCount += 1
        return '9'
      },
      updateStatus: (status, error) => statuses.push({ status, error }),
    },
    scheduler: scheduler.scheduler,
  })

  controller.start()
  await flushMicrotasks()
  assert.equal(statuses.at(-1).status, 'degraded')
  assert.equal(scheduler.timers[0].delayMs, 2000)

  scheduler.runNext()
  await flushMicrotasks()
  assert.equal(rehydrateCount, 1)
  assert.equal(calls[1].cursor, '9')
  assert.equal(statuses.at(-1).status, 'connected')

  controller.stop()
  assert.equal(calls[1].signal.aborted, true)
}

{
  let state = {
    activeSessionId: 'session-1',
    blocks: [],
    compactSubmitting: false,
    control: {
      phase: 'idle',
      canSubmitPrompt: true,
      canRequestCompact: true,
    },
    pendingMessages: [
      { id: 'm1', text: '/note', delivery: 'queued', attachments: [] },
      {
        id: 'm2',
        text: 'first turn',
        delivery: 'queued',
        attachments: [{ id: 'a2', previewUrl: 'blob:2' }],
      },
      {
        id: 'm3',
        text: 'second turn',
        delivery: 'queued',
        attachments: [{ id: 'a3', previewUrl: 'blob:3' }],
      },
    ],
    slashCommands: [],
    transientHint: null,
  }
  const submitted = []
  const revoked = []
  const firstSubmitGate = deferred()
  const flusher = new PendingQueueFlusher({
    get: () => state,
    set: (patch) => {
      const next = typeof patch === 'function' ? patch(state) : patch
      state = { ...state, ...next }
    },
    attachmentToWire: async (att) => ({
      filename: att.id,
      content: 'data',
      mediaType: 'image/png',
    }),
    submitPrompt: async (sessionId, text) => {
      submitted.push({ sessionId, text })
      if (text === '/note') {
        await firstSubmitGate.promise
        return { kind: 'handled', sessionId, message: 'applied note' }
      }
      return { kind: 'accepted', sessionId, turnId: 'turn-10' }
    },
    revokeAttachmentPreviews: (atts) => {
      revoked.push(...atts.map((a) => a.previewUrl))
    },
    followUp: {
      refreshSessions: async () => undefined,
      rehydrateSameSession: async () => undefined,
      switchSession: async () => undefined,
    },
  })

  const firstFlush = flusher.flush()
  const duplicateFlush = flusher.flush()
  firstSubmitGate.resolve()
  await Promise.all([firstFlush, duplicateFlush])

  assert.deepEqual(submitted, [
    { sessionId: 'session-1', text: '/note' },
    { sessionId: 'session-1', text: 'first turn' },
  ])
  assert.equal(state.blocks.length, 1)
  assert.equal(state.control?.phase, 'thinking')
  assert.equal(state.control?.activeTurnId, 'turn-10')
  assert.deepEqual(
    state.pendingMessages.map((m) => m.id),
    ['m3'],
    'once a queued message starts a turn, remaining queued messages must stay queued'
  )
  assert.deepEqual(revoked, ['blob:2'])

  state = {
    ...state,
    control: { phase: 'idle', canSubmitPrompt: true, canRequestCompact: true },
  }
  const failingFlusher = new PendingQueueFlusher({
    get: () => state,
    set: (patch) => {
      const next = typeof patch === 'function' ? patch(state) : patch
      state = { ...state, ...next }
    },
    attachmentToWire: async () => ({
      filename: 'f',
      content: 'd',
      mediaType: 'image/png',
    }),
    submitPrompt: async () => {
      throw new Error('network down')
    },
    revokeAttachmentPreviews: (atts) => {
      revoked.push(...atts.map((a) => a.previewUrl))
    },
    followUp: {
      refreshSessions: async () => undefined,
      rehydrateSameSession: async () => undefined,
      switchSession: async () => undefined,
    },
  })
  await failingFlusher.flush()
  assert.deepEqual(
    state.pendingMessages.map((m) => m.id),
    ['m3']
  )
  assert.equal(state.transientHint, 'network down')
  assert.deepEqual(revoked, ['blob:2'])
}

{
  let state = {
    activeSessionId: 'session-1',
    blocks: [],
    compactSubmitting: false,
    control: { phase: 'idle', canSubmitPrompt: true, canRequestCompact: true },
    pendingMessages: [],
    slashCommands: [],
    transientHint: null,
  }
  const set = (patch) => {
    const next = typeof patch === 'function' ? patch(state) : patch
    state = { ...state, ...next }
  }
  const followUp = {
    refreshSessions: async () => undefined,
    rehydrateSameSession: async () => undefined,
    switchSession: async () => undefined,
  }

  await applyPromptSubmitResponse(
    {
      kind: 'handled',
      sessionId: 'session-1',
      message: 'compact completed; 6 messages removed',
    },
    {
      submittedSessionId: 'session-1',
      compactCommand: true,
      slashCommand: true,
    },
    () => state,
    set,
    followUp
  )
  assert.equal(state.transientHint, null)

  await applyPromptSubmitResponse(
    {
      kind: 'handled',
      sessionId: 'session-1',
      message: 'compact skipped: NothingToCompact',
    },
    {
      submittedSessionId: 'session-1',
      compactCommand: true,
      slashCommand: true,
    },
    () => state,
    set,
    followUp
  )
  assert.equal(state.transientHint, '当前对话内容较少，暂无需压缩上下文。')

  state.transientHint = null
  await applyPromptSubmitResponse(
    {
      kind: 'handled',
      sessionId: 'session-1',
      message: 'blocked by policy hook',
    },
    {
      submittedSessionId: 'session-1',
      compactCommand: true,
      slashCommand: true,
    },
    () => state,
    set,
    followUp
  )
  assert.equal(state.transientHint, 'blocked by policy hook')
}

console.log('session stream controller contract tests passed')
