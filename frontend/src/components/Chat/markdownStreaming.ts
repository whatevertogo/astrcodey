interface FenceCheckpoint {
  fenceCount: number
  lastFenceStart: number
  lastNewlineBeforeLastFence: number
  lastParagraphBreakBeforeLastFence: number
  openFenceChar: '`' | '~' | null
  openFenceLength: number
}

export interface StreamingMarkdownSplitState {
  text: string
  commitIndex: number
  committed: string
  tail: string
  hasNewline: boolean
  lastNewlineIndex: number
  lastParagraphBreakIndex: number
  fenceCount: number
  lastFenceStart: number
  lastNewlineBeforeLastFence: number
  lastParagraphBreakBeforeLastFence: number
  openFenceChar: '`' | '~' | null
  openFenceLength: number
  onFenceLine: boolean
  /** Fence state snapshot right before the current incomplete trailing line (at `lastNewlineIndex + 1`). */
  lineStartCheckpoint: FenceCheckpoint
}

const STREAMING_SPLIT_CACHE_LIMIT = 128
const streamingSplitCache = new Map<string, StreamingMarkdownSplitState>()

function emptyCheckpoint(): FenceCheckpoint {
  return {
    fenceCount: 0,
    lastFenceStart: -1,
    lastNewlineBeforeLastFence: -1,
    lastParagraphBreakBeforeLastFence: -1,
    openFenceChar: null,
    openFenceLength: 0,
  }
}

function snapshotCheckpoint(
  state: StreamingMarkdownSplitState
): FenceCheckpoint {
  return {
    fenceCount: state.fenceCount,
    lastFenceStart: state.lastFenceStart,
    lastNewlineBeforeLastFence: state.lastNewlineBeforeLastFence,
    lastParagraphBreakBeforeLastFence: state.lastParagraphBreakBeforeLastFence,
    openFenceChar: state.openFenceChar,
    openFenceLength: state.openFenceLength,
  }
}

function restoreCheckpoint(
  state: StreamingMarkdownSplitState,
  cp: FenceCheckpoint
): void {
  state.fenceCount = cp.fenceCount
  state.lastFenceStart = cp.lastFenceStart
  state.lastNewlineBeforeLastFence = cp.lastNewlineBeforeLastFence
  state.lastParagraphBreakBeforeLastFence = cp.lastParagraphBreakBeforeLastFence
  state.openFenceChar = cp.openFenceChar
  state.openFenceLength = cp.openFenceLength
  state.onFenceLine = false
}

function emptySplitState(): StreamingMarkdownSplitState {
  return {
    text: '',
    commitIndex: -1,
    committed: '',
    tail: '',
    hasNewline: false,
    lastNewlineIndex: -1,
    lastParagraphBreakIndex: -1,
    fenceCount: 0,
    lastFenceStart: -1,
    lastNewlineBeforeLastFence: -1,
    lastParagraphBreakBeforeLastFence: -1,
    openFenceChar: null,
    openFenceLength: 0,
    onFenceLine: false,
    lineStartCheckpoint: emptyCheckpoint(),
  }
}

function cloneSplitState(
  state: StreamingMarkdownSplitState
): StreamingMarkdownSplitState {
  return {
    ...state,
    lineStartCheckpoint: { ...state.lineStartCheckpoint },
  }
}

function scanNewlinesOnly(
  state: StreamingMarkdownSplitState,
  nextText: string,
  startIndex: number
): void {
  let pos = startIndex
  while (pos < nextText.length) {
    const nl = nextText.indexOf('\n', pos)
    if (nl === -1) break
    state.hasNewline = true
    state.lastNewlineIndex = nl
    if (nl > 0 && nextText[nl - 1] === '\n') {
      state.lastParagraphBreakIndex = nl - 1
    }
    // No fence characters were present in this span, so the completed line kept fence state unchanged.
    state.lineStartCheckpoint = snapshotCheckpoint(state)
    pos = nl + 1
  }
}

