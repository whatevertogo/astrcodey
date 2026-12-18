import assert from 'node:assert/strict'
import { performance } from 'node:perf_hooks'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'

import '../src/components/Chat/tools/builtinRenderers.tsx'
import { getToolRenderer } from '../src/components/Chat/toolRendererRegistry.tsx'
import { buildAssistantRunModel } from '../src/components/Chat/assistantRunModel.ts'
import { ToolApprovalCard } from '../src/components/Chat/tools/ToolApprovalCard.tsx'
import {
  MAX_TIMELINE_PAGES,
  buildConversationView,
  prependTimelinePage,
} from '../src/store/conversationHistory.ts'

// Adapted from DeepSeek Harness (`deepseek-ai/deepseek-harness`,
// `benchmarks/tool-history-browser`, MIT License): 120 turns x 16 tool calls = 1,920 tool rows,
// exercising real timeline pagination and React tool-row rendering without network I/O.
const TURNS = 120
const TOOLS_PER_TURN = 16
const TOTAL_TOOL_ROWS = TURNS * TOOLS_PER_TURN
const TURNS_PER_PAGE = 10
const RUNS = 5

const BUDGET_MS = {
  timelinePaging: 100,
  reactToolRows1920: 500,
  assistantRunStreaming100: 5,
}

const args = process.argv.slice(2)
const enforceBudgets = args.includes('--enforce-budgets')

function makeToolCallBlock(turn, slot) {
  const kindIndex = slot % 4
  if (kindIndex === 0) {
    const toolArgs = {
      command: `cargo test -p crate_${slot} --turn ${turn}`,
      timeout: 60,
    }
    const meta = { command: toolArgs.command, timeoutSecs: 60, exitCode: 0 }
    return {
      kind: 'toolCall',
      id: `tc-${turn}-${slot}`,
      name: 'shell',
      arguments: JSON.stringify(toolArgs),
      argumentsJson: toolArgs,
      text: `running 12 tests ... ok (turn ${turn} slot ${slot})`,
      status: 'complete',
      metadata: meta,
    }
  }
  if (kindIndex === 1) {
    const toolArgs = {
      path: `crates/astrcode-session/src/file_${slot}.rs`,
      startLine: 1,
      limit: 80,
    }
    return {
      kind: 'toolCall',
      id: `tc-${turn}-${slot}`,
      name: 'read',
      arguments: JSON.stringify(toolArgs),
      argumentsJson: toolArgs,
      text: `pub fn step_${turn}_${slot}() -> usize { ${turn + slot} }`,
      status: 'complete',
      metadata: {
        path: toolArgs.path,
        startLine: 1,
        shownLines: 80,
        totalLines: 240,
      },
    }
  }
  if (kindIndex === 2) {
    const toolArgs = {
      artifactId: `result-${turn}-${slot}.txt.zst`,
      byteOffset: 0,
    }
    const meta = {
      artifactId: toolArgs.artifactId,
      bytes: 65_536,
      byteOffset: 0,
      returnedBytes: 4_096,
      hasMore: true,
      nextByteOffset: 4_096,
    }
    return {
      kind: 'toolCall',
      id: `tc-${turn}-${slot}`,
      name: 'read_tool_result',
      arguments: JSON.stringify(toolArgs),
      argumentsJson: toolArgs,
      text: `artifact slice turn=${turn} slot=${slot}`,
      status: 'complete',
      metadata: meta,
    }
  }
  const toolArgs = { pattern: `fn handle_${slot}`, path: 'crates/' }
  return {
    kind: 'toolCall',
    id: `tc-${turn}-${slot}`,
    name: 'grep',
    arguments: JSON.stringify(toolArgs),
    argumentsJson: toolArgs,
    text: `crates/astrcode-session/src/turn_runner.rs:${100 + slot}: match`,
    status: 'complete',
    metadata: { pattern: toolArgs.pattern, returned: 3 },
  }
}

function buildPages() {
  const pageCount = TURNS / TURNS_PER_PAGE
  const pages = []
  for (let page = 0; page < pageCount; page += 1) {
    const blocks = []
    const startTurn = page * TURNS_PER_PAGE
    for (let turn = startTurn; turn < startTurn + TURNS_PER_PAGE; turn += 1) {
      blocks.push({
        kind: 'user',
        id: `user-${turn}`,
        text: `Turn ${turn}: inspect workspace modules and verify tests.`,
        attachments: [],
      })
      for (let slot = 0; slot < TOOLS_PER_TURN; slot += 1) {
        blocks.push(makeToolCallBlock(turn, slot))
      }
      blocks.push({
        kind: 'assistant',
        id: `assistant-${turn}`,
        text: `Completed turn ${turn} across ${TOOLS_PER_TURN} tool calls.`,
        status: 'complete',
      })
    }
    pages.push(blocks)
  }
  return pages
}

function measure(runs, warmup, fn) {
  for (let i = 0; i < warmup; i += 1) fn()
  const samples = []
  const cpuSamples = []
  for (let i = 0; i < runs; i += 1) {
    const cpuBefore = process.cpuUsage()
    const started = performance.now()
    fn()
    samples.push(performance.now() - started)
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
    cpuMs: Number(pct(cpuSamples, 0.5).toFixed(3)),
  }
}

const pages = buildPages()
const allToolBlocks = pages.flat().filter((b) => b.kind === 'toolCall')
assert.equal(allToolBlocks.length, TOTAL_TOOL_ROWS)

