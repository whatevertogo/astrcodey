import assert from 'node:assert/strict'
import fs from 'node:fs'
import {
  ProtocolDecodeError,
  decodeConversationBlock,
  decodeConversationDelta,
  decodeConversationItemsPage,
  decodeConversationState,
  decodeConversationStreamEnvelope,
  decodeGlobalRuntimeEvent,
} from '../../target/frontend-contract/services/protocol.js'

const fixturePath = new URL(
  '../../crates/astrcode-protocol/fixtures/conversation-stream.json',
  import.meta.url
)

const fixture = JSON.parse(fs.readFileSync(fixturePath, 'utf8'))

assert.equal(fixture.length, 5)

const patch = decodeConversationStreamEnvelope(fixture[0])
assert.equal(patch.delta.kind, 'patchBlock')
assert.equal(patch.delta.blockId, 'assistant-1')
assert.equal(patch.delta.textDelta, 'hello')

const finalize = decodeConversationStreamEnvelope(fixture[1])
assert.equal(finalize.delta.kind, 'finalizeBlock')
assert.equal(finalize.delta.block.kind, 'assistant')
assert.equal(finalize.delta.block.text, 'complete answer')
assert.equal(finalize.delta.block.storageSeq, 3)
assert.equal(finalize.delta.block.status, 'complete')

const rehydrate = decodeConversationStreamEnvelope(fixture[2])
assert.equal(rehydrate.delta.kind, 'rehydrateRequired')

const toolOutput = decodeConversationStreamEnvelope(fixture[3])
assert.equal(toolOutput.delta.kind, 'toolOutput')
assert.equal(toolOutput.delta.callId, 'tool-1')
assert.equal(toolOutput.delta.stream, 'stdout')
assert.equal(toolOutput.delta.delta, 'tool output')

const toolArgumentsDelta = decodeConversationStreamEnvelope(fixture[4])
assert.equal(toolArgumentsDelta.delta.kind, 'toolArgumentsDelta')
assert.equal(toolArgumentsDelta.delta.callId, 'tool-1')
assert.equal(toolArgumentsDelta.delta.delta, 'Cargo.toml')

const transientTool = decodeConversationDelta({
  kind: 'appendTransientBlock',
  turnId: 'turn-1',
  block: {
    kind: 'toolCall',
    id: 'tool-preview',
    name: 'read',
    arguments: '',
    text: '',
    status: 'preparing',
  },
})
assert.equal(transientTool.kind, 'appendTransientBlock')
assert.equal(transientTool.turnId, 'turn-1')
assert.equal(transientTool.block.id, 'tool-preview')
assert.deepEqual(
  decodeConversationDelta({ kind: 'clearTransientBlocks', turnId: 'turn-1' }),
  { kind: 'clearTransientBlocks', turnId: 'turn-1' }
)

const agentSession = decodeConversationStreamEnvelope({
  sessionId: 'parent-session',
  cursor: { value: '8' },
  delta: {
    kind: 'agentSessionUpdated',
    agentSession: {
      kind: 'spawned',
      childSessionId: 'child-session',
      toolCallId: 'tool-call-1',
      agentName: 'explorer',
      task: 'inspect code',
    },
  },
})
assert.equal(agentSession.delta.kind, 'agentSessionUpdated')
assert.equal(agentSession.delta.agentSession.toolCallId, 'tool-call-1')
assert.equal(agentSession.delta.agentSession.kind, 'spawned')

const progressAgentSession = decodeConversationStreamEnvelope({
  sessionId: 'parent-session',
  cursor: { value: '9' },
  delta: {
    kind: 'agentSessionUpdated',
    agentSession: {
      kind: 'progress',
      childSessionId: 'child-session',
      phase: 'thinking',
    },
  },
})
assert.equal(progressAgentSession.delta.kind, 'agentSessionUpdated')
assert.equal(progressAgentSession.delta.agentSession.kind, 'progress')
assert.equal(progressAgentSession.delta.agentSession.phase, 'thinking')
assert.equal(progressAgentSession.delta.agentSession.currentTool, undefined)

