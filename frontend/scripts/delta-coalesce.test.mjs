import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'

import {
  applyCoalescedDeltas,
  coalesceDeltas,
} from '../../target/frontend-delta/coalesce.js'
import {
  mergePendingAskUserSnapshot,
  reduceConversationDeltas,
} from '../../target/frontend-delta/applyDelta.js'
import { applyConversationDeltaEffects } from '../../target/frontend-delta/effects.js'
import { ConversationDeltaFrameBuffer } from '../../target/frontend-delta/frameBuffer.js'

const ordered = coalesceDeltas([
  { kind: 'patchBlock', blockId: 'assistant-1', textDelta: 'a' },
  {
    kind: 'toolOutput',
    callId: 'tool-1',
    stream: 'stdout',
    delta: 'out',
  },
  { kind: 'patchBlock', blockId: 'assistant-1', textDelta: 'b' },
  { kind: 'thinkingDelta', blockId: 'assistant-1', delta: 'think ' },
  { kind: 'thinkingDelta', blockId: 'assistant-1', delta: 'more' },
  { kind: 'patchBlock', blockId: 'assistant-1', textDelta: 'c' },
])

assert.deepEqual(
  ordered.map((delta) => delta.kind),
  ['patchBlock', 'toolOutput', 'patchBlock', 'thinkingDelta', 'patchBlock']
)
assert.equal(ordered[0].textDelta, 'a')
assert.equal(ordered[2].textDelta, 'b')
assert.equal(ordered[3].delta, 'think more')
assert.equal(ordered[4].textDelta, 'c')

const created = applyCoalescedDeltas(
  [],
  [
    { kind: 'patchBlock', blockId: 'assistant-1', textDelta: 'hello' },
    {
      kind: 'toolOutput',
      callId: 'tool-1',
      parts: [{ stream: 'stdout', delta: 'out' }],
    },
  ]
)

assert.deepEqual(
  created,
  [],
  'orphan patches must not manufacture blocks without a start or durable request'
)

const patchedCreatedTool = applyCoalescedDeltas(
  [],
  [
    {
      kind: 'toolOutput',
      callId: 'tool-2',
      parts: [{ stream: 'stdout', delta: 'ready' }],
    },
    {
      kind: 'toolArgumentsDelta',
      callId: 'tool-2',
      delta: 'run command',
    },
  ]
)

assert.deepEqual(
  patchedCreatedTool,
  [],
  'tool output must target a durable or explicitly transient tool block'
)

const transientLifecycle = reduceConversationDeltas(
  {
    blocks: [],
    transientBlockOwners: {},
    control: null,
    cursor: '1',
    compactSubmitting: false,
    agentSessions: [],
    pendingAskUserQuestions: {},
    resolvedAskUserCallIds: {},
    pendingAskUserRefreshInFlight: false,
    askUserEventRevision: 0,
    transientHint: null,
  },
  [
    {
      kind: 'appendTransientBlock',
      turnId: 'turn-1',
      block: {
        kind: 'assistant',
        id: 'assistant-preview',
        text: '',
        status: 'streaming',
      },
    },
    {
      kind: 'appendTransientBlock',
      turnId: 'turn-1',
      block: {
        kind: 'toolCall',
        id: 'tool-promoted',
        name: 'read',
        arguments: '',
        text: '',
        status: 'preparing',
      },
    },
    {
      kind: 'appendBlock',
      block: {
        kind: 'toolCall',
        id: 'tool-promoted',
        name: 'read',
        arguments: 'README.md',
        text: '',
        status: 'pending',
      },
    },
    { kind: 'clearTransientBlocks', turnId: 'turn-1' },
  ],
  '2'
)

assert.deepEqual(transientLifecycle.transientBlockOwners, {})
assert.deepEqual(transientLifecycle.blocks, [
  {
    kind: 'toolCall',
    id: 'tool-promoted',
    name: 'read',
    arguments: 'README.md',
    text: '',
    status: 'pending',
  },
])

