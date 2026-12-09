import { registerDockProvider } from './dockRegistry'
import { CodeEditorPane } from './CodeEditorPane'
import { DiffReviewPane } from './DiffReviewPane'
import { ExtensionDockPane } from './ExtensionDockPane'

let registered = false

export function ensureBuiltinDockProviders(): void {
  if (registered) return
  registered = true

  registerDockProvider({
    id: 'builtin:file-editor',
    priority: 100,
    match: (tab) => tab.kind === 'file',
    render: ({ tab, sessionId, workingDir }) => {
      if (tab.kind !== 'file' || !sessionId) return null
      return (
        <CodeEditorPane
          key={`${sessionId}:${tab.path}`}
          sessionId={sessionId}
          workingDir={workingDir}
          path={tab.path}
        />
      )
    },
  })

  registerDockProvider({
    id: 'builtin:diff-review',
    priority: 100,
    match: (tab) => tab.kind === 'diff',
    render: ({ tab, sessionId }) => {
      if (tab.kind !== 'diff' || !sessionId) return null
      return <DiffReviewPane key={`${sessionId}:diff`} sessionId={sessionId} />
    },
  })

  registerDockProvider({
    id: 'builtin:extension-view',
    priority: 80,
    match: (tab) => tab.kind === 'extension',
    render: ({ tab }) => {
      if (tab.kind !== 'extension') return null
      return (
        <ExtensionDockPane
          key={`${tab.extensionId}:${tab.viewId}`}
          extensionId={tab.extensionId}
          viewId={tab.viewId}
        />
      )
    },
  })
}
