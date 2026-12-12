import type { ConversationBlock } from '../../services/types'
import { MarkdownContent, StreamingMarkdown } from './MarkdownContent'

interface AssistantMessageProps {
  block: Extract<ConversationBlock, { kind: 'assistant' }>
}

export function AssistantMessageContent({ block }: AssistantMessageProps) {
  const streaming = block.status === 'streaming'
  const visibleText = block.text

  return (
    <div className="relative min-w-0 max-w-full wrap-anywhere bg-transparent py-2 text-text-primary prose-chat">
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