const approvalRequested = decodeConversationStreamEnvelope({
  sessionId: 'session-1',
  cursor: { value: '11' },
  delta: {
    kind: 'toolApprovalRequested',
    approval: {
      callId: 'tool-approval',
      effectiveArguments: { command: 'git status' },
      prompt: 'Run shell command?',
      ruleKey: 'shell:write',
    },
  },
})
assert.equal(approvalRequested.delta.kind, 'toolApprovalRequested')
assert.equal(approvalRequested.delta.approval.callId, 'tool-approval')
assert.equal(approvalRequested.delta.approval.ruleKey, 'shell:write')

const approvalResolved = decodeConversationStreamEnvelope({
  sessionId: 'session-1',
  cursor: { value: '12' },
  delta: {
    kind: 'toolApprovalResolved',
    callId: 'tool-approval',
    decision: 'allow_once',
  },
})
assert.equal(approvalResolved.delta.kind, 'toolApprovalResolved')
assert.equal(approvalResolved.delta.decision, 'allow_once')

assert.throws(
  () =>
    decodeConversationStreamEnvelope({
      sessionId: 'session-1',
      cursor: { value: '3' },
      delta: { kind: 'patchBlock', blockId: 'assistant-1' },
    }),
  ProtocolDecodeError
)

assert.throws(
  () =>
    decodeConversationStreamEnvelope({
      sessionId: 'session-1',
      cursor: { value: '3' },
      delta: {
        kind: 'appendBlock',
        block: { kind: 'assistant', text: 'missing id', status: 'streaming' },
      },
    }),
  ProtocolDecodeError
)

assert.throws(() => decodeConversationStreamEnvelope(null), ProtocolDecodeError)

assert.throws(
  () =>
    decodeConversationStreamEnvelope({
      sessionId: 's',
      cursor: 'not-an-object',
      delta: fixture[0].delta,
    }),
  ProtocolDecodeError
)

assert.throws(
  () =>
    decodeConversationStreamEnvelope({
      sessionId: 's',
      cursor: { value: '1' },
      delta: { kind: 'not-a-real-delta' },
    }),
  ProtocolDecodeError
)

const userWithoutAttachments = {
  kind: 'user',
  id: 'u-1',
  text: 'hello',
}
assert.throws(
  () => decodeConversationBlock(userWithoutAttachments),
  ProtocolDecodeError
)
const userWithEmptyAttachments = decodeConversationBlock({
  ...userWithoutAttachments,
  attachments: [],
})
assert.equal(userWithEmptyAttachments.kind, 'user')
assert.deepEqual(userWithEmptyAttachments.attachments, [])

for (const status of ['failed', 'cancelled']) {
  const toolBlock = decodeConversationBlock({
    kind: 'toolCall',
    id: `tool-${status}`,
    name: 'probe',
    arguments: '{}',
    text: status,
    status,
  })
  assert.equal(toolBlock.kind, 'toolCall')
  assert.equal(toolBlock.status, status)
}

assert.throws(
  () =>
    decodeConversationBlock({
      kind: 'toolCall',
      id: 'tool-error',
      name: 'probe',
      arguments: '{}',
      text: 'error',
      status: 'error',
    }),
  ProtocolDecodeError
)

const toolWithApproval = decodeConversationBlock({
  kind: 'toolCall',
  id: 'tool-approval',
  name: 'shell',
  arguments: 'git push',
  text: '',
  status: 'pending',
  approval: {
    callId: 'tool-approval',
    effectiveArguments: { command: 'git status' },
    prompt: 'Run shell command?',
    ruleKey: 'shell:write',
  },
})
assert.equal(toolWithApproval.kind, 'toolCall')
assert.equal(toolWithApproval.approval?.prompt, 'Run shell command?')

assert.throws(
  () =>
    decodeConversationBlock({
      kind: 'assistant',
      id: 'assistant-invalid-status',
      text: '',
      status: 'failed',
    }),
  ProtocolDecodeError
)

