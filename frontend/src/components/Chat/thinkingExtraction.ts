const OPEN_TAG = '<think-block>'
const CLOSE_TAG = '</think-block>'
const OPEN_TAG_LENGTH = OPEN_TAG.length
const CLOSE_TAG_LENGTH = CLOSE_TAG.length
const THINKING_EXTRACTION_CACHE_LIMIT = 128
const thinkingExtractionCache = new Map<string, ThinkingExtractionState>()

export interface ThinkingExtraction {
  visibleText: string
  thinkingBlocks: string[]
}

export interface ThinkingExtractionState extends ThinkingExtraction {
  sourceText: string
  visibleRaw: string
  mode: 'visible' | 'thinking'
  pendingVisible: string
  pendingThinking: string
  thinkingRaw: string
  openTagText: string
  closedThinkingBlocks: string[]
  thinkingSet: Set<string>
}

function emptyThinkingState(): ThinkingExtractionState {
  return {
    sourceText: '',
    visibleText: '',
    visibleRaw: '',
    thinkingBlocks: [],
    closedThinkingBlocks: [],
    mode: 'visible',
    pendingVisible: '',
    pendingThinking: '',
    thinkingRaw: '',
    openTagText: '',
    thinkingSet: new Set(),
  }
}

function cloneThinkingState(
  state: ThinkingExtractionState
): ThinkingExtractionState {
  return {
    ...state,
    thinkingBlocks: [...state.thinkingBlocks],
    closedThinkingBlocks: [...state.closedThinkingBlocks],
    thinkingSet: new Set(state.thinkingSet),
  }
}

function shiftFirstChar(text: string): [string, string] {
  const codePoint = text.codePointAt(0)
  if (codePoint === undefined) return ['', '']
  const width = codePoint > 0xffff ? 2 : 1
  return [text.slice(0, width), text.slice(width)]
}

function flushVisibleHoldback(state: ThinkingExtractionState): void {
  while (state.pendingVisible.length > OPEN_TAG_LENGTH - 1) {
    const [first, rest] = shiftFirstChar(state.pendingVisible)
    state.visibleRaw += first
    state.pendingVisible = rest
  }
}

function flushThinkingHoldback(state: ThinkingExtractionState): void {
  while (state.pendingThinking.length > CLOSE_TAG_LENGTH - 1) {
    const [first, rest] = shiftFirstChar(state.pendingThinking)
    state.thinkingRaw += first
    state.pendingThinking = rest
  }
}

function pushThinkingBlock(
  state: ThinkingExtractionState,
  content: string
): void {
  const normalized = content.trim()
  if (!normalized || state.thinkingSet.has(normalized)) return
  state.thinkingSet.add(normalized)
  state.closedThinkingBlocks.push(normalized)
}

function appendVisibleChar(state: ThinkingExtractionState, char: string): void {
  state.pendingVisible += char
  if (state.pendingVisible.toLowerCase().endsWith(OPEN_TAG)) {
    state.visibleRaw += state.pendingVisible.slice(0, -OPEN_TAG_LENGTH)
    state.mode = 'thinking'
    state.openTagText = state.pendingVisible.slice(-OPEN_TAG_LENGTH)
    state.pendingVisible = ''
    state.pendingThinking = ''
    state.thinkingRaw = ''
    return
  }
  flushVisibleHoldback(state)
}

function appendThinkingChar(
  state: ThinkingExtractionState,
  char: string
): void {
  state.pendingThinking += char
  if (state.pendingThinking.toLowerCase().endsWith(CLOSE_TAG)) {
    const beforeClose = state.pendingThinking.slice(0, -CLOSE_TAG_LENGTH)
    pushThinkingBlock(state, state.thinkingRaw + beforeClose)
    state.mode = 'visible'
    state.pendingThinking = ''
    state.thinkingRaw = ''
    state.openTagText = ''
    return
  }
  flushThinkingHoldback(state)
}

function appendThinkingText(
  state: ThinkingExtractionState,
  text: string
): ThinkingExtractionState {
  if (!text) return state

  let remainder = text
  if (state.mode === 'visible' && !state.pendingVisible.includes('<')) {
    const ltIndex = text.indexOf('<')
    if (ltIndex === -1) {
      state.visibleRaw += state.pendingVisible + text
      state.pendingVisible = ''
      state.sourceText += text
      state.visibleText = currentVisibleText(state)
      state.thinkingBlocks = currentThinkingBlocks(state)
      return state
    }
    if (ltIndex > 0) {
      state.visibleRaw += state.pendingVisible + text.slice(0, ltIndex)
      state.pendingVisible = ''
      remainder = text.slice(ltIndex)
    }
  }

  for (const char of remainder) {
    if (state.mode === 'visible') {
      appendVisibleChar(state, char)
    } else {
      appendThinkingChar(state, char)
    }
  }
  state.sourceText += text
  state.visibleText = currentVisibleText(state)
  state.thinkingBlocks = currentThinkingBlocks(state)
  return state
}

function stripTrailingPartialTag(pending: string, tag: string): string {
  if (pending.length < 2) return pending
  const lower = pending.toLowerCase()
  const maxLen = Math.min(lower.length, tag.length - 1)
  for (let len = maxLen; len >= 2; len -= 1) {
    if (tag.startsWith(lower.slice(lower.length - len))) {
      return pending.slice(0, pending.length - len)
    }
  }
  return pending
}

function currentVisibleText(state: ThinkingExtractionState): string {
  const pending =
    state.mode === 'visible'
      ? stripTrailingPartialTag(state.pendingVisible, OPEN_TAG)
      : state.pendingVisible
  return (state.visibleRaw + pending).trim()
}

function currentThinkingBlocks(state: ThinkingExtractionState): string[] {
  if (state.mode !== 'thinking') return state.closedThinkingBlocks
  const active = (
    state.thinkingRaw +
    stripTrailingPartialTag(state.pendingThinking, CLOSE_TAG)
  ).trim()
  if (!active || state.thinkingSet.has(active)) {
    return state.closedThinkingBlocks
  }
  return [...state.closedThinkingBlocks, active]
}

export function updateThinkingExtractionState(
  previous: ThinkingExtractionState | null,
  text: string
): ThinkingExtractionState {
  if (!previous || !text.startsWith(previous.sourceText)) {
    return appendThinkingText(emptyThinkingState(), text)
  }

  if (text.length === previous.sourceText.length) {
    return previous
  }

  const next = cloneThinkingState(previous)
  return appendThinkingText(next, text.slice(previous.sourceText.length))
}

function rememberThinkingExtraction(
  cacheKey: string,
  state: ThinkingExtractionState
): void {
  thinkingExtractionCache.delete(cacheKey)
  thinkingExtractionCache.set(cacheKey, state)
  while (thinkingExtractionCache.size > THINKING_EXTRACTION_CACHE_LIMIT) {
    const oldestKey = thinkingExtractionCache.keys().next().value
    if (oldestKey === undefined) break
    thinkingExtractionCache.delete(oldestKey)
  }
}

export function cachedThinkingExtraction(
  cacheKey: string,
  text: string
): ThinkingExtraction {
  const next = updateThinkingExtractionState(
    thinkingExtractionCache.get(cacheKey) ?? null,
    text
  )
  rememberThinkingExtraction(cacheKey, next)
  return {
    visibleText: next.visibleText,
    thinkingBlocks: next.thinkingBlocks,
  }
}

export function extractThinkingBlocks(text: string): ThinkingExtraction {
  const state = updateThinkingExtractionState(null, text)
  return {
    visibleText: state.visibleText,
    thinkingBlocks: state.thinkingBlocks,
  }
}
