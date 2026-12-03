import { toolCallIsTerminal } from '../../../services/types'
import {
  boolValue,
  changesLabel,
  compactLine,
  compactPreviewLine,
  formatBytes,
  numberValue,
  paginationLabel,
  pathFor,
  stringValue,
  truncateMiddle,
} from './helpers'
import {
  FileToolDetails,
  PatchToolDetails,
  ReadToolDetails,
  SearchToolDetails,
  ShellToolDetails,
  ToolResultDetails,
} from './details'
import { registerToolRenderer, type ToolJsonRecord } from './registry'
import { todoWriteRenderSpec, todoWriteSummaryLine } from './todoWrite'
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
  summary: ({ block, meta }) => {
    const path = pathFor(block)
    const shownLines = numberValue(meta, 'shownLines')
    const totalLines = numberValue(meta, 'totalLines')
    const linePart =
      shownLines != null && totalLines != null
        ? `${shownLines}/${totalLines} lines`
        : shownLines != null
          ? `${shownLines} lines`
          : ''
    return compactLine(
      ['read', path && truncateMiddle(path), linePart, paginationLabel(meta)]
        .filter(Boolean)
        .join(' ')
    )
  },
  render: ({ block }) => <ReadToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:read-tool-result',
  priority: 100,
  match: ({ block }) => block.name === 'read_tool_result',
  summary: ({ args, meta }) => {
    const artifactId =
      stringValue(meta, 'artifactId') || stringValue(args, 'artifactId')
    const returnedBytes = numberValue(meta, 'returnedBytes')
    const totalBytes = numberValue(meta, 'bytes')
    const size =
      returnedBytes != null && totalBytes != null
        ? `${formatBytes(returnedBytes)}/${formatBytes(totalBytes)}`
        : formatBytes(returnedBytes)
    return compactLine(
      [
        'read tool result',
        artifactId && truncateMiddle(artifactId, 40),
        size,
        paginationLabel(meta),
      ]
        .filter(Boolean)
        .join(' ')
    )
  },
  render: ({ block }) => <ToolResultDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:grep',
  priority: 100,
  match: ({ block }) => block.name === 'grep',
  summary: ({ args, meta }) => {
    const pattern = stringValue(meta, 'pattern') || stringValue(args, 'pattern')
    const returned = numberValue(meta, 'returned')
    const outputMode = stringValue(meta, 'outputMode') || 'files_with_matches'
    return compactLine(
      [
        'grep',
        pattern && `"${truncateMiddle(pattern, 60)}"`,
        returned != null && `${returned} result${returned === 1 ? '' : 's'}`,
        outputMode,
        paginationLabel(meta),
      ]
        .filter(Boolean)
        .join(' ')
    )
  },
  render: ({ block }) => <SearchToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:find',
  priority: 100,
  match: ({ block }) => block.name === 'find',
  summary: ({ args, meta }) => {
    const pattern = stringValue(meta, 'pattern') || stringValue(args, 'pattern')
    const count = numberValue(meta, 'count')
    const total = numberValue(meta, 'totalMatches')
    const countPart =
      count != null && total != null
        ? `${count}/${total} files`
        : count != null
          ? `${count} files`
          : ''
    return compactLine(
      [
        'find',
        pattern && truncateMiddle(pattern, 64),
        countPart,
        paginationLabel(meta),
      ]
        .filter(Boolean)
        .join(' ')
    )
  },
  render: ({ block }) => <SearchToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:file-change',
  priority: 100,
  match: ({ block }) => block.name === 'write' || block.name === 'edit',
  summary: ({ block, meta }) => {
    if (block.name === 'write') {
      const path = pathFor(block)
      const created = boolValue(meta, 'created')
      const action =
        created === true ? 'create' : created === false ? 'write' : 'write'
      return compactLine(
        [action, path && truncateMiddle(path), changesLabel(meta)]
          .filter(Boolean)
          .join(' ')
      )
    }

    const path = pathFor(block)
    const replacements = numberValue(meta, 'replacements')
    const operations = numberValue(meta, 'operationCount')
    const count =
      replacements != null
        ? `${replacements} replacement${replacements === 1 ? '' : 's'}`
        : operations != null
          ? `${operations} edit${operations === 1 ? '' : 's'}`
          : ''
    return compactLine(
      ['edit', path && truncateMiddle(path), count, changesLabel(meta)]
        .filter(Boolean)
        .join(' ')
    )
  },
  render: ({ block }) => <FileToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:shell',
  priority: 100,
  match: ({ block }) => block.name === 'shell' || block.name === 'shell_poll',
  summary: ({ args, meta }) => {
    const command = stringValue(meta, 'command') || stringValue(args, 'command')
    const shellId = stringValue(meta, 'shellId') || stringValue(args, 'shellId')
    if (command) {
      return `$ ${compactPreviewLine(command, 140)}`
    }
    if (!shellId) return ''
    const action = boolValue(args, 'kill')
      ? 'kill'
      : stringValue(args, 'stdin')
        ? 'stdin'
        : 'poll'
    return `${action} ${compactPreviewLine(shellId, 140)}`
  },
  render: ({ block }) => <ShellToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:patch',
  priority: 100,
  match: ({ block }) => block.name === 'patch',
  summary: ({ meta }) => {
    const applied = numberValue(meta, 'filesApplied', 'filesChanged') ?? 0
    const failed = numberValue(meta, 'filesFailed') ?? 0
    return compactLine(
      ['patch', `${applied} applied`, failed > 0 && `${failed} failed`]
        .filter(Boolean)
        .join(' ')
    )
  },
  render: ({ block }) => <PatchToolDetails block={block} />,
})

registerToolRenderer({
  id: 'builtin:todoWrite',
  priority: 100,
  match: ({ block }) => block.name === 'todoWrite',
  summary: ({ args, meta }) => todoWriteSummaryLine(args, meta) ?? '',
  render: ({ block, args, meta }) => {
    const spec = todoWriteRenderSpec(args, meta)
    if (spec) return <RenderSpecViewer spec={spec} />
    if (!toolCallIsTerminal(block.status)) return null
    return undefined
  },
})
