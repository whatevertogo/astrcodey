import type { ReactNode } from 'react'

export type DockTab =
  | {
      kind: 'file'
      id: string
      path: string
      title: string
      lineStart?: number
      lineEnd?: number
      dirty?: boolean
    }
  | {
      kind: 'diff'
      id: string
      path?: string
      title: string
    }
  | {
      kind: 'extension'
      id: string
      extensionId: string
      viewId: string
      title: string
      icon?: string | null
    }

export interface DockRenderContext {
  tab: DockTab
  sessionId: string | null
  workingDir: string | null
}

export interface DockProvider {
  id: string
  priority?: number
  match: (tab: DockTab) => boolean
  render: (context: DockRenderContext) => ReactNode
}

const dockProviders: DockProvider[] = []

export function registerDockProvider(provider: DockProvider): () => void {
  const existingIndex = dockProviders.findIndex(
    (item) => item.id === provider.id
  )
  if (existingIndex >= 0) {
    dockProviders[existingIndex] = provider
  } else {
    dockProviders.push(provider)
  }
  dockProviders.sort(
    (left, right) => (right.priority ?? 0) - (left.priority ?? 0)
  )

  return () => {
    const index = dockProviders.findIndex((item) => item.id === provider.id)
    if (index >= 0 && dockProviders[index] === provider) {
      dockProviders.splice(index, 1)
    }
  }
}

export function getDockProvider(tab: DockTab): DockProvider | undefined {
  return dockProviders.find((provider) => provider.match(tab))
}

export function listDockProviders(): readonly DockProvider[] {
  return dockProviders
}