const frameState = {
  blocks: [
    {
      kind: 'assistant',
      id: 'assistant-frame',
      text: '',
      status: 'streaming',
    },
  ],
  transientBlockOwners: { 'assistant-frame': 'turn-frame' },
  control: null,
  cursor: '1',
  compactSubmitting: false,
  agentSessions: [
    {
      childSessionId: 'child-1',
      toolCallId: 'tool-agent',
      agentName: 'explorer',
      task: 'inspect',
      status: 'running',
      phase: 'calling_tool',
      currentTool: 'read',
    },
  ],
  pendingAskUserQuestions: {},
  resolvedAskUserCallIds: {},
  pendingAskUserRefreshInFlight: false,
  askUserEventRevision: 0,
  transientHint: null,
}
const framePatch = reduceConversationDeltas(
  frameState,
  [
    { kind: 'patchBlock', blockId: 'assistant-frame', textDelta: 'hello ' },
    {
      kind: 'agentSessionUpdated',
      agentSession: {
        kind: 'progress',
        childSessionId: 'child-1',
        phase: 'calling_tool',
        currentTool: 'read',
      },
    },
    {
      kind: 'updateControlState',
      control: {
        phase: 'streaming',
        canSubmitPrompt: false,
        canRequestCompact: true,
      },
    },
    { kind: 'patchBlock', blockId: 'assistant-frame', textDelta: 'world' },
  ],
  '6'
)

assert.equal(framePatch.blocks?.[0].text, 'hello world')
assert.equal(framePatch.control?.phase, 'streaming')
assert.equal(framePatch.cursor, '6')
assert.equal(
  'agentSessions' in framePatch,
  false,
  'duplicate child-agent projections should not notify subscribers'
)

const retryControlPatch = reduceConversationDeltas(
  {
    ...frameState,
    control: framePatch.control,
  },
  [
    {
      kind: 'updateControlState',
      control: {
        ...framePatch.control,
        retryStatus: {
          status: 503,
          attempt: 1,
          maxRetries: 5,
          delayMs: 1000,
        },
      },
    },
  ]
)
assert.equal(retryControlPatch.control?.retryStatus?.maxRetries, 5)

const approvalState = {
  ...frameState,
  blocks: [
    {
      kind: 'toolCall',
      id: 'tool-approval',
      name: 'shell',
      arguments: 'git push',
      text: '',
      status: 'pending',
    },
  ],
}
const approvalRequestedPatch = reduceConversationDeltas(approvalState, [
  {
    kind: 'toolApprovalRequested',
    approval: {
      callId: 'tool-approval',
      prompt: 'Run shell command?',
      ruleKey: 'shell:write',
    },
  },
])
assert.equal(
  approvalRequestedPatch.blocks?.[0].approval.prompt,
  'Run shell command?'
)
const approvalResolvedPatch = reduceConversationDeltas(
  { ...approvalState, blocks: approvalRequestedPatch.blocks },
  [
    {
      kind: 'toolApprovalResolved',
      callId: 'tool-approval',
      decision: 'allow_once',
    },
  ]
)
assert.equal(approvalResolvedPatch.blocks?.[0].approval, undefined)

const askUserPending = {
  sessionId: 'session-1',
  callId: 'call-1',
  autoSelectAt: 60_000,
  questions: [
    {
      question: 'Which approach?',
      header: 'Approach',
      options: [
        { label: 'A', description: 'First', recommended: true },
        { label: 'B', description: 'Second' },
      ],
    },
  ],
}
const askUserPatch = reduceConversationDeltas(frameState, [
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.pending',
    schemaVersion: 1,
    payload: askUserPending,
  },
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.pending',
    schemaVersion: 1,
    payload: askUserPending,
  },
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.resolved',
    schemaVersion: 1,
    payload: { sessionId: 'session-1', callId: 'call-1' },
  },
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.pending',
    schemaVersion: 1,
    payload: { ...askUserPending, questions: [...askUserPending.questions] },
  },
])
assert.equal(
  askUserPatch.pendingAskUserQuestions['session-1:call-1']?.callId,
  'call-1'
)
assert.equal(
  askUserPatch.pendingAskUserQuestions['session-1:call-1']?.questions.length,
  1
)
assert.equal(
  askUserPatch.pendingAskUserQuestions['session-1:call-1']?.questions[0]
    .options[0].recommended,
  true,
  'the recommended flag must survive wire decoding'
)
assert.equal(
  askUserPatch.pendingAskUserQuestions['session-1:call-1']?.autoSelectAt,
  60_000,
  'the server auto-select deadline must survive wire decoding'
)
assert.equal(askUserPatch.resolvedAskUserCallIds, undefined)

const collisionPatch = reduceConversationDeltas(frameState, [
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.pending',
    schemaVersion: 1,
    payload: askUserPending,
  },
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.pending',
    schemaVersion: 1,
    payload: { ...askUserPending, sessionId: 'session-2' },
  },
  {
    kind: 'customEvent',
    extensionId: 'astrcode-ask-user',
    eventType: 'ask_user.resolved',
    schemaVersion: 1,
    payload: { sessionId: 'session-1', callId: 'call-1' },
  },
])
assert.equal(
  collisionPatch.pendingAskUserQuestions['session-2:call-1']?.sessionId,
  'session-2',
  'a callId reused by another session must not be dropped or mis-resolved'
)
assert.equal(
  collisionPatch.pendingAskUserQuestions['session-1:call-1'],
  undefined
)

