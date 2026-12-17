import { appendFileSync } from 'node:fs'
import { performance } from 'node:perf_hooks'

import { reduceConversationDeltas } from '../../target/frontend-delta/applyDelta.js'

// Benchmark scenarios adapted from DeepSeek Harness (`deepseek-ai/deepseek-harness`,
// `benchmarks/conversation-fold` and `benchmarks/active-stream-reconnect`, MIT License).
const HISTORY_BLOCKS = 10_000
const STREAM_DELTAS = 4_000
const RECONNECT_DELTAS = 100_000
const MIXED_TOOL_CALLS = 500
const STREAM_RUNS = 25
const RECONNECT_RUNS = 5
const MIXED_RUNS = 10

// Calibrated CI budgets (shared runner headroom above observed baselines).
const BUDGET_MS = {
  streamFold: 25,
  reconnectBurst100k: 100,
  mixedToolBurst500: 25,
  alternatingTailDeltas: 5,
}

const args = process.argv.slice(2)
const enforceBudgets = args.includes('--enforce-budgets')
const appendIdx = args.indexOf('--append-jsonl')
const appendJsonlPath = appendIdx >= 0 ? args[appendIdx + 1] : undefined

function makeBaseState() {
  const blocks = Array.from({ length: HISTORY_BLOCKS }, (_, index) => ({
    kind: index % 3 === 0 ? 'user' : 'assistant',
    id: `history-${index}`,
    text: `message ${index}`,
    ...(index % 3 === 0 ? {} : { status: 'complete' }),
  }))
  blocks.push({
    kind: 'assistant',
    id: 'active-assistant',
    text: '',
    status: 'streaming',
  })
  return {
    blocks,
    control: null,
    cursor: '1',
    compactSubmitting: false,
    agentSessions: [],
    transientHint: null,
  }
}

function measureScenario(runs, warmup, fn) {
  for (let i = 0; i < warmup; i += 1) fn()
  const samples = []
  const cpuSamples = []
  for (let i = 0; i < runs; i += 1) {
    const cpuBefore = process.cpuUsage()
    const startedAt = performance.now()
    fn()
    samples.push(performance.now() - startedAt)
    const cpuDelta = process.cpuUsage(cpuBefore)
    cpuSamples.push((cpuDelta.user + cpuDelta.system) / 1_000)
  }
  samples.sort((a, b) => a - b)
  cpuSamples.sort((a, b) => a - b)
  const pct = (arr, f) =>
    arr[Math.min(arr.length - 1, Math.floor(arr.length * f))]
  return {
    medianMs: Number(pct(samples, 0.5).toFixed(3)),
    p95Ms: Number(pct(samples, 0.95).toFixed(3)),
    maxMs: Number(samples.at(-1).toFixed(3)),
    cpuMs: Number(pct(cpuSamples, 0.5).toFixed(3)),
  }
}

// Scenario 1: Steady streaming fold (10,000 history blocks + 4,000 text deltas).
const streamState = makeBaseState()
const streamDeltas = Array.from({ length: STREAM_DELTAS }, () => ({
  kind: 'patchBlock',
  blockId: 'active-assistant',
  textDelta: 'token ',
}))
const streamStats = measureScenario(STREAM_RUNS, 5, () => {
  const patch = reduceConversationDeltas(streamState, streamDeltas, '2')
  const active = patch.blocks?.at(-1)
  if (active?.text.length !== STREAM_DELTAS * 'token '.length) {
    throw new Error('conversation profile produced an invalid active block')
  }
  // Deterministic structural sharing invariant: historical blocks must keep identity.
  if (patch.blocks?.[0] !== streamState.blocks[0]) {
    throw new Error('conversation profile replaced an unchanged history block')
  }
})

// Scenario 2: Active-stream reconnect burst (100,000 deltas into an active streaming block).
const reconnectState = makeBaseState()
const reconnectDeltas = Array.from({ length: RECONNECT_DELTAS }, () => ({
  kind: 'patchBlock',
  blockId: 'active-assistant',
  textDelta: 'r ',
}))
const reconnectStats = measureScenario(RECONNECT_RUNS, 1, () => {
  const patch = reduceConversationDeltas(reconnectState, reconnectDeltas, '3')
  const active = patch.blocks?.at(-1)
  if (active?.text.length !== RECONNECT_DELTAS * 'r '.length) {
    throw new Error('reconnect profile produced an invalid active block')
  }
  if (patch.blocks?.[0] !== reconnectState.blocks[0]) {
    throw new Error('reconnect profile replaced an unchanged history block')
  }
})

// Scenario 3: Realistic mixed tool reconnect burst (500 tool lifecycles on top of 10,000 history blocks).
const mixedBaseState = makeBaseState()
const mixedDeltas = []
for (let i = 0; i < MIXED_TOOL_CALLS; i += 1) {
  const id = `tool-burst-${i}`
  mixedDeltas.push(
    {
      kind: 'appendBlock',
      block: {
        kind: 'toolCall',
        id,
        name: i % 2 === 0 ? 'read' : 'edit',
        arguments: `{"path":"src/file_${i}.ts"}`,
        text: '',
        status: 'pending',
      },
    },
    { kind: 'toolExecutionStarted', callId: id },
    { kind: 'toolOutput', callId: id, stream: 'stdout', delta: `line ${i}` },
    {
      kind: 'toolCallSettled',
      callId: id,
      status: 'complete',
      text: `ok ${i}`,
    }
  )
}
const mixedBurstStats = measureScenario(MIXED_RUNS, 2, () => {
  const patch = reduceConversationDeltas(mixedBaseState, mixedDeltas, '4')
  if (patch.blocks?.length !== HISTORY_BLOCKS + 1 + MIXED_TOOL_CALLS) {
    throw new Error('mixed tool burst produced unexpected block count')
  }
  if (patch.blocks?.[0] !== mixedBaseState.blocks[0]) {
    throw new Error('mixed tool burst replaced an unchanged history block')
  }
})

