import assert from 'node:assert/strict'
import fs from 'node:fs'

import {
  fenceCount,
  findStreamingCommitIndex,
  safeStreamingMarkdownCommit,
  updateStreamingMarkdownSplit,
} from '../../target/frontend-streaming/markdownStreaming.js'
import {
  cachedThinkingExtraction,
  extractThinkingBlocks,
  updateThinkingExtractionState,
} from '../../target/frontend-streaming/thinkingExtraction.js'
import {
  defaultToolResultText,
  previewText,
} from '../../target/frontend-streaming/tools/helpers.js'

function legacyFenceCount(text) {
  return text.match(/```/g)?.length ?? 0
}

function legacyCommitIndex(text) {
  if (!text.includes('\n')) return -1

  if (legacyFenceCount(text) % 2 === 1) {
    const fenceStart = text.lastIndexOf('```')
    if (fenceStart <= 0) return -1
    const beforeFence = text.slice(0, fenceStart)
    const paragraphBreak = beforeFence.lastIndexOf('\n\n')
    if (paragraphBreak !== -1) return paragraphBreak + 1
    return beforeFence.lastIndexOf('\n')
  }

  const paragraphBreak = text.lastIndexOf('\n\n')
  if (paragraphBreak !== -1) return paragraphBreak + 1

  return text.lastIndexOf('\n')
}

function stripTrailingPartialTag(text, tag) {
  if (text.length < 2) return text
  const lower = text.toLowerCase()
  const maxLen = Math.min(lower.length, tag.length - 1)
  for (let len = maxLen; len >= 2; len -= 1) {
    if (tag.startsWith(lower.slice(lower.length - len))) {
      return text.slice(0, text.length - len)
    }
  }
  return text
}

function legacyThinkingExtraction(text) {
  const thinkingBlocks = []
  const push = (content) => {
    const normalized = content.trim()
    if (normalized && !thinkingBlocks.includes(normalized)) {
      thinkingBlocks.push(normalized)
    }
  }
  let visible = text.replace(
    /<think-block>([\s\S]*?)<\/think-block>/gi,
    (_match, content) => {
      push(content)
      return ''
    }
  )
  const openMatch = /<think-block>([\s\S]*)$/i.exec(visible)
  if (openMatch) {
    push(stripTrailingPartialTag(openMatch[1], '</think-block>'))
    visible = visible.slice(0, openMatch.index)
  } else {
    visible = stripTrailingPartialTag(visible, '<think-block>')
  }
  return { visibleText: visible.trim(), thinkingBlocks }
}

const markdownCases = [
  'single line',
  'first line\nsecond line',
  'intro\n\nparagraph\nstill paragraph',
  'before\n```ts\nconst x = 1\n',
  'before\n\n```ts\nconst x = 1\n```\nafter\n',
]

for (const text of markdownCases) {
  let state = null
  for (let index = 0; index <= text.length; index++) {
    const prefix = text.slice(0, index)
    state = updateStreamingMarkdownSplit(state, prefix)
    assert.equal(state.commitIndex, legacyCommitIndex(prefix), prefix)
    assert.equal(findStreamingCommitIndex(prefix), legacyCommitIndex(prefix))
    assert.equal(fenceCount(prefix), legacyFenceCount(prefix))
  }
}

assert.equal(
  safeStreamingMarkdownCommit('before\n', 'before\nunsafe fence\n'),
  'before\n',
  'a throttled commit must fall back to the current safe boundary instead of flashing back to empty'
)
assert.equal(
  safeStreamingMarkdownCommit('before\nsafe paragraph\n', 'before\n'),
  'before\n'
)

// Tilde fences, 4+-backtick fences, and inline triple-backtick spans.
{
  const tildeFence = 'before\n~~~ts\nconst x = 1\n```\nstill open\n'
  assert.equal(fenceCount(tildeFence), 1)
  assert.equal(findStreamingCommitIndex(tildeFence), 'before\n'.length - 1)
  assert.equal(fenceCount(`${tildeFence}~~~\nafter\n`), 2)

  const quadFence = 'before\n````md\n```ts\nconst x = 1\n```\nstill open\n'
  assert.equal(fenceCount(quadFence), 1)
  assert.equal(findStreamingCommitIndex(quadFence), 'before\n'.length - 1)
  assert.equal(fenceCount(`${quadFence}\`\`\`\`\nafter\n`), 2)

  const inlineTripleBackticks = 'Use ```code``` inline\nsecond line\n'
  assert.equal(fenceCount(inlineTripleBackticks), 0)
  assert.equal(
    findStreamingCommitIndex(inlineTripleBackticks),
    inlineTripleBackticks.lastIndexOf('\n')
  )

  const lineStartInlineSpan = '```code``` inline\nsecond line\n'
  assert.equal(fenceCount(lineStartInlineSpan), 0)

  // Incremental streaming across multi-char fence lines must match full rebuild.
  const nestedStream = 'intro\n\n````md\n```ts\nconst x = 1\n```\n````\noutro\n'
  let state = null
  for (let i = 0; i <= nestedStream.length; i += 1) {
    const prefix = nestedStream.slice(0, i)
    state = updateStreamingMarkdownSplit(state, prefix)
    assert.equal(state.commitIndex, findStreamingCommitIndex(prefix), prefix)
    assert.equal(state.fenceCount, fenceCount(prefix), prefix)
  }
}

const thinkingCases = [
  'plain answer',
  'plain emoji 🚀🎉 without angle brackets across chunks',
  'emoji🙂 before <think-block> hidden 🚀 </think-block> after',
  'before <think-block> hidden </think-block> after',
  'math x < y before <think-block> inner </think-block> done',
  '<think-block> first </think-block>\nvisible\n<think-block> first </think-block>',
  'start <think-block> still open',
  'a <THINK-BLOCK> caps </THINK-BLOCK> z',
]

for (const text of thinkingCases) {
  let state = null
  for (let index = 0; index <= text.length; index++) {
    const prefix = text.slice(0, index)
    state = updateThinkingExtractionState(state, prefix)
    assert.deepEqual(
      {
        visibleText: state.visibleText,
        thinkingBlocks: state.thinkingBlocks,
      },
      legacyThinkingExtraction(prefix),
      prefix
    )
    assert.deepEqual(
      cachedThinkingExtraction('stream-block', prefix),
      legacyThinkingExtraction(prefix),
      prefix
    )
    assert.deepEqual(
      extractThinkingBlocks(prefix),
      legacyThinkingExtraction(prefix)
    )
  }
}

assert.deepEqual(
  extractThinkingBlocks('start <think-block> still open'),
  { visibleText: 'start', thinkingBlocks: ['still open'] },
  'unclosed inline think-block must not leak raw tags into visibleText'
)

const longToolOutput = Array.from(
  { length: 80 },
  (_, index) => `${index + 1}\tline ${index + 1}`
).join('\n')
const boundedPreview = previewText(longToolOutput)
assert.equal(boundedPreview.truncated, true)
assert.equal(boundedPreview.content.split('\n').length, 24)
assert.equal(
  boundedPreview.omittedCharacters,
  longToolOutput.length - boundedPreview.content.length
)

assert.equal(
  defaultToolResultText({
    kind: 'toolCall',
    id: 'unknown-tool',
    name: 'thirdPartyTool',
    arguments: '{}',
    text: 'plain fallback',
    status: 'complete',
    metadata: JSON.parse(
      fs.readFileSync(
        new URL('./fixtures/legacy-tool-metadata.json', import.meta.url),
        'utf8'
      )
    ),
  }),
  'plain fallback',
  'unknown tools must render their text and ignore legacy backend UI metadata'
)
