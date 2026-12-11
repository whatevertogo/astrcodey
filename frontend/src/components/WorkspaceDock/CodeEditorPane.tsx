import { useEffect, useRef } from 'react'
import { defaultKeymap, history, historyKeymap } from '@codemirror/commands'
import {
  EditorState,
  RangeSetBuilder,
  StateEffect,
  StateField,
  Transaction,
} from '@codemirror/state'
import {
  Decoration,
  type DecorationSet,
  EditorView,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
} from '@codemirror/view'
import {
  selectSessionFileDirty,
  selectSessionFileDoc,
  useWorkspaceStore,
} from '../../store/workspace'
import {
  astrcodeEditorTheme,
  astrcodeSyntaxHighlighting,
  languageExtensionForPath,
} from './codemirrorTheme'
import { PathBreadcrumb } from './PathBreadcrumb'

const setRevealLinesEffect = StateEffect.define<{
  fromLine: number
  toLine: number
} | null>()

const revealLineField = StateField.define<DecorationSet>({
  create() {
    return Decoration.none
  },
  update(decorations, tr) {
    for (const effect of tr.effects) {
      if (effect.is(setRevealLinesEffect)) {
        if (!effect.value) return Decoration.none
        const builder = new RangeSetBuilder<Decoration>()
        const maxLine = tr.state.doc.lines
        const start = Math.max(1, Math.min(effect.value.fromLine, maxLine))
        const end = Math.max(start, Math.min(effect.value.toLine, maxLine))
        const mark = Decoration.line({ class: 'cm-reveal-line' })
        for (let lineNo = start; lineNo <= end; lineNo += 1) {
          const line = tr.state.doc.line(lineNo)
          builder.add(line.from, line.from, mark)
        }
        return builder.finish()
      }
    }
    return decorations.map(tr.changes)
  },
  provide: (field) => EditorView.decorations.from(field),
})

interface CodeEditorPaneProps {
  sessionId: string
  workingDir: string | null
  path: string
}