const resolvedDuringRefreshPatch = reduceConversationDeltas(
  { ...frameState, pendingAskUserRefreshInFlight: true },
  [
    {
      kind: 'customEvent',
      extensionId: 'astrcode-ask-user',
      eventType: 'ask_user.resolved',
      schemaVersion: 1,
      payload: { sessionId: 'session-1', callId: 'call-during-refresh' },
    },
  ]
)
assert.deepEqual(resolvedDuringRefreshPatch.resolvedAskUserCallIds, {
  'session-1:call-during-refresh': 'session-1',
})

const pendingDuringSnapshot = {
  ...askUserPending,
  callId: 'call-new',
}
const otherSessionPending = {
  ...askUserPending,
  sessionId: 'session-2',
  callId: 'call-other',
}
assert.deepEqual(
  mergePendingAskUserSnapshot(
    {
      'session-1:call-old': askUserPending,
      'session-1:call-new': pendingDuringSnapshot,
      'session-2:call-other': otherSessionPending,
    },
    { 'session-1:call-resolved': 'session-1' },
    [
      { ...askUserPending, callId: 'call-resolved' },
      { ...askUserPending, callId: 'call-snapshot' },
      otherSessionPending,
    ],
    {
      'session-1:call-old': askUserPending,
      'session-2:call-other': otherSessionPending,
    },
    true
  ),
  {
    pendingAskUserQuestions: {
      'session-2:call-other': otherSessionPending,
      'session-1:call-snapshot': { ...askUserPending, callId: 'call-snapshot' },
      'session-1:call-new': pendingDuringSnapshot,
    },
    resolvedAskUserCallIds: {},
  },
  'global REST recovery must restore every session, preserve newer SSE pending events, and ignore resolved tombstones'
)
assert.deepEqual(
  mergePendingAskUserSnapshot(
    {},
    { 'session-1:call-1': 'session-1' },
    [askUserPending],
    {},
    false
  ),
  {
    pendingAskUserQuestions: { 'session-1:call-1': askUserPending },
    resolvedAskUserCallIds: {},
  },
  'an authoritative REST snapshot must allow a reused call ID'
)

const reusedCallIdPending = {
  ...askUserPending,
  questions: [{ ...askUserPending.questions[0], question: 'new question' }],
  autoSelectAt: 90_000,
}
assert.deepEqual(
  mergePendingAskUserSnapshot(
    { 'session-1:call-1': reusedCallIdPending },
    {},
    [askUserPending],
    { 'session-1:call-1': askUserPending },
    true
  ).pendingAskUserQuestions,
  { 'session-1:call-1': reusedCallIdPending },
  'a new question that reuses a resolved call ID must replace the stale snapshot entry'
)

const frameBuffer = new ConversationDeltaFrameBuffer({
  maxDeltas: 4,
  maxTextChars: 12,
})
assert.equal(
  frameBuffer.push(
    { kind: 'patchBlock', blockId: 'assistant-buffered', textDelta: 'hello' },
    '10'
  ),
  false
)
assert.equal(
  frameBuffer.push(
    { kind: 'patchBlock', blockId: 'assistant-buffered', textDelta: ' world' },
    '11'
  ),
  false,
  'adjacent text fragments should occupy one buffered delta'
)
assert.equal(
  frameBuffer.push(
    { kind: 'thinkingDelta', blockId: 'assistant-buffered', delta: '!' },
    '12'
  ),
  true,
  'the text budget should request a lossless early flush'
)

const bufferedFrame = frameBuffer.drain()
assert.equal(bufferedFrame.cursor, '12')
assert.deepEqual(bufferedFrame.deltas, [
  {
    kind: 'patchBlock',
    blockId: 'assistant-buffered',
    textDelta: 'hello',
  },
  {
    kind: 'patchBlock',
    blockId: 'assistant-buffered',
    textDelta: ' world',
  },
  {
    kind: 'thinkingDelta',
    blockId: 'assistant-buffered',
    delta: '!',
  },
])
assert.equal(frameBuffer.isEmpty(), true)

