import assert from 'node:assert/strict'
import { createElement } from 'react'
import { ToolApprovalCard } from '../src/components/Chat/tools/ToolApprovalCard.tsx'
import { renderToStaticMarkup } from 'react-dom/server'

import '../src/components/Chat/tools/builtinRenderers.tsx'
import {
  getToolRenderer,
  registerToolRenderer,
} from '../src/components/Chat/toolRendererRegistry.tsx'

function toolContext(name, args, meta, text = '') {
  return {
    block: {
      kind: 'toolCall',
      id: `${name}-call`,
      name,
      arguments: JSON.stringify(args),
      argumentsJson: args,
      text,
      status: 'complete',
      metadata: meta,
    },
    args,
    meta,
  }
}

const resultContext = toolContext(
  'read_tool_result',
  { artifactId: 'result-abc.txt', byteOffset: 0 },
  {
    artifactId: 'result-abc.txt',
    bytes: 100,
    byteOffset: 20,
    returnedBytes: 20,
    hasMore: true,
    nextByteOffset: 40,
  },
  'artifact page'
)
const resultRenderer = getToolRenderer(resultContext)
assert.equal(resultRenderer?.id, 'builtin:read-tool-result')
const resultMarkup = renderToStaticMarkup(
  resultRenderer.render?.(resultContext)
)
assert.match(resultMarkup, /result-abc\.txt/)
assert.match(resultMarkup, /100 B/)
assert.match(resultMarkup, /20 B/)
assert.match(resultMarkup, /more at byte 40/)

const readContext = toolContext('read', { path: 'src/lib.rs' }, {})
assert.equal(getToolRenderer(readContext)?.id, 'builtin:read')

const globContext = toolContext(
  'glob',
  { pattern: '**/*.rs', path: 'crates' },
  { pattern: '**/*.rs', returned: 2, totalMatches: 4 },
  'crates/a.rs\ncrates/b.rs'
)
const globRenderer = getToolRenderer(globContext)
assert.equal(globRenderer?.id, 'builtin:glob')
const globMarkup = renderToStaticMarkup(globRenderer.render?.(globContext))
assert.match(globMarkup, /\*\*\/\*\.rs/)
assert.match(globMarkup, /2\/4/)

const streamingTodoContext = {
  block: {
    kind: 'toolCall',
    id: 'todo-streaming',
    name: 'todoWrite',
    arguments: '{}',
    argumentsJson: {},
    text: 'raw streaming fallback',
    status: 'running',
    metadata: {},
  },
  args: {},
  meta: {},
}
const todoRenderer = getToolRenderer(streamingTodoContext)
assert.equal(todoRenderer?.id, 'builtin:todoWrite')
assert.equal(
  todoRenderer?.render?.(streamingTodoContext),
  null,
  'streaming todoWrite without parsed items must return null to suppress raw fallback'
)

const todoWithoutActiveForm = toolContext(
  'todoWrite',
  { todos: [{ content: 'Verify fixes', status: 'in_progress' }] },
  {}
)
const todoMarkup = renderToStaticMarkup(
  todoRenderer?.render?.(todoWithoutActiveForm)
)
assert.match(todoMarkup, /Verify fixes/)

const shellContext = toolContext(
  'shell',
  {
    command: 'echo line1\necho line2',
    timeout: 30,
    yieldTimeMs: 45_000,
    runInBackground: true,
  },
  { command: 'echo line1\necho line2', timeoutSecs: 180 }
)
const shellRenderer = getToolRenderer(shellContext)
assert.equal(shellRenderer?.id, 'builtin:shell')
const shellDetails = renderToStaticMarkup(shellRenderer.render?.(shellContext))
assert.match(shellDetails, /whitespace-pre-wrap/)
assert.match(shellDetails, /timeout.*180s/)
assert.doesNotMatch(shellDetails, /timeout.*30s/)
assert.match(shellDetails, /yieldTimeMs.*45000ms/)
assert.match(shellDetails, /background.*true/)

