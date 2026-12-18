import type { ReactNode } from 'react'
import type { ConversationBlock } from '../../services/types'
import type { RenderSpec } from '../../types/render-spec'

export type ToolCallBlockModel = Extract<
  ConversationBlock,
  { kind: 'toolCall' }
>

export type ToolJsonRecord = Record<string, unknown>

export interface ToolRendererContext {
  block: ToolCallBlockModel
  args: ToolJsonRecord
  meta: ToolJsonRecord
  agentSpec?: RenderSpec
}

export interface ToolRenderer {
  id: string
  priority?: number
  /** Optional exact tool names matched by this renderer for O(1) dispatch. */
  toolNames?: readonly string[]
  match: (context: ToolRendererContext) => boolean
  render?: (context: ToolRendererContext) => ReactNode
}

const toolRenderers: ToolRenderer[] = []
const candidatesByName = new Map<string, ToolRenderer[]>()
let wildcardRenderers: ToolRenderer[] = []

function rebuildRendererIndex(): void {
  candidatesByName.clear()
  wildcardRenderers = []
  const knownNames = new Set<string>()
  for (let i = 0; i < toolRenderers.length; i += 1) {
    const renderer = toolRenderers[i]
    if (renderer.toolNames && renderer.toolNames.length > 0) {
      for (let j = 0; j < renderer.toolNames.length; j += 1) {
        knownNames.add(renderer.toolNames[j])
      }
    } else {
      wildcardRenderers.push(renderer)
    }
  }
  // Precompute the exact priority- and registration-ordered candidate list per
  // declared tool name so lookup is a single Map hit with zero tie-break drift.
  for (const name of knownNames) {
    const candidates: ToolRenderer[] = []
    for (let i = 0; i < toolRenderers.length; i += 1) {
      const renderer = toolRenderers[i]
      if (
        !renderer.toolNames ||
        renderer.toolNames.length === 0 ||
        renderer.toolNames.includes(name)
      ) {
        candidates.push(renderer)
      }
    }
    candidatesByName.set(name, candidates)
  }
}

export function registerToolRenderer(renderer: ToolRenderer): () => void {
  const existingIndex = toolRenderers.findIndex(
    (item) => item.id === renderer.id
  )
  if (existingIndex >= 0) {
    toolRenderers[existingIndex] = renderer
  } else {
    toolRenderers.push(renderer)
  }
  toolRenderers.sort(
    (left, right) => (right.priority ?? 0) - (left.priority ?? 0)
  )
  rebuildRendererIndex()

  return () => {
    const index = toolRenderers.findIndex((item) => item.id === renderer.id)
    if (index >= 0 && toolRenderers[index] === renderer) {
      toolRenderers.splice(index, 1)
      rebuildRendererIndex()
    }
  }
}

export function getToolRenderer(
  context: ToolRendererContext
): ToolRenderer | undefined {
  const candidates =
    candidatesByName.get(context.block.name) ?? wildcardRenderers
  for (let i = 0; i < candidates.length; i += 1) {
    const renderer = candidates[i]
    if (renderer.match(context)) return renderer
  }
  return undefined
}