// Scenario 4: 12 alternating thinkingDelta/patchBlock deltas on the active tail block over 10,000 history blocks.
const alternatingState = makeBaseState()
const alternatingDeltas = Array.from({ length: 12 }, (_, idx) =>
  idx % 2 === 0
    ? { kind: 'thinkingDelta', blockId: 'active-assistant', delta: 't ' }
    : { kind: 'patchBlock', blockId: 'active-assistant', textDelta: 'p ' }
)
const alternatingStats = measureScenario(STREAM_RUNS, 5, () => {
  const patch = reduceConversationDeltas(
    alternatingState,
    alternatingDeltas,
    '5'
  )
  const active = patch.blocks?.at(-1)
  if (
    active?.text !== 'p '.repeat(6) ||
    active?.reasoningContent !== 't '.repeat(6)
  ) {
    throw new Error('alternating tail deltas produced unexpected active block')
  }
})

const peakRssMb = Number((process.memoryUsage().rss / (1024 * 1024)).toFixed(1))

const summary = {
  historyBlocks: HISTORY_BLOCKS,
  streamFold: {
    deltas: STREAM_DELTAS,
    runs: STREAM_RUNS,
    budgetMs: BUDGET_MS.streamFold,
    ...streamStats,
  },
  reconnectBurst100k: {
    deltas: RECONNECT_DELTAS,
    runs: RECONNECT_RUNS,
    budgetMs: BUDGET_MS.reconnectBurst100k,
    ...reconnectStats,
  },
  mixedToolBurst500: {
    deltas: mixedDeltas.length,
    runs: MIXED_RUNS,
    budgetMs: BUDGET_MS.mixedToolBurst500,
    ...mixedBurstStats,
  },
  alternatingTailDeltas: {
    deltas: alternatingDeltas.length,
    runs: STREAM_RUNS,
    budgetMs: BUDGET_MS.alternatingTailDeltas,
    ...alternatingStats,
  },
  peakRssMb,
}

console.log(JSON.stringify(summary, null, 2))

if (appendJsonlPath) {
  const records = [
    {
      kind: 'time',
      benchmark: 'frontend/conversation-fold',
      measures: `Fold ${STREAM_DELTAS.toLocaleString('en-US')} streaming deltas on top of ${HISTORY_BLOCKS.toLocaleString('en-US')} history blocks with structural-sharing check.`,
      affects:
        'Web/Desktop UI responsiveness during streaming replies in long sessions.',
      metric: 'reduce_4k_deltas',
      ms: streamStats.medianMs,
      cpuMs: streamStats.cpuMs,
      budgetMs: BUDGET_MS.streamFold,
    },
    {
      kind: 'time',
      benchmark: 'frontend/active-stream-reconnect',
      measures: `Fold a ${RECONNECT_DELTAS.toLocaleString('en-US')}-delta reconnect burst on top of ${HISTORY_BLOCKS.toLocaleString('en-US')} history blocks.`,
      affects:
        'UI catch-up freeze when reconnecting mid-turn to a long reasoning/streaming response.',
      metric: 'reconnect_100k_deltas',
      ms: reconnectStats.medianMs,
      cpuMs: reconnectStats.cpuMs,
      budgetMs: BUDGET_MS.reconnectBurst100k,
    },
    {
      kind: 'memory',
      benchmark: 'frontend/active-stream-reconnect',
      measures: 'Resident memory during 100k-delta frontend conversation fold.',
      affects: 'Web/Desktop memory pressure on reconnect.',
      metric: 'peak_rss',
      mb: peakRssMb,
    },
  ]
  appendFileSync(
    appendJsonlPath,
    records.map((r) => JSON.stringify(r)).join('\n') + '\n',
    'utf8'
  )
}

if (enforceBudgets) {
  const violations = []
  if (streamStats.medianMs > BUDGET_MS.streamFold) {
    violations.push(
      `frontend/conversation-fold: ${streamStats.medianMs} ms exceeded budget ${BUDGET_MS.streamFold} ms`
    )
  }
  if (reconnectStats.medianMs > BUDGET_MS.reconnectBurst100k) {
    violations.push(
      `frontend/active-stream-reconnect: ${reconnectStats.medianMs} ms exceeded budget ${BUDGET_MS.reconnectBurst100k} ms`
    )
  }
  if (mixedBurstStats.medianMs > BUDGET_MS.mixedToolBurst500) {
    violations.push(
      `frontend/mixed-tool-burst-500: ${mixedBurstStats.medianMs} ms exceeded budget ${BUDGET_MS.mixedToolBurst500} ms`
    )
  }
  if (alternatingStats.medianMs > BUDGET_MS.alternatingTailDeltas) {
    violations.push(
      `frontend/alternating-tail-deltas: ${alternatingStats.medianMs} ms exceeded budget ${BUDGET_MS.alternatingTailDeltas} ms`
    )
  }
  if (violations.length > 0) {
    console.error(
      'Frontend benchmark budget violations:\n  - ' + violations.join('\n  - ')
    )
    process.exit(1)
  }
}