// 1. Timeline hydration + paging backwards through all 120 turns.
const pagingStats = measure(RUNS, 1, () => {
  const newest = pages.at(-1)
  const cursor = { value: String(TURNS * 20) }
  const initial = buildConversationView(
    {
      sessionId: 'bench-ui-session',
      sessionTitle: '120-turn tool history',
      cursor,
      control: {
        phase: 'idle',
        canSubmitPrompt: true,
        canRequestCompact: true,
      },
      transientBlocks: [],
      agentSessions: [],
    },
    {
      items: newest,
      olderCursor: { value: 'older-0' },
      hasOlder: true,
      snapshotCursor: cursor,
    }
  )

  let windowState = {
    blocks: initial.blocks,
    pageBlockIds: initial.timelinePageBlockIds,
    detachedFromLatest: false,
  }
  for (let pageIdx = pages.length - 2; pageIdx >= 0; pageIdx -= 1) {
    windowState = prependTimelinePage(windowState, pages[pageIdx])
  }
  // Deterministic pagination invariant: window stays bounded by MAX_TIMELINE_PAGES.
  assert.ok(windowState.pageBlockIds.length <= MAX_TIMELINE_PAGES)
  assert.equal(
    windowState.detachedFromLatest,
    pages.length > MAX_TIMELINE_PAGES
  )
  assert.ok(windowState.blocks.length > 0)
})

// 2. React SSR render of all 1,920 tool call rows through real toolRendererRegistry + ToolApprovalCard.
const heapBefore = process.memoryUsage().heapUsed
let totalMarkupBytes = 0
const reactStats = measure(RUNS, 1, () => {
  let bytes = 0
  let matchedRenderers = 0
  for (const block of allToolBlocks) {
    const ctx = { block, args: block.argumentsJson, meta: block.metadata }
    const renderer = getToolRenderer(ctx)
    if (renderer) {
      matchedRenderers += 1
      if (renderer.render) {
        const element = renderer.render(ctx)
        if (element) {
          bytes += renderToStaticMarkup(element).length
        }
      }
    }
  }
  bytes += renderToStaticMarkup(
    createElement(ToolApprovalCard, {
      sessionId: 'bench-ui-session',
      toolName: 'shell',
      approval: {
        callId: 'approval-1',
        prompt: 'Allow benchmark shell command?',
        effectiveArguments: { command: 'cargo test' },
      },
    })
  ).length
  // Deterministic attribution check: every built-in tool row must resolve a real renderer.
  assert.equal(matchedRenderers, TOTAL_TOOL_ROWS)
  assert.ok(bytes > TOTAL_TOOL_ROWS * 40)
  totalMarkupBytes = bytes
})
const heapDeltaMb = Number(
  (
    Math.max(0, process.memoryUsage().heapUsed - heapBefore) /
    (1024 * 1024)
  ).toFixed(2)
)
const peakRssMb = Number((process.memoryUsage().rss / (1024 * 1024)).toFixed(1))

// 3. Steady-state assistant run model rebuilds across 100 streaming updates on a 32-block run
// (31 settled tool blocks reused + 1 trailing streaming block updated per tick).
const streamingRunPrefix = allToolBlocks.slice(0, 31)
const assistantRunStreamingStats = measure(RUNS, 2, () => {
  let activityCount = 0
  let firstSettledActivity = null
  for (let tick = 0; tick < 100; tick += 1) {
    const trailing = {
      ...allToolBlocks[31],
      text: `streaming chunk ${tick}`,
      status: tick === 99 ? 'complete' : 'running',
    }
    const model = buildAssistantRunModel([...streamingRunPrefix, trailing])
    if (firstSettledActivity === null) {
      firstSettledActivity = model.processEntries[0].activity
    } else {
      assert.equal(model.processEntries[0].activity, firstSettledActivity)
    }
    activityCount += model.processEntries.length
  }
  assert.equal(activityCount, 32 * 100)
})

const report = {
  turns: TURNS,
  toolRows: TOTAL_TOOL_ROWS,
  totalMarkupBytes,
  timelinePaging: {
    pages: pages.length,
    maxWindowPages: MAX_TIMELINE_PAGES,
    budgetMs: BUDGET_MS.timelinePaging,
    ...pagingStats,
  },
  reactToolRows1920: {
    rows: TOTAL_TOOL_ROWS,
    budgetMs: BUDGET_MS.reactToolRows1920,
    ...reactStats,
  },
  assistantRunStreaming100: {
    blocksPerRun: 32,
    ticks: 100,
    budgetMs: BUDGET_MS.assistantRunStreaming100,
    ...assistantRunStreamingStats,
  },
  heapDeltaMb,
  peakRssMb,
}

console.log(JSON.stringify(report, null, 2))

if (enforceBudgets) {
  const violations = []
  if (pagingStats.medianMs > BUDGET_MS.timelinePaging) {
    violations.push(
      `frontend/timeline-paging: ${pagingStats.medianMs} ms exceeded budget ${BUDGET_MS.timelinePaging} ms`
    )
  }
  if (reactStats.medianMs > BUDGET_MS.reactToolRows1920) {
    violations.push(
      `frontend/react-1920-tool-rows: ${reactStats.medianMs} ms exceeded budget ${BUDGET_MS.reactToolRows1920} ms`
    )
  }
  if (
    assistantRunStreamingStats.medianMs > BUDGET_MS.assistantRunStreaming100
  ) {
    violations.push(
      `frontend/assistant-run-streaming-100: ${assistantRunStreamingStats.medianMs} ms exceeded budget ${BUDGET_MS.assistantRunStreaming100} ms`
    )
  }
  if (violations.length > 0) {
    console.error(
      'UI render benchmark budget violations:\n  - ' + violations.join('\n  - ')
    )
    process.exit(1)
  }
}
