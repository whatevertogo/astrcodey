import assert from 'node:assert/strict'

import {
  activityGroupSummary,
  assistantRunCompletedReply,
  assistantRunCopyText,
  assistantVisibleText,
  buildAssistantRunModel,
  buildMessageListItems,
  collectResolvedWorkbenchViews,
  groupProcessEntries,
  processSummaryTitle,
  resolveToolWorkbenchView,
  toolActivityFor,
  workbenchViewFor,
} from '../../target/frontend-assistant-run/assistantRunModel.js'
import {
  pendingAskUserHasVisibleBlock,
  recoveredAskUserBlock,
  remainingAutoSelectSeconds,
} from '../../target/frontend-assistant-run/tools/askUser.js'

function assistant(id, text, status = 'complete', extra = {}) {
  return { kind: 'assistant', id, text, status, ...extra }
}

function tool(id, name, status = 'complete', extra = {}) {
  return {
    kind: 'toolCall',
    id,
    name,
    arguments: '',
    text: '',
    status,
    ...extra,
  }
}

const runWithThinkingToolFinal = buildAssistantRunModel([
  assistant('a1', 'starting', 'complete', { reasoningContent: 'read files' }),
  tool('t1', 'read', 'complete', {
    argumentsJson: { path: '/tmp/example.ts' },
    metadata: { path: '/tmp/example.ts', durationMs: 1200 },
  }),
  assistant('a2', 'final answer'),
])

assert.equal(runWithThinkingToolFinal.finalReplyBlock?.id, 'a2')
assert.deepEqual(
  runWithThinkingToolFinal.processEntries.map((entry) => entry.type),
  ['thinking', 'tool']
)
assert.deepEqual(
  runWithThinkingToolFinal.segments.map((segment) => segment.type),
  ['process', 'content', 'process', 'content']
)
assert.equal(
  runWithThinkingToolFinal.segments[1].block.id,
  'a1',
  'intermediate visible assistant text should remain visible'
)
assert.equal(runWithThinkingToolFinal.status, 'complete')
assert.equal(
  processSummaryTitle(runWithThinkingToolFinal.segments[2]),
  '已处理 1s'
)
assert.equal(
  runWithThinkingToolFinal.processEntries[1].activity.label,
  'example.ts'
)

const onlyTool = buildAssistantRunModel([
  tool('t2', 'shell', 'complete', {
    arguments: '{"command":"npm run check"}',
    argumentsJson: { command: 'npm run check' },
    metadata: { durationMs: 62000 },
  }),
])

assert.equal(onlyTool.finalReplyBlock, null)
assert.deepEqual(
  onlyTool.processEntries.map((entry) => entry.type),
  ['tool']
)
assert.deepEqual(
  onlyTool.segments.map((segment) => segment.type),
  ['process']
)
assert.equal(processSummaryTitle(onlyTool.segments[0]), '已处理 1m 2s')

const onlyFinal = buildAssistantRunModel([assistant('a3', 'just final')])
assert.equal(onlyFinal.finalReplyBlock?.id, 'a3')
assert.equal(onlyFinal.processEntries.length, 0)
assert.deepEqual(
  onlyFinal.segments.map((segment) => segment.type),
  ['content']
)
assert.equal(onlyFinal.status, 'complete')

const streamingRun = buildAssistantRunModel([
  tool('t3', 'shell', 'running', {
    argumentsJson: { command: 'cargo test' },
  }),
])

assert.equal(streamingRun.status, 'streaming')
assert.equal(streamingRun.hasStreamingWork, true)
assert.equal(processSummaryTitle(streamingRun.segments[0]), '处理中')

for (const [status, expectedRunStatus] of [
  ['failed', 'error'],
  ['cancelled', 'complete'],
]) {
  const terminalRun = buildAssistantRunModel([
    tool(`terminal-${status}`, 'shell', status),
  ])
  assert.equal(terminalRun.status, expectedRunStatus)
  assert.equal(terminalRun.hasStreamingWork, false)
  assert.equal(terminalRun.hasAttention, false)
}

