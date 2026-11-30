import React from 'react'
import type { ConversationBlock } from '../../services/types'
import { MarkdownContent, StreamingMarkdown } from './MarkdownContent'
import {
  cachedThinkingExtraction,
  extractThinkingBlocks,
} from './thinkingExtraction'

interface AssistantMessageProps {
  block: Extract<ConversationBlock, { kind: 'assistant' }>
  reasoningText?: string | null
}

export function AssistantMessageContent({
  block,
  reasoningText,
}: AssistantMessageProps) {
  const streaming = block.status === 'streaming'
  const streamingParts =
    streaming && !reasoningText
      ? cachedThinkingExtraction(block.id, block.text)
      : null
  const staticParts = React.useMemo(() => {
    if (reasoningText || streaming) return null
    return extractThinkingBlocks(block.text)
  }, [block.text, reasoningText, streaming])
  const visibleText = reasoningText
    ? block.text
    : (streamingParts?.visibleText ?? staticParts?.visibleText ?? '')

  return (
    <div className="relative min-w-0 max-w-full overflow-wrap-anywhere bg-transparent py-2 text-text-primary prose-chat">
      {(block.status === 'error' || block.status === 'cancelled') && (
        <div className="mb-2 text-xs text-text-muted">
          {block.status === 'cancelled' ? 'Cancelled' : 'Incomplete response'}
        </div>
      )}
      {streaming ? (
        visibleText ? (
          <StreamingMarkdown
            text={visibleText}
            cacheKey={`${block.id}:visible`}
          />
        ) : null
      ) : visibleText ? (
        <MarkdownContent text={visibleText} />
      ) : null}
    </div>
  )
}
