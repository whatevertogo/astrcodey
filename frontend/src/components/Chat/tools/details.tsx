import { toolCallHasError, toolCallIsTerminal } from '../../../services/types'
import {
  useElapsedSeconds,
  runningElapsedLabel,
} from '../../../hooks/useElapsedSeconds'
import { cn } from '../../../lib/utils'
import {
  arrayValue,
  boolValue,
  byteChangeLabel,
  countLines,
  formatBytes,
  numberValue,
  paginationLabel,
  pathFor,
  pathScopeLabel,
  stringValue,
  toolArgs,
  toolMeta,
  compactPreviewLine,
  asRecord,
  type ToolCall,
} from './helpers'
import { FileChip } from '../../ui/FileChip'
import { CodePreview, MetaGrid, MetaRow, ReadContentPreview } from './shared'

export function FileToolDetails({ block }: { block: ToolCall }) {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const path = pathFor(block)
  const diff = stringValue(meta, 'diff')
  const content = stringValue(args, 'content')
  const oldText = stringValue(args, 'oldText')
  const newText = stringValue(args, 'newText')
  const edits = Array.isArray(args.edits) ? args.edits : []
  const created = boolValue(meta, 'created')
  const oldBytes = numberValue(meta, 'oldBytes')
  const newBytes = numberValue(meta, 'newBytes')
  const operationCount = numberValue(meta, 'operationCount')
  const replacements = numberValue(meta, 'replacements')
  const insertions = numberValue(meta, 'insertions')
  const deletions = numberValue(meta, 'deletions')

  return (
    <div className="min-w-0 divide-y divide-border/70">
      <div className="pb-3">
        <MetaGrid>
          <MetaRow
            label="path"
            value={
              path ? (
                <FileChip
                  path={path}
                  label={path}
                  openDiff={block.name === 'edit' || block.name === 'write'}
                  compact
                />
              ) : undefined
            }
          />
          <MetaRow
            label="action"
            value={
              block.name === 'write'
                ? created
                  ? 'created'
                  : 'overwritten'
                : 'edited'
            }
          />
          <MetaRow
            label="changes"
            value={
              insertions != null || deletions != null
                ? `+${insertions ?? 0} -${deletions ?? 0}`
                : undefined
            }
          />
          <MetaRow
            label="ops"
            value={
              block.name === 'edit'
                ? [
                    operationCount != null && `${operationCount} op`,
                    replacements != null && `${replacements} repl`,
                  ]
                    .filter(Boolean)
                    .join(' / ')
                : undefined
            }
          />
          <MetaRow
            label="lines"
            value={content ? countLines(content) : undefined}
          />
          <MetaRow
            label="bytes"
            value={
              oldBytes != null || newBytes != null
                ? byteChangeLabel(oldBytes, newBytes)
                : undefined
            }
          />
        </MetaGrid>
      </div>

      {diff ? (
        <CodePreview text={diff} tone="diff" />
      ) : content ? (
        <CodePreview text={content} />
      ) : oldText || newText ? (
        <div className="space-y-3 pt-3">
          {oldText && (
            <div>
              <div className="mb-1 font-mono text-[11px] font-semibold uppercase tracking-wide text-text-muted">
                old
              </div>
              <CodePreview text={oldText} />
            </div>
          )}
          {newText && (
            <div>
              <div className="mb-1 font-mono text-[11px] font-semibold uppercase tracking-wide text-text-muted">
                new
              </div>
              <CodePreview text={newText} />
            </div>
          )}
        </div>
      ) : edits.length > 0 ? (
        <div className="space-y-2 pt-3 font-mono text-[12px] text-code-text">
          {edits.slice(0, 8).map((edit, index) => {
            const item = asRecord(edit)
            const itemOld = stringValue(item, 'oldText')
            const itemNew = stringValue(item, 'newText')
            return (
              <div key={index} className="min-w-0">
                <span className="text-text-muted">#{index + 1}</span>{' '}
                <span>{compactPreviewLine(itemOld, 80)}</span>
                <span className="text-text-muted"> -&gt; </span>
                <span>{compactPreviewLine(itemNew, 80)}</span>
              </div>
            )
          })}
          {edits.length > 8 && (
            <div className="text-text-muted">
              +{edits.length - 8} more edits
            </div>
          )}
        </div>
      ) : (
        <CodePreview text={block.text || 'No file preview available.'} />
      )}
    </div>
  )
}