const messageItems = buildMessageListItems([
  { kind: 'user', id: 'u1', text: 'hi' },
  assistant('a4', 'thinking', 'complete'),
  tool('t4', 'read', 'complete'),
  assistant('a5', 'reply', 'streaming'),
  { kind: 'systemNote', id: 's1', text: 'note' },
])

assert.deepEqual(
  messageItems.map((item) => item.type),
  ['block', 'assistantRun', 'block', 'forkRow']
)
assert.equal(messageItems[1].id, 'assistant-run:a4')

const extendedMessageItems = buildMessageListItems([
  { kind: 'user', id: 'u1', text: 'hi' },
  assistant('a4', 'thinking', 'complete'),
  tool('t4', 'read', 'complete'),
  assistant('a5', 'reply', 'complete', { storageSeq: 42 }),
])
assert.equal(
  extendedMessageItems[1].id,
  messageItems[1].id,
  'appending work must not remount the active assistant run'
)
assert.deepEqual(
  extendedMessageItems.map((item) => item.type),
  ['block', 'assistantRun'],
  'an assistant run already provides the session-end fork action'
)

const unactionableRunItems = buildMessageListItems([
  { kind: 'user', id: 'u2', text: 'hi' },
  assistant('a6', 'reply', 'complete'),
])
assert.equal(
  unactionableRunItems.at(-1)?.type,
  'forkRow',
  'keep the session-level fork fallback when a reply has no storage sequence'
)
assert.equal(
  assistantRunCompletedReply(unactionableRunItems[1].blocks)?.id,
  'a6',
  'a completed reply without a storage sequence must still expose copy actions'
)

const longRunBlocks = [
  assistant('a-long', ''),
  ...Array.from({ length: 50 }, (_, index) => tool(`t-long-${index}`, 'read')),
  assistant('a-long-final', 'finished', 'complete', { storageSeq: 99 }),
]
const longRunItems = buildMessageListItems([
  { kind: 'user', id: 'u-long', text: 'inspect everything' },
  ...longRunBlocks,
])
const longRunModel = buildAssistantRunModel(longRunBlocks)
assert.equal(longRunItems[1].id, 'assistant-run:a-long')
const longRunChunks = longRunItems.filter(
  (item) => item.type === 'assistantRun'
)
assert.equal(longRunChunks.length, 2)
assert.ok(
  longRunChunks.every((item) => item.blocks.length <= 32),
  'a long assistant run must be split into bounded virtual list items'
)
assert.equal(longRunChunks[0].actionBlocks, null)
assert.equal(
  longRunChunks[1].actionBlocks?.length,
  longRunBlocks.length,
  'only the final chunk owns actions for the complete logical run'
)
assert.ok(
  longRunChunks[1].actionBlocks?.every(
    (block, index) => block === longRunBlocks[index]
  )
)
assert.equal(
  longRunItems.at(-1),
  longRunChunks[1],
  'the final chunk must keep the turn action instead of adding a fallback row'
)
assert.equal(longRunModel.segments[0].id, 'process:t-long-0')
assert.equal(longRunModel.processEntries.length, 50)

// Multi-chunk run whose visible text lives in an earlier chunk must still
// detect the inline fork action and avoid appending a duplicate forkRow.
const multiChunkEmptyFinalItems = buildMessageListItems([
  { kind: 'user', id: 'u-multi', text: 'run many tools' },
  assistant('a-multi-early', 'summary from chunk 1', 'complete'),
  ...Array.from({ length: 35 }, (_, index) => tool(`t-multi-${index}`, 'read')),
  assistant('a-multi-final', '', 'complete', { storageSeq: 123 }),
])
assert.equal(
  multiChunkEmptyFinalItems.some((item) => item.type === 'forkRow'),
  false,
  'a multi-chunk completed run with inline fork actions must not append a duplicate forkRow'
)