export function CodeEditorPane({
  sessionId,
  workingDir,
  path,
}: CodeEditorPaneProps) {
  const doc = useWorkspaceStore((state) =>
    selectSessionFileDoc(state, sessionId, path)
  )
  const dirty = useWorkspaceStore((state) =>
    selectSessionFileDirty(state, sessionId, path)
  )

  const openFile = useWorkspaceStore((s) => s.openFile)
  const reloadFile = useWorkspaceStore((s) => s.reloadFile)
  const updateDraft = useWorkspaceStore((s) => s.updateDraft)
  const saveFile = useWorkspaceStore((s) => s.saveFile)
  const openDiff = useWorkspaceStore((s) => s.openDiff)

  const containerRef = useRef<HTMLDivElement>(null)
  const viewRef = useRef<EditorView | null>(null)
  const applyingExternalRef = useRef(false)

  const readOnly = Boolean(doc?.isBinary || doc?.truncated)

  useEffect(() => {
    const container = containerRef.current
    if (!container || !doc || doc.loading || doc.error || doc.isBinary) {
      return
    }
    const initialDoc =
      selectSessionFileDoc(useWorkspaceStore.getState(), sessionId, path)
        ?.content ?? ''

    const saveShortcut = keymap.of([
      {
        key: 'Mod-s',
        preventDefault: true,
        run: () => {
          void saveFile(sessionId, path)
          return true
        },
      },
    ])

    const state = EditorState.create({
      doc: initialDoc,
      extensions: [
        lineNumbers(),
        highlightActiveLine(),
        highlightActiveLineGutter(),
        history(),
        saveShortcut,
        keymap.of([...defaultKeymap, ...historyKeymap]),
        astrcodeEditorTheme,
        astrcodeSyntaxHighlighting,
        revealLineField,
        EditorState.readOnly.of(readOnly),
        EditorView.editable.of(!readOnly),
        ...languageExtensionForPath(path),
        EditorView.updateListener.of((update) => {
          if (!update.docChanged || applyingExternalRef.current) return
          updateDraft(sessionId, path, update.state.doc.toString())
        }),
      ],
    })

    const view = new EditorView({ state, parent: container })
    viewRef.current = view

    return () => {
      view.destroy()
      viewRef.current = null
    }
    // Recreate editor instance only when target file / availability / readOnly changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionId, path, readOnly, doc?.loading, doc?.error, doc?.isBinary])

  const externalRevision = doc?.externalRevision
  const docLoading = doc?.loading
  const docIsBinary = doc?.isBinary

  // Sync external reloads into existing EditorView without running on every keystroke.
  useEffect(() => {
    const view = viewRef.current
    if (!view || docLoading || docIsBinary || externalRevision == null) return
    const latestDoc = selectSessionFileDoc(
      useWorkspaceStore.getState(),
      sessionId,
      path
    )
    if (!latestDoc) return
    const currentText = view.state.doc.toString()
    if (currentText === latestDoc.content) return
    applyingExternalRef.current = true
    try {
      view.dispatch({
        changes: { from: 0, to: currentText.length, insert: latestDoc.content },
        annotations: Transaction.addToHistory.of(false),
      })
    } finally {
      applyingExternalRef.current = false
    }
  }, [sessionId, path, externalRevision, docLoading, docIsBinary])

  // Scroll to and highlight requested line range (#Lstart-end).
  useEffect(() => {
    const view = viewRef.current
    const range = doc?.revealRange
    if (!view || !range || doc?.loading) return
    const maxLine = view.state.doc.lines
    const fromLine = Math.max(1, Math.min(range.lineStart, maxLine))
    const toLine = Math.max(
      fromLine,
      Math.min(range.lineEnd ?? fromLine, maxLine)
    )
    const target = view.state.doc.line(fromLine)
    view.dispatch({
      selection: { anchor: target.from },
      effects: [
        setRevealLinesEffect.of({ fromLine, toLine }),
        EditorView.scrollIntoView(target.from, { y: 'center' }),
      ],
    })
  }, [doc?.revealRange, doc?.loading])

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-editor-bg">
      <PathBreadcrumb
        sessionId={sessionId}
        workingDir={workingDir}
        path={path}
        dirty={dirty}
        saving={doc?.saving}
        onSelectFile={(nextPath) => void openFile(sessionId, nextPath)}
        onSave={() => void saveFile(sessionId, path)}
        onReload={() => void reloadFile(sessionId, path)}
        onOpenDiff={() => void openDiff(sessionId, path)}
      />

      {doc?.externalModified ? (
        <div
          role="status"
          className="flex flex-wrap items-center justify-between gap-2 border-b border-warning/25 bg-warning-soft/50 px-3 py-1.5 text-[12px] text-warning"
        >
          <span>磁盘文件已被 Agent 或外部进程修改，保存前请选择处理方式。</span>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              className="rounded border border-warning/30 bg-surface px-2 py-0.5 text-[11.5px] font-medium text-text-primary hover:bg-surface-muted"
              onClick={() => void reloadFile(sessionId, path)}
            >
              重载磁盘版本
            </button>
            <button
              type="button"
              className="rounded border border-border bg-surface px-2 py-0.5 text-[11.5px] font-medium text-text-secondary hover:bg-surface-muted hover:text-text-primary"
              onClick={() => void openDiff(sessionId, path)}
            >
              对比 Diff
            </button>
            <button
              type="button"
              className="rounded border border-danger/30 bg-danger-soft px-2 py-0.5 text-[11.5px] font-medium text-danger hover:brightness-105"
              onClick={() => void saveFile(sessionId, path, true)}
            >
              覆盖保存
            </button>
          </div>
        </div>
      ) : null}

      {doc?.truncated ? (
        <div className="border-b border-border bg-surface-soft px-3 py-1.5 text-[11.5px] text-text-muted">
          文件超过 2 MiB，当前以只读截断模式预览，禁止直接写回。
        </div>
      ) : null}

      {doc?.loading ? (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          正在读取 {path}…
        </div>
      ) : doc?.error ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-2 px-6 text-center">
          <p className="text-[13px] text-danger">{doc.error}</p>
          <button
            type="button"
            className="rounded-md border border-border bg-surface px-3 py-1 text-[12px] text-text-secondary hover:bg-surface-muted hover:text-text-primary"
            onClick={() => void reloadFile(sessionId, path)}
          >
            重试
          </button>
        </div>
      ) : doc?.isBinary ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-1 px-6 text-center text-[12.5px] text-text-muted">
          <p className="font-medium text-text-primary">二进制文件</p>
          <p>
            {path}（{(doc.bytes / 1024).toFixed(1)}{' '}
            KB），暂不支持在代码编辑器中查看。
          </p>
        </div>
      ) : (
        <div ref={containerRef} className="min-h-0 flex-1 overflow-hidden" />
      )}
    </div>
  )
}