export function ShellToolDetails({ block }: { block: ToolCall }) {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const command = stringValue(meta, 'command') || stringValue(args, 'command')
  const shellId = stringValue(meta, 'shellId') || stringValue(args, 'shellId')
  const intent = stringValue(meta, 'intent') || stringValue(args, 'intent')
  const cwd = stringValue(meta, 'cwd') || stringValue(args, 'cwd')
  const shell = stringValue(meta, 'shell')
  const exitCode = numberValue(meta, 'exitCode')
  const timeout =
    numberValue(meta, 'timeoutSecs') ?? numberValue(args, 'timeout')
  const yieldTimeMs = numberValue(args, 'yieldTimeMs')
  const blockUntilMs = numberValue(args, 'blockUntilMs')
  const runInBackground = boolValue(args, 'runInBackground')
  const timedOut = boolValue(meta, 'timedOut')
  const stdoutBytes = numberValue(meta, 'stdoutBytes')
  const stderrBytes = numberValue(meta, 'stderrBytes')
  const stdin = stringValue(args, 'stdin')
  const executionStatus = stringValue(meta, 'executionStatus')
  const pollAction = stringValue(args, 'action') || (stdin ? 'stdin' : 'poll')
  const invocation = command || (shellId ? `${pollAction} ${shellId}` : '')
  const streaming = !toolCallIsTerminal(block.status)
  const elapsed = useElapsedSeconds(streaming && !block.text)
  const output =
    block.text ||
    (streaming
      ? command
        ? runningElapsedLabel(elapsed)
        : 'Waiting for output...'
      : '')

  return (
    <div className="min-w-0 divide-y divide-border/70">
      <div className="pb-3">
        <div className="mb-3 font-mono text-[13px] leading-relaxed text-code-text">
          <span className="select-none text-text-muted">$ </span>
          <span className="whitespace-pre-wrap wrap-break-word">
            {invocation || '(empty command)'}
          </span>
        </div>
        <MetaGrid>
          <MetaRow label="cwd" value={cwd} />
          <MetaRow label="shell" value={shell} />
          <MetaRow label="shellId" value={shellId} />
          <MetaRow
            label="exit"
            value={
              timedOut
                ? 'timed out'
                : executionStatus === 'killed'
                  ? 'killed'
                  : exitCode != null
                    ? String(exitCode)
                    : undefined
            }
          />
          <MetaRow
            label="timeout"
            value={timeout != null ? `${timeout}s` : undefined}
          />
          <MetaRow
            label="yieldTimeMs"
            value={yieldTimeMs != null ? `${yieldTimeMs}ms` : undefined}
          />
          <MetaRow
            label="blockUntilMs"
            value={blockUntilMs != null ? `${blockUntilMs}ms` : undefined}
          />
          <MetaRow
            label="background"
            value={runInBackground ? 'true' : undefined}
          />
          <MetaRow
            label="output"
            value={[
              formatBytes(stdoutBytes),
              formatBytes(stderrBytes) && `stderr ${formatBytes(stderrBytes)}`,
            ]
              .filter(Boolean)
              .join(' / ')}
          />
          <MetaRow label="intent" value={intent} />
          <MetaRow
            label="stdin"
            value={stdin ? `${formatBytes(stdin.length)} piped` : undefined}
          />
        </MetaGrid>
      </div>
      <CodePreview
        text={output || '(no output)'}
        tone={toolCallHasError(block.status) ? 'stderr' : 'default'}
      />
    </div>
  )
}

export function ReadToolDetails({ block }: { block: ToolCall }) {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const path = pathFor(block)
  const startLine =
    numberValue(meta, 'startLine') ?? numberValue(args, 'startLine')
  const validStartLine =
    startLine != null && startLine >= 1 ? startLine : undefined
  const shownLines = numberValue(meta, 'shownLines')
  const totalLines = numberValue(meta, 'totalLines')
  const lineEnd =
    validStartLine != null && shownLines != null && shownLines > 0
      ? validStartLine + shownLines - 1
      : undefined
  const returnedChars = numberValue(meta, 'returnedChars')
  const charOffset =
    numberValue(meta, 'charOffset') ?? numberValue(args, 'charOffset')

  return (
    <div className="min-w-0 divide-y divide-border/70">
      <div className="pb-3">
        <MetaGrid>
          <MetaRow
            label="path"
            value={
              path ? (
                <FileChip
                  path={path}
                  label={path}
                  lineStart={validStartLine}
                  lineEnd={lineEnd}
                  compact
                />
              ) : undefined
            }
          />
          <MetaRow
            label="lines"
            value={
              shownLines != null && totalLines != null
                ? `${shownLines}/${totalLines}`
                : shownLines
            }
          />
          <MetaRow label="start" value={validStartLine} />
          <MetaRow label="chars" value={returnedChars} />
          <MetaRow label="charOffset" value={charOffset} />
          <MetaRow label="next" value={paginationLabel(meta)} />
        </MetaGrid>
      </div>
      <ReadContentPreview text={block.text || '(no content)'} />
    </div>
  )
}