const latestPageBlocks = Array.from({ length: 40 }, (_, index) =>
  tool(`latest-page-${index}`, 'read')
)
const latestPageBreaks = new Set([latestPageBlocks[0].id])
const latestPageItems = buildMessageListItems(
  latestPageBlocks,
  latestPageBreaks
).filter((item) => item.type === 'assistantRun')
const allPrependedPageItems = buildMessageListItems(
  [
    ...Array.from({ length: 17 }, (_, index) =>
      tool(`older-page-${index}`, 'read')
    ),
    ...latestPageBlocks,
  ],
  latestPageBreaks
)
const prependedPageItems = allPrependedPageItems.filter(
  (item) =>
    item.type === 'assistantRun' &&
    item.blocks[0]?.id.startsWith('latest-page-')
)
assert.deepEqual(
  prependedPageItems.map((item) => item.id),
  latestPageItems.map((item) => item.id),
  'prepending a page must preserve the existing page virtual row identities'
)
assert.ok(
  allPrependedPageItems
    .filter(
      (item) =>
        item.type === 'assistantRun' &&
        item.blocks[0]?.id.startsWith('older-page-')
    )
    .every((item) => item.actionBlocks === null),
  'a page boundary must not create a false completed-turn action'
)
assert.equal(
  allPrependedPageItems.filter((item) => item.type === 'assistantRun').at(-1)
    ?.actionBlocks?.length,
  57,
  'only the final page segment owns actions for the complete logical run'
)

assert.equal(
  assistantVisibleText(
    assistant('a7', 'visible', 'complete', { reasoningContent: 'hidden' })
  ),
  'visible'
)

const streamingReasoningOnly = assistant('a-stream', '', 'streaming', {
  reasoningContent: 'plan',
})
const reasoningOnlyModel = buildAssistantRunModel([streamingReasoningOnly])
assert.equal(reasoningOnlyModel.status, 'streaming')
assert.equal(
  reasoningOnlyModel.finalReplyBlock,
  null,
  'reasoning-only streaming block must not emit visible content'
)
assert.equal(assistantVisibleText(streamingReasoningOnly), '')
assert.equal(reasoningOnlyModel.processEntries[0]?.type, 'thinking')
assert.equal(reasoningOnlyModel.processEntries[0]?.entry.text, 'plan')

const streamingVisibleChunks = ['hello', 'hello world']
for (const chunk of streamingVisibleChunks) {
  const streamingBlock = assistant('a-stream', chunk, 'streaming', {
    reasoningContent: 'plan',
  })
  const model = buildAssistantRunModel([streamingBlock])
  assert.equal(model.status, 'streaming')
  assert.equal(model.finalReplyBlock?.id, 'a-stream')
}
assert.equal(
  assistantVisibleText(
    assistant('a-stream', streamingVisibleChunks[1], 'streaming', {
      reasoningContent: 'plan',
    })
  ),
  'hello world'
)

assert.equal(
  assistantRunCopyText([
    assistant('a-copy-1', 'progress', 'complete', {
      reasoningContent: 'hidden',
    }),
    tool('t-copy', 'read'),
    assistant('a-copy-2', 'final answer', 'complete', { storageSeq: 42 }),
  ]),
  'progress\n\nfinal answer',
  'copying a completed turn must include visible assistant text without thinking or tool output'
)
assert.equal(
  assistantRunCompletedReply([
    assistant('a-action', 'reply', 'complete', { storageSeq: 42 }),
  ])?.storageSeq,
  42
)

assert.equal(
  remainingAutoSelectSeconds(
    {
      sessionId: 'session-1',
      callId: 'call-1',
      questions: [],
      autoSelectAt: 1_060_000,
      serverTime: 1_000_000,
      receivedAtMonotonic: 5_000,
    },
    35_000
  ),
  30,
  'countdown must use server-relative time instead of the client wall clock'
)

const recoveredPendingQuestion = {
  sessionId: 'session-1',
  callId: 'ask-user-1',
  questions: [
    {
      header: 'Scope',
      question: 'Which option?',
      options: [
        { label: 'A', description: 'First option' },
        { label: 'B', description: 'Second option' },
      ],
    },
  ],
  metadata: { source: 'reconnect' },
  receivedAtMonotonic: 0,
}
const recoveredBlock = recoveredAskUserBlock(recoveredPendingQuestion)

