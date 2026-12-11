import type { ComponentType } from 'react'
import { toolCallIsTerminal } from '../../../services/types'
import { stringValue } from './helpers'
import {
  FileToolDetails,
  PatchToolDetails,
  ReadToolDetails,
  SearchToolDetails,
  ShellToolDetails,
  ToolResultDetails,
} from './details'
import {
  registerToolRenderer,
  type ToolCallBlockModel,
  type ToolJsonRecord,
} from '../toolRendererRegistry'
import { todoWriteRenderSpec } from './todoWrite'
import { RenderSpecViewer } from '../RenderSpecViewer'

// Presentation intents declared via ToolResult metadata key `presentation`.
// Values mirror the snake_case wire strings of astrcode-core `ToolPresentation`;
// each maps to an existing built-in details component — no new renderers here.
const presentationIntentRenderers = {
  terminal: ShellToolDetails,
  diff: FileToolDetails,
  search: SearchToolDetails,
  read: ReadToolDetails,
} as const

type PresentationIntent = keyof typeof presentationIntentRenderers

function presentationIntentOf(
  meta: ToolJsonRecord
): PresentationIntent | undefined {
  const intent = stringValue(meta, 'presentation')
  return intent != null && intent in presentationIntentRenderers
    ? (intent as PresentationIntent)
    : undefined
}

registerToolRenderer({
  id: 'builtin:presentation-intent',
  priority: 50,
  match: ({ meta }) => presentationIntentOf(meta) !== undefined,
  render: ({ block, meta }) => {
    const intent = presentationIntentOf(meta)
    if (!intent) return undefined
    const Details = presentationIntentRenderers[intent]
    return <Details block={block} />
  },
})

const BUILTIN_NAMED_RENDERERS: ReadonlyArray<{
  id: string
  names: readonly string[]
  Details: ComponentType<{ block: ToolCallBlockModel }>
}> = [
  { id: 'builtin:read', names: ['read'], Details: ReadToolDetails },
  {
    id: 'builtin:read-tool-result',
    names: ['read_tool_result'],
    Details: ToolResultDetails,
  },
  { id: 'builtin:grep', names: ['grep'], Details: SearchToolDetails },
  { id: 'builtin:glob', names: ['glob'], Details: SearchToolDetails },
  { id: 'builtin:find', names: ['find'], Details: SearchToolDetails },
  {
    id: 'builtin:file-change',
    names: ['write', 'edit'],
    Details: FileToolDetails,
  },
  {
    id: 'builtin:shell',
    names: ['shell', 'shell_poll'],
    Details: ShellToolDetails,
  },
  { id: 'builtin:patch', names: ['patch'], Details: PatchToolDetails },
]

for (const { id, names, Details } of BUILTIN_NAMED_RENDERERS) {
  registerToolRenderer({
    id,
    priority: 100,
    match: ({ block }) => names.includes(block.name),
    render: ({ block }) => <Details block={block} />,
  })
}

registerToolRenderer({
  id: 'builtin:todoWrite',
  priority: 100,
  match: ({ block }) => block.name === 'todoWrite',
  render: ({ block, args, meta }) => {
    const spec = todoWriteRenderSpec(args, meta)
    if (spec) return <RenderSpecViewer spec={spec} />
    if (!toolCallIsTerminal(block.status)) return null
    return undefined
  },
})
