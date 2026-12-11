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
}

const STREAMING_SPLIT_CACHE_LIMIT = 128
const streamingSplitCache = new Map<string, StreamingMarkdownSplitState>()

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
  }
}

function cloneSplitState(
  state: StreamingMarkdownSplitState
): StreamingMarkdownSplitState {
  return { ...state }
}

function scanNewlinesOnly(
  state: StreamingMarkdownSplitState,
  nextText: string,
  startIndex: number
): void {
  for (let index = startIndex; index < nextText.length; index++) {
    if (nextText[index] === '\n') {
      state.hasNewline = true
      state.lastNewlineIndex = index
      if (index > 0 && nextText[index - 1] === '\n') {
        state.lastParagraphBreakIndex = index - 1
      }
    }
  }
}

function scanNewText(
  state: StreamingMarkdownSplitState,
  nextText: string,
  startIndex: number
): void {
  if (startIndex > 0) {
    scanNewlinesOnly(state, nextText, startIndex)
    return
  }

  let lineStart = 0
  while (lineStart < nextText.length) {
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
          const backtickInInfo =
            ch === '`' &&
            (() => {
              const nextTick = nextText.indexOf('`', runEnd)
              return nextTick !== -1 && nextTick < contentEnd
            })()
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
      lineStart = newlineIndex + 1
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
  text: string
): StreamingMarkdownSplitState {
  state.text = text
  state.commitIndex = computeCommitIndex(state)
  if (state.commitIndex === -1) {
    state.committed = ''
    state.tail = text
  } else {
    state.committed = text.slice(0, state.commitIndex + 1)
    state.tail = text.slice(state.commitIndex + 1)
  }
  return state
}

function rebuildSplitState(text: string): StreamingMarkdownSplitState {
  const state = emptySplitState()
  scanNewText(state, text, 0)
  return finalizeSplitState(state, text)
}

function appendedTextMayAffectFence(
  previous: StreamingMarkdownSplitState,
  appended: string
): boolean {
  return (
    previous.onFenceLine || appended.includes('`') || appended.includes('~')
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

  const appended = text.slice(previous.text.length)
  if (appendedTextMayAffectFence(previous, appended)) {
    return rebuildSplitState(text)
  }

  const state = cloneSplitState(previous)
  scanNewText(state, text, previous.text.length)
  return finalizeSplitState(state, text)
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
