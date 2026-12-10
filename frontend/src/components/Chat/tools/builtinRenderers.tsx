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

registerToolRenderer({
  id: 'builtin:read',
  priority: 100,
  match: ({ block }) => block.name === 'read',
  render: ({ block }) => <ReadToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:read-tool-result',
  priority: 100,
  match: ({ block }) => block.name === 'read_tool_result',
  render: ({ block }) => <ToolResultDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:grep',
  priority: 100,
  match: ({ block }) => block.name === 'grep',
  render: ({ block }) => <SearchToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:find',
  priority: 100,
  match: ({ block }) => block.name === 'find',
  render: ({ block }) => <SearchToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:file-change',
  priority: 100,
  match: ({ block }) => block.name === 'write' || block.name === 'edit',
  render: ({ block }) => <FileToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:shell',
  priority: 100,
  match: ({ block }) => block.name === 'shell' || block.name === 'shell_poll',
  render: ({ block }) => <ShellToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:patch',
  priority: 100,
  match: ({ block }) => block.name === 'patch',
  render: ({ block }) => <PatchToolDetails block={block} />,
})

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