assert.equal(
  pendingAskUserHasVisibleBlock([], recoveredPendingQuestion),
  false,
  'a pending snapshot without its lost live tool block needs recovery rendering'
)
assert.equal(recoveredBlock.id, recoveredPendingQuestion.callId)
assert.equal(recoveredBlock.name, 'askUser')
assert.equal(recoveredBlock.status, 'running')
assert.deepEqual(recoveredBlock.argumentsJson, {
  questions: recoveredPendingQuestion.questions,
  metadata: recoveredPendingQuestion.metadata,
})
assert.equal(
  pendingAskUserHasVisibleBlock([recoveredBlock], recoveredPendingQuestion),
  true,
  'an existing streaming askUser block must suppress duplicate recovery UI'
)
assert.equal(
  pendingAskUserHasVisibleBlock(
    [tool(recoveredPendingQuestion.callId, 'askUser', 'complete')],
    recoveredPendingQuestion
  ),
  false,
  'a reused call id with only an old terminal block still needs recovery rendering'
)

for (const status of ['error', 'cancelled']) {
  const partial = [assistant(`partial-${status}`, 'partial answer', status)]
  assert.equal(buildAssistantRunModel(partial).status, status)
  assert.equal(assistantRunCompletedReply(partial), null)
  assert.equal(assistantRunCopyText(partial), 'partial answer')
}

// Low-noise activity timeline: actual tool names, line ranges, shell intent/exitCode, grouping
const readWithRange = toolActivityFor(
  tool('read-range', 'read', 'complete', {
    argumentsJson: {
      path: 'crates/astrcode-runtime/src/bootstrap/runtime_app.rs',
    },
    metadata: {
      path: 'crates/astrcode-runtime/src/bootstrap/runtime_app.rs',
      startLine: 1,
      shownLines: 111,
      totalLines: 111,
    },
  })
)
assert.equal(readWithRange.toolName, 'read')
assert.equal(readWithRange.label, 'runtime_app.rs')
assert.equal(readWithRange.lineRange, '#L1-111')
assert.equal(readWithRange.lineStart, 1)
assert.equal(readWithRange.lineEnd, 111)

const failedShellWithIntent = toolActivityFor(
  tool('shell-fail', 'shell', 'failed', {
    argumentsJson: {
      command: 'rg -n WorkbenchViewDto crates/',
      intent: 'locate WorkbenchViewDto and mapping functions',
    },
    metadata: {
      exitCode: 1,
      durationMs: 1200,
    },
  })
)
assert.equal(failedShellWithIntent.toolName, 'shell')
assert.equal(
  failedShellWithIntent.label,
  'locate WorkbenchViewDto and mapping functions'
)
assert.equal(failedShellWithIntent.exitStatus, 'Exited with code 1')

const customTerminalTool = toolActivityFor(
  tool('acme-deploy', 'acme_deploy', 'complete', {
    argumentsJson: { target: 'prod' },
    metadata: { presentation: 'terminal', command: 'deploy --prod' },
  })
)
assert.equal(customTerminalTool.kind, 'command')
assert.equal(customTerminalTool.toolName, 'acme_deploy')
assert.equal(customTerminalTool.label, 'deploy --prod')

const groupedTimeline = groupProcessEntries([
  { type: 'tool', id: 'r1', activity: readWithRange },
  { type: 'tool', id: 'r2', activity: readWithRange },
  { type: 'tool', id: 's1', activity: failedShellWithIntent },
  {
    type: 'thinking',
    id: 'th-1',
    entry: {
      key: 'th-1',
      blockId: 'a1',
      text: 'check results',
      streaming: false,
    },
  },
  { type: 'tool', id: 'c1', activity: customTerminalTool },
])
assert.deepEqual(
  groupedTimeline.map((node) => node.type),
  ['toolGroup', 'thinking', 'toolGroup']
)
assert.equal(groupedTimeline[0].summary, 'read ×2 · shell')
assert.equal(groupedTimeline[0].hasError, true)
assert.equal(
  activityGroupSummary([readWithRange, failedShellWithIntent]),
  'read · shell'
)

const compactingManualItems = buildMessageListItems(
  [{ kind: 'user', id: 'u-compact', text: 'hello' }],
  new Set(),
  { isCompacting: true, manualCompact: true }
)
assert.deepEqual(
  compactingManualItems.map((item) => item.type),
  ['block', 'compacting'],
  'compacting should append the live indicator and suppress the trailing fork row'
)
assert.equal(compactingManualItems[1].manual, true)