const shellPollContext = toolContext(
  'shell_poll',
  { shellId: 'process-1', blockUntilMs: 1_000 },
  { shellId: 'process-1', executionStatus: 'running' },
  'partial output'
)
assert.equal(getToolRenderer(shellPollContext)?.id, 'builtin:shell')
const shellPollDetails = renderToStaticMarkup(
  getToolRenderer(shellPollContext)?.render?.(shellPollContext)
)
assert.match(shellPollDetails, /poll process-1/)
assert.match(shellPollDetails, /blockUntilMs.*1000ms/)

// Presentation intent: an extension tool (no name-matched renderer) declares
// metadata.presentation and is dispatched to the mapped built-in renderer.
const intentContext = toolContext(
  'acme_deploy',
  { target: 'prod' },
  { presentation: 'terminal', command: 'deploy --prod', exitCode: 0 },
  'deployed'
)
const intentRenderer = getToolRenderer(intentContext)
assert.equal(intentRenderer?.id, 'builtin:presentation-intent')
const intentDetails = renderToStaticMarkup(
  intentRenderer.render?.(intentContext)
)
assert.match(intentDetails, /deploy --prod/)
assert.match(intentDetails, /deployed/)

// Unknown intent values fall through to the generic rendering path.
const unknownIntentContext = toolContext(
  'acme_deploy',
  { target: 'prod' },
  { presentation: 'hologram' },
  'done'
)
assert.equal(getToolRenderer(unknownIntentContext), undefined)

// Name-matched built-in renderers still win over a declared intent.
const namedWithIntent = toolContext(
  'read',
  { path: 'src/lib.rs' },
  { presentation: 'terminal' },
  'content'
)
assert.equal(getToolRenderer(namedWithIntent)?.id, 'builtin:read')

const approvalMarkup = renderToStaticMarkup(
  createElement(ToolApprovalCard, {
    sessionId: 'session',
    toolName: 'shell',
    approval: {
      callId: 'runtime-call',
      prompt: 'Allow process?\necho original',
      effectiveArguments: {
        command: 'echo effective',
        intent: 'run workspace check',
      },
    },
  })
)
assert.match(approvalMarkup, /Allow process\?/)
assert.match(approvalMarkup, /run workspace check/)
assert.match(approvalMarkup, /echo effective/)
assert.match(approvalMarkup, /允许一次/)
assert.doesNotMatch(approvalMarkup, /echo original/)

const promptFallbackApprovalMarkup = renderToStaticMarkup(
  createElement(ToolApprovalCard, {
    sessionId: 'session',
    toolName: 'shell',
    approval: {
      callId: 'runtime-call-2',
      prompt: 'Run shell command?\necho from-prompt',
    },
  })
)
assert.match(promptFallbackApprovalMarkup, /Run shell command\?/)
assert.match(promptFallbackApprovalMarkup, /echo from-prompt/)

// Indexed dispatch must preserve exact priority ordering and registration-order
// tie-breaking across named (`toolNames`) and wildcard renderers.
const customToolCtx = toolContext('custom_indexed_tool', {}, { custom: true })
const disposeWildcardEqual = registerToolRenderer({
  id: 'test:wildcard-equal',
  priority: 120,
  match: ({ meta }) => meta.custom === true,
})
const disposeNamedEqual = registerToolRenderer({
  id: 'test:named-equal',
  priority: 120,
  toolNames: ['custom_indexed_tool'],
  match: ({ block }) => block.name === 'custom_indexed_tool',
})
const disposeWildcardHigher = registerToolRenderer({
  id: 'test:wildcard-higher',
  priority: 150,
  match: ({ meta }) => meta.override === true,
})
try {
  assert.equal(
    getToolRenderer(customToolCtx)?.id,
    'test:wildcard-equal',
    'earlier-registered wildcard at equal priority must win over later named renderer'
  )
  assert.equal(
    getToolRenderer(toolContext('custom_indexed_tool', {}, {}))?.id,
    'test:named-equal',
    'named renderer must match when earlier equal-priority wildcard does not'
  )
  assert.equal(
    getToolRenderer(
      toolContext('custom_indexed_tool', {}, { custom: true, override: true })
    )?.id,
    'test:wildcard-higher',
    'higher-priority wildcard must win over named renderers'
  )
} finally {
  disposeWildcardHigher()
  disposeNamedEqual()
  disposeWildcardEqual()
}
assert.equal(
  getToolRenderer(customToolCtx),
  undefined,
  'disposing custom renderers must cleanly rebuild the name index'
)