const state = decodeConversationState({
  sessionId: 's-1',
  sessionTitle: 'title',
  cursor: { value: '8' },
  control: {
    phase: 'idle',
    canSubmitPrompt: true,
    canRequestCompact: false,
    retryStatus: {
      status: 503,
      attempt: 2,
      maxRetries: 5,
      delayMs: 2000,
    },
  },
  transientBlocks: [
    { kind: 'assistant', id: 'streaming', text: 'hello', status: 'streaming' },
  ],
  agentSessions: [
    {
      childSessionId: 'child-session',
      toolCallId: 'tool-call-1',
      agentName: 'explorer',
      task: 'inspect code',
      status: 'running',
    },
  ],
})
assert.equal(state.transientBlocks[0].id, 'streaming')
assert.equal(state.agentSessions[0].agentName, 'explorer')
assert.deepEqual(state.control.retryStatus, {
  status: 503,
  attempt: 2,
  maxRetries: 5,
  delayMs: 2000,
})

const itemsPage = decodeConversationItemsPage({
  items: [
    { kind: 'user', id: 'u-1', text: 'prior message', attachments: [] },
    {
      kind: 'assistant',
      id: 'a-1',
      text: 'reply',
      status: 'complete',
    },
  ],
  olderCursor: { value: 'timeline-v1:2' },
  hasOlder: true,
  snapshotCursor: { value: '8' },
})
assert.equal(itemsPage.items.length, 2)
assert.equal(itemsPage.olderCursor?.value, 'timeline-v1:2')

const transportRetryState = decodeConversationState({
  ...state,
  control: {
    ...state.control,
    retryStatus: {
      attempt: 1,
      maxRetries: 3,
      delayMs: 500,
    },
  },
})
assert.deepEqual(transportRetryState.control.retryStatus, {
  status: undefined,
  attempt: 1,
  maxRetries: 3,
  delayMs: 500,
})

for (const [description, decode] of [
  [
    'unknown agent status',
    () =>
      decodeConversationState({
        ...state,
        agentSessions: [
          {
            childSessionId: 'child',
            agentName: 'worker',
            task: 'test',
            status: 'future',
          },
        ],
      }),
  ],
  [
    'recap without its required source',
    () =>
      decodeConversationBlock({
        kind: 'recap',
        id: 'recap-1',
        text: 'summary',
      }),
  ],
  [
    'compact summary without token counts',
    () =>
      decodeConversationBlock({
        kind: 'compactSummary',
        id: 'compact-1',
        summary: 'summary',
        trigger: 'manual',
      }),
  ],
  [
    'conversation state without agent sessions',
    () =>
      decodeConversationState({
        ...state,
        agentSessions: undefined,
      }),
  ],
]) {
  assert.throws(decode, ProtocolDecodeError, description)
}

assert.deepEqual(decodeConversationDelta({ kind: 'sessionDeleted' }), {
  kind: 'sessionDeleted',
})

assert.deepEqual(
  decodeGlobalRuntimeEvent({
    kind: 'sessionCreated',
    sessionId: 'sess-1',
    workingDir: '/repo',
  }),
  {
    kind: 'sessionCreated',
    sessionId: 'sess-1',
    workingDir: '/repo',
  }
)
assert.deepEqual(
  decodeGlobalRuntimeEvent({
    kind: 'sessionCreated',
    sessionId: 'sess-child',
    workingDir: '/repo',
    parentSessionId: 'sess-1',
  }),
  {
    kind: 'sessionCreated',
    sessionId: 'sess-child',
    workingDir: '/repo',
    parentSessionId: 'sess-1',
  }
)
assert.deepEqual(
  decodeGlobalRuntimeEvent({ kind: 'sessionDeleted', sessionId: 'sess-1' }),
  { kind: 'sessionDeleted', sessionId: 'sess-1' }
)
assert.deepEqual(
  decodeGlobalRuntimeEvent({
    kind: 'sessionUpdated',
    sessionId: 'sess-1',
    modelChanged: true,
  }),
  {
    kind: 'sessionUpdated',
    sessionId: 'sess-1',
    modelChanged: true,
  }
)
for (const kind of [
  'configChanged',
  'extensionRegistryChanged',
  'resyncRequired',
]) {
  assert.deepEqual(decodeGlobalRuntimeEvent({ kind }), { kind })
}
assert.throws(
  () => decodeGlobalRuntimeEvent({ kind: 'unknownEvent' }),
  ProtocolDecodeError
)
assert.throws(
  () =>
    decodeGlobalRuntimeEvent({
      kind: 'sessionUpdated',
      sessionId: 'sess-1',
    }),
  ProtocolDecodeError
)