const compactingAutoEmptyItems = buildMessageListItems([], new Set(), {
  isCompacting: true,
  manualCompact: false,
})
assert.deepEqual(compactingAutoEmptyItems, [
  { type: 'compacting', id: 'compacting-indicator', manual: false },
])

// Generic ToolResult workbenchView contract
const planActivity = toolActivityFor(
  tool('plan-1', 'upsertSessionPlan', 'complete', {
    metadata: {
      path: '/sessions/s1/extension_data/astrcode-mode/plan/plan.md',
      operation: 'create',
      workbenchView: {
        extensionId: 'astrcode-mode',
        viewId: 'plan',
        label: 'Implementation Plan',
      },
    },
  })
)
assert.equal(planActivity.label, 'Implementation Plan')
assert.deepEqual(planActivity.workbenchView, {
  extensionId: 'astrcode-mode',
  viewId: 'plan',
  label: 'Implementation Plan',
})

const customReportActivity = toolActivityFor(
  tool('report-1', 'runBench', 'complete', {
    metadata: {
      presentation: 'terminal',
      command: 'bench --all',
      workbenchView: {
        extensionId: 'acme-bench',
        viewId: 'report',
      },
    },
  })
)
assert.equal(customReportActivity.kind, 'command')
assert.deepEqual(customReportActivity.workbenchView, {
  extensionId: 'acme-bench',
  viewId: 'report',
})

assert.equal(workbenchViewFor({ workbenchView: { viewId: 'plan' } }), undefined)
assert.equal(
  workbenchViewFor({
    workbenchView: { extensionId: 'astrcode-mode', viewId: '   ' },
  }),
  undefined
)
assert.equal(workbenchViewFor({ workbenchView: 'bad' }), undefined)

const mockExtensions = [
  {
    extensionId: 'astrcode-mode',
    enabled: true,
    loaded: true,
    declaration: {
      workbenchViews: [
        {
          id: 'plan',
          title: 'Implementation Plan',
          icon: 'file-text',
          placement: 'dock_tab',
          order: 10,
        },
      ],
    },
  },
  {
    extensionId: 'acme-bench',
    enabled: true,
    loaded: true,
    declaration: {
      workbenchViews: [
        {
          id: 'report',
          title: 'Benchmark Report',
          icon: 'code',
          placement: 'dock_tab',
          order: 20,
        },
      ],
    },
  },
  {
    extensionId: 'disabled-ext',
    enabled: false,
    loaded: true,
    declaration: {
      workbenchViews: [{ id: 'view', title: 'Hidden', order: 30 }],
    },
  },
]

assert.equal(
  resolveToolWorkbenchView(mockExtensions, customReportActivity.workbenchView)
    ?.label,
  'Benchmark Report',
  'missing label must fall back to the declared WorkbenchView title'
)
assert.equal(
  resolveToolWorkbenchView(mockExtensions, {
    extensionId: 'disabled-ext',
    viewId: 'view',
  }),
  null,
  'disabled extension workbench views must not resolve'
)
assert.equal(
  resolveToolWorkbenchView(mockExtensions, {
    extensionId: 'astrcode-mode',
    viewId: 'unknown',
  }),
  null
)

const planActivityUpdate = toolActivityFor(
  tool('plan-2', 'upsertSessionPlan', 'complete', {
    metadata: {
      workbenchView: {
        extensionId: 'astrcode-mode',
        viewId: 'plan',
        label: 'Updated Plan',
      },
    },
  })
)
const collectedViews = collectResolvedWorkbenchViews(
  [planActivity, customReportActivity, planActivityUpdate],
  mockExtensions
)
assert.deepEqual(
  collectedViews.map((item) => ({
    key: `${item.extensionId}:${item.view.id}`,
    label: item.label,
  })),
  [
    { key: 'astrcode-mode:plan', label: 'Updated Plan' },
    { key: 'acme-bench:report', label: 'Benchmark Report' },
  ],
  'repeated calls to the same workbench view must deduplicate while keeping the latest label'
)