function scanLinesFrom(
  state: StreamingMarkdownSplitState,
  nextText: string,
  startLineOffset: number
): void {
  let lineStart = startLineOffset
  while (lineStart < nextText.length) {
    // Capture checkpoint before inspecting the line in case this line is incomplete at EOF.
    state.lineStartCheckpoint = snapshotCheckpoint(state)

    const newlineIndex = nextText.indexOf('\n', lineStart)
    const lineEnd = newlineIndex === -1 ? nextText.length : newlineIndex
    const contentEnd =
      lineEnd > lineStart && nextText[lineEnd - 1] === '\r'
        ? lineEnd - 1
        : lineEnd

    let pos = lineStart
    while (pos < contentEnd && pos - lineStart < 3 && nextText[pos] === ' ') {
      pos += 1
    }

    if (pos < contentEnd && (nextText[pos] === '`' || nextText[pos] === '~')) {
      const ch = nextText[pos] as '`' | '~'
      let runEnd = pos
      while (runEnd < contentEnd && nextText[runEnd] === ch) {
        runEnd += 1
      }
      const runLen = runEnd - pos

      if (runLen >= 3) {
        if (state.openFenceChar === null) {
          // CommonMark: backtick fence info strings cannot contain backticks
          // (so inline spans like ```code``` on a line are not code fences).
          const nextTick = ch === '`' ? nextText.indexOf('`', runEnd) : -1
          const backtickInInfo = nextTick !== -1 && nextTick < contentEnd
          if (!backtickInInfo) {
            state.openFenceChar = ch
            state.openFenceLength = runLen
            state.fenceCount += 1
            state.lastFenceStart = pos
            state.lastNewlineBeforeLastFence = state.lastNewlineIndex
            state.lastParagraphBreakBeforeLastFence =
              state.lastParagraphBreakIndex
            if (newlineIndex === -1) {
              state.onFenceLine = true
            }
          }
        } else if (
          ch === state.openFenceChar &&
          runLen >= state.openFenceLength
        ) {
          let onlyWhitespace = true
          for (let k = runEnd; k < contentEnd; k += 1) {
            const c = nextText[k]
            if (c !== ' ' && c !== '\t') {
              onlyWhitespace = false
              break
            }
          }
          if (onlyWhitespace) {
            state.openFenceChar = null
            state.openFenceLength = 0
            state.fenceCount += 1
            state.lastFenceStart = pos
            state.lastNewlineBeforeLastFence = state.lastNewlineIndex
            state.lastParagraphBreakBeforeLastFence =
              state.lastParagraphBreakIndex
            if (newlineIndex === -1) {
              state.onFenceLine = true
            }
          }
        }
      }
    }

    if (newlineIndex !== -1) {
      state.hasNewline = true
      state.lastNewlineIndex = newlineIndex
      if (newlineIndex > 0 && nextText[newlineIndex - 1] === '\n') {
        state.lastParagraphBreakIndex = newlineIndex - 1
      }
      state.onFenceLine = false
      lineStart = newlineIndex + 1
      state.lineStartCheckpoint = snapshotCheckpoint(state)
    } else {
      break
    }
  }
}

function computeCommitIndex(state: StreamingMarkdownSplitState): number {
  if (!state.hasNewline) return -1

  if (state.openFenceChar !== null) {
    if (state.lastFenceStart <= 0) return -1
    if (state.lastParagraphBreakBeforeLastFence !== -1) {
      return state.lastParagraphBreakBeforeLastFence + 1
    }
    return state.lastNewlineBeforeLastFence
  }

  if (state.lastParagraphBreakIndex !== -1) {
    return state.lastParagraphBreakIndex + 1
  }
  return state.lastNewlineIndex
}

function finalizeSplitState(
  state: StreamingMarkdownSplitState,
  text: string,
  previous: StreamingMarkdownSplitState | null
): StreamingMarkdownSplitState {
  state.text = text
  state.commitIndex = computeCommitIndex(state)
  if (state.commitIndex === -1) {
    state.committed = ''
    state.tail = text
  } else {
    state.committed =
      previous && previous.commitIndex === state.commitIndex
        ? previous.committed
        : text.slice(0, state.commitIndex + 1)
    state.tail = text.slice(state.commitIndex + 1)
  }
  return state
}

function rebuildSplitState(text: string): StreamingMarkdownSplitState {
  const state = emptySplitState()
  scanLinesFrom(state, text, 0)
  return finalizeSplitState(state, text, null)
}

function appendedHasFenceChar(text: string, startIndex: number): boolean {
  return (
    text.indexOf('`', startIndex) !== -1 || text.indexOf('~', startIndex) !== -1
  )
}

export function updateStreamingMarkdownSplit(
  previous: StreamingMarkdownSplitState | null,
  text: string
): StreamingMarkdownSplitState {
  if (!previous || !text.startsWith(previous.text)) {
    return rebuildSplitState(text)
  }

  if (text.length === previous.text.length) {
    return previous
  }

  const state = cloneSplitState(previous)
  if (
    previous.onFenceLine ||
    appendedHasFenceChar(text, previous.text.length)
  ) {
    // Re-scan only from the start of the incomplete trailing line instead of byte 0.
    const resumeOffset = previous.hasNewline ? previous.lastNewlineIndex + 1 : 0
    restoreCheckpoint(state, previous.lineStartCheckpoint)
    scanLinesFrom(state, text, resumeOffset)
    return finalizeSplitState(state, text, previous)
  }

  scanNewlinesOnly(state, text, previous.text.length)
  return finalizeSplitState(state, text, previous)
}

function rememberStreamingSplit(
  cacheKey: string,
  state: StreamingMarkdownSplitState
): void {
  streamingSplitCache.delete(cacheKey)
  streamingSplitCache.set(cacheKey, state)
  while (streamingSplitCache.size > STREAMING_SPLIT_CACHE_LIMIT) {
    const oldestKey = streamingSplitCache.keys().next().value
    if (oldestKey === undefined) break
    streamingSplitCache.delete(oldestKey)
  }
}

export function cachedStreamingMarkdownSplit(
  cacheKey: string,
  text: string
): StreamingMarkdownSplitState {
  const next = updateStreamingMarkdownSplit(
    streamingSplitCache.get(cacheKey) ?? null,
    text
  )
  rememberStreamingSplit(cacheKey, next)
  return next
}

export function safeStreamingMarkdownCommit(
  currentCommitted: string,
  renderedCommit: string
): string {
  return currentCommitted.startsWith(renderedCommit)
    ? renderedCommit
    : currentCommitted
}

/** 统计 text 中有效代码围栏（``` / ~~~）出现次数（奇数表示仍在代码块内）。 */
export function fenceCount(text: string): number {
  return rebuildSplitState(text).fenceCount
}

/**
 * Streaming 时在安全边界切分：优先段落（双换行），若在未闭合 fence 内则整段保持纯文本。
 */
export function findStreamingCommitIndex(text: string): number {
  return rebuildSplitState(text).commitIndex
}