const replacementBuffer = new ConversationDeltaFrameBuffer()
replacementBuffer.push(
  {
    kind: 'toolArgumentsDelta',
    callId: 'tool-buffered',
    delta: '{"command":',
  },
  '20'
)
replacementBuffer.push(
  {
    kind: 'toolArgumentsDelta',
    callId: 'tool-buffered',
    delta: '"new"}',
  },
  '21'
)
replacementBuffer.push(
  {
    kind: 'toolOutput',
    callId: 'tool-buffered',
    stream: 'stdout',
    delta: 'out',
  },
  '22'
)
replacementBuffer.push(
  {
    kind: 'toolOutput',
    callId: 'tool-buffered',
    stream: 'stderr',
    delta: 'err',
  },
  '23'
)
assert.deepEqual(coalesceDeltas(replacementBuffer.drain().deltas), [
  {
    kind: 'toolArgumentsDelta',
    callId: 'tool-buffered',
    delta: '{"command":"new"}',
  },
  {
    kind: 'toolOutput',
    callId: 'tool-buffered',
    parts: [
      { stream: 'stdout', delta: 'out' },
      { stream: 'stderr', delta: 'err' },
    ],
  },
])

const reducerFixturePath = path.resolve(
  process.cwd(),
  '..',
  'crates',
  'astrcode-protocol',
  'fixtures',
  'conversation-reducer.json'
)
const reducerFixture = JSON.parse(fs.readFileSync(reducerFixturePath, 'utf8'))
const reducerInitialState = {
  blocks: reducerFixture.initialBlocks,
  control: null,
  cursor: '1',
  compactSubmitting: false,
  agentSessions: [],
  pendingAskUserQuestions: {},
  resolvedAskUserCallIds: {},
  pendingAskUserRefreshInFlight: false,
  askUserEventRevision: 0,
  transientHint: null,
}
const reducerPatch = reduceConversationDeltas(
  reducerInitialState,
  reducerFixture.envelopes.map((envelope) => envelope.delta),
  reducerFixture.envelopes.at(-1).cursor.value
)
assert.deepEqual(
  {
    ...reducerInitialState,
    ...reducerPatch,
    compactSubmitting: undefined,
    pendingAskUserQuestions: undefined,
    resolvedAskUserCallIds: undefined,
    pendingAskUserRefreshInFlight: undefined,
    askUserEventRevision: undefined,
    transientHint: undefined,
    settledToolCount: undefined,
    settledMutationCount: undefined,
  },
  {
    ...reducerFixture.expected,
    compactSubmitting: undefined,
    pendingAskUserQuestions: undefined,
    resolvedAskUserCallIds: undefined,
    pendingAskUserRefreshInFlight: undefined,
    askUserEventRevision: undefined,
    transientHint: undefined,
    settledToolCount: undefined,
    settledMutationCount: undefined,
  },
  'the frontend reducer must converge to the shared wire fixture state'
)

console.log('delta coalescing tests passed')

// Runtime call identities separate repeated provider IDs; late preview frames cannot undo settlement.
const priorTool = {
  kind: 'toolCall',
  id: 'runtime-old',
  name: 'shell',
  arguments: 'echo old',
  text: 'old result',
  status: 'complete',
}
let lifecycle = { ...frameState, blocks: [priorTool], transientBlockOwners: {} }
const applyLifecycle = (deltas) => {
  lifecycle = { ...lifecycle, ...reduceConversationDeltas(lifecycle, deltas) }
}
applyLifecycle([
  {
    kind: 'appendTransientBlock',
    turnId: 'new-turn',
    block: {
      kind: 'toolCall',
      id: 'runtime-new',
      name: 'shell',
      arguments: '',
      text: '',
      status: 'preparing',
    },
  },
])
applyLifecycle([
  { kind: 'toolArgumentsDelta', callId: 'runtime-new', delta: '{"command":' },
  { kind: 'toolArgumentsDelta', callId: 'runtime-new', delta: '"echo new"}' },
])
assert.equal(lifecycle.blocks[1].arguments, '{"command":"echo new"}')
assert.equal(lifecycle.blocks[1].status, 'preparing')
applyLifecycle([
  { kind: 'appendBlock', block: { ...lifecycle.blocks[1], status: 'pending' } },
])
assert.equal(lifecycle.blocks[1].status, 'pending')
applyLifecycle([{ kind: 'toolExecutionStarted', callId: 'runtime-new' }])
assert.equal(lifecycle.blocks[1].status, 'running')
applyLifecycle([
  {
    kind: 'toolCallSettled',
    callId: 'runtime-new',
    status: 'interrupted',
    text: 'process stopped',
  },
])
assert.equal(lifecycle.blocks[1].arguments, '{"command":"echo new"}')
applyLifecycle([
  { kind: 'toolArgumentsDelta', callId: 'runtime-new', delta: 'stale' },
  { kind: 'toolExecutionStarted', callId: 'runtime-new' },
  {
    kind: 'toolOutput',
    callId: 'runtime-new',
    stream: 'stdout',
    delta: 'stale output',
  },
  {
    kind: 'appendTransientBlock',
    turnId: 'new-turn',
    block: { ...lifecycle.blocks[1], status: 'preparing' },
  },
  { kind: 'toolCallPreviewDiscarded', callId: 'runtime-new' },
])
assert.equal(lifecycle.blocks[1].status, 'interrupted')
assert.equal(lifecycle.blocks[1].text, 'process stopped')
assert.deepEqual(lifecycle.blocks[0], priorTool)
applyLifecycle([
  {
    kind: 'appendTransientBlock',
    turnId: 'new-turn',
    block: {
      kind: 'toolCall',
      id: 'runtime-cancelled',
      name: 'shell',
      arguments: '',
      text: '',
      status: 'preparing',
    },
  },
])
applyLifecycle([
  { kind: 'toolCallPreviewDiscarded', callId: 'runtime-cancelled' },
  { kind: 'clearTransientBlocks', turnId: 'new-turn' },
])
assert.equal(lifecycle.blocks.length, 2)
assert.deepEqual(lifecycle.blocks[0], priorTool)

