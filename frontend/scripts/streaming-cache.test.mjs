import assert from 'node:assert/strict'

import {
  fenceCount,
  findStreamingCommitIndex,
  safeStreamingMarkdownCommit,
  updateStreamingMarkdownSplit,
} from '../../target/frontend-streaming/markdownStreaming.js'
import { previewText } from '../../target/frontend-streaming/tools/helpers.js'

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
    const prev = state
    state = updateStreamingMarkdownSplit(state, prefix)
    assert.equal(state.commitIndex, findStreamingCommitIndex(prefix), prefix)
    assert.equal(state.fenceCount, fenceCount(prefix), prefix)
    if (
      prev &&
      prev.commitIndex !== -1 &&
      prev.commitIndex === state.commitIndex
    ) {
      assert.equal(state.committed, prev.committed)
    }
  }
}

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