export function ToolResultDetails({ block }: { block: ToolCall }) {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const artifactId =
    stringValue(meta, 'artifactId') || stringValue(args, 'artifactId')
  const totalBytes = numberValue(meta, 'bytes')
  const returnedBytes = numberValue(meta, 'returnedBytes')
  const byteOffset =
    numberValue(meta, 'byteOffset') ?? numberValue(args, 'byteOffset')

  return (
    <div className="min-w-0 divide-y divide-border/70">
      <div className="pb-3">
        <MetaGrid>
          <MetaRow label="artifact" value={artifactId} />
          <MetaRow label="size" value={formatBytes(totalBytes)} />
          <MetaRow label="returned" value={formatBytes(returnedBytes)} />
          <MetaRow label="byteOffset" value={byteOffset} />
          <MetaRow label="next" value={paginationLabel(meta)} />
        </MetaGrid>
      </div>
      <ReadContentPreview text={block.text || '(no content)'} />
    </div>
  )
}

export function SearchToolDetails({ block }: { block: ToolCall }) {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const isGlob = block.name === 'glob'
  const pattern = stringValue(meta, 'pattern') || stringValue(args, 'pattern')
  const scope = pathScopeLabel(args, meta)
  const outputMode = stringValue(meta, 'outputMode') || 'files_with_matches'
  const returned = numberValue(meta, 'returned') ?? numberValue(meta, 'count')
  const totalMatches = numberValue(meta, 'totalMatches')
  const skippedFiles = numberValue(meta, 'skippedFiles')
  const glob = stringValue(args, 'glob')
  const fileType = stringValue(args, 'fileType')

  return (
    <div className="min-w-0 divide-y divide-border/70">
      <div className="pb-3">
        <MetaGrid>
          <MetaRow label="pattern" value={pattern} />
          <MetaRow label="scope" value={scope} />
          <MetaRow label="mode" value={isGlob ? 'files' : outputMode} />
          <MetaRow
            label="returned"
            value={
              totalMatches != null && isGlob
                ? `${returned ?? 0}/${totalMatches}`
                : returned
            }
          />
          <MetaRow label="glob" value={glob} />
          <MetaRow label="type" value={fileType} />
          <MetaRow label="skipped" value={skippedFiles} />
          <MetaRow label="next" value={paginationLabel(meta)} />
        </MetaGrid>
      </div>
      <CodePreview text={block.text || '(no results)'} />
    </div>
  )
}

export function PatchToolDetails({ block }: { block: ToolCall }) {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const patch = stringValue(args, 'patch')
  const files = arrayValue(meta, 'files')
  const applied = numberValue(meta, 'filesApplied')
  const failed = numberValue(meta, 'filesFailed')

  return (
    <div className="min-w-0 divide-y divide-border/70">
      <div className="pb-3">
        <MetaGrid>
          <MetaRow label="applied" value={applied} />
          <MetaRow label="failed" value={failed} />
          <MetaRow label="files" value={files.length || undefined} />
        </MetaGrid>
      </div>
      {files.length > 0 && (
        <div className="space-y-1 py-3 font-mono text-[12px] leading-relaxed">
          {files.slice(0, 12).map((file, index) => {
            const item = asRecord(file)
            const fileApplied = boolValue(item, 'applied')
            const changeType = stringValue(item, 'changeType') || 'changed'
            const path = stringValue(item, 'path')
            const error = stringValue(item, 'error')
            return (
              <div key={index} className="flex min-w-0 items-baseline gap-2">
                <span
                  className={cn(
                    'shrink-0 text-[11px] font-semibold uppercase',
                    fileApplied === false ? 'text-danger' : 'text-success'
                  )}
                >
                  {fileApplied === false ? 'failed' : changeType}
                </span>
                <span className="min-w-0 flex-1 wrap-break-word text-code-text">
                  {path || '(unknown path)'}
                </span>
                {error && (
                  <span className="min-w-0 wrap-break-word text-danger">
                    {error}
                  </span>
                )}
              </div>
            )
          })}
          {files.length > 12 && (
            <div className="text-text-muted">
              +{files.length - 12} more files
            </div>
          )}
        </div>
      )}
      {patch ? (
        <CodePreview text={patch} tone="diff" />
      ) : (
        <CodePreview text={block.text || '(no patch preview)'} />
      )}
    </div>
  )
}