{
  const effectCalls = []
  applyConversationDeltaEffects(
    [
      {
        kind: 'appendBlock',
        block: { kind: 'user', id: 'u-1', text: 'hi', attachments: [] },
      },
      { kind: 'extensionRegistryChanged' },
      { kind: 'rehydrateRequired' },
    ],
    () => ({
      activeSessionId: 'session-1',
      refreshSessions: async () => {
        effectCalls.push('refreshSessions')
      },
      refreshExtensionData: async () => {
        effectCalls.push('refreshExtensionData')
      },
      refreshCommands: async () => {
        effectCalls.push('refreshCommands')
      },
      returnToLatestConversation: async () => {
        effectCalls.push('returnToLatestConversation')
      },
      switchSession: async () => {
        effectCalls.push('switchSession')
      },
    })
  )
  assert.deepEqual(effectCalls, [
    'refreshSessions',
    'refreshExtensionData',
    'refreshCommands',
    'returnToLatestConversation',
  ])
}

// settledToolCount / settledMutationCount track tool settlements O(1).
{
  let mutationState = {
    ...frameState,
    blocks: [],
    transientBlockOwners: {},
    settledToolCount: 0,
    settledMutationCount: 0,
  }
  const apply = (deltas) => {
    const patch = reduceConversationDeltas(mutationState, deltas)
    mutationState = { ...mutationState, ...patch }
    return patch
  }

  // Read-only tool settling bumps settledToolCount but not settledMutationCount.
  let patch = apply([
    {
      kind: 'appendBlock',
      block: {
        kind: 'toolCall',
        id: 'read-1',
        name: 'read',
        arguments: '{}',
        text: '',
        status: 'running',
      },
    },
    {
      kind: 'toolCallSettled',
      callId: 'read-1',
      status: 'complete',
      text: 'ok',
    },
  ])
  assert.equal(patch.settledToolCount, 1)
  assert.equal(patch.settledMutationCount, undefined)
  assert.equal(mutationState.settledMutationCount, 0)

  // Mutating tool settling transitions 0 -> 1 once, and repeat terminal updates do not double-count.
  patch = apply([
    {
      kind: 'appendBlock',
      block: {
        kind: 'toolCall',
        id: 'edit-1',
        name: 'edit',
        arguments: '{}',
        text: '',
        status: 'running',
      },
    },
  ])
  assert.equal(patch.settledMutationCount, undefined)
  patch = apply([
    {
      kind: 'toolCallSettled',
      callId: 'edit-1',
      status: 'complete',
      text: 'edited',
    },
  ])
  assert.equal(patch.settledToolCount, 2)
  assert.equal(patch.settledMutationCount, 1)
  patch = apply([
    {
      kind: 'toolCallSettled',
      callId: 'edit-1',
      status: 'complete',
      text: 'edited again',
    },
  ])
  assert.equal(patch.settledToolCount, undefined)
  assert.equal(patch.settledMutationCount, undefined)
  assert.equal(mutationState.settledMutationCount, 1)

  // Direct terminal finalizeBlock for a mutating tool increments both counters.
  patch = apply([
    {
      kind: 'finalizeBlock',
      block: {
        kind: 'toolCall',
        id: 'write-1',
        name: 'write',
        arguments: '{}',
        text: 'written',
        status: 'complete',
      },
    },
  ])
  assert.equal(patch.settledToolCount, 3)
  assert.equal(patch.settledMutationCount, 2)
}
