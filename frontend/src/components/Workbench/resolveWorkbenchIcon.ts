import type {
  ExtensionStateView,
  WorkbenchViewInfo,
} from '../../services/types'
import type { IconName } from '../ui'

export interface ActiveWorkbenchViewEntry {
  extension: ExtensionStateView
  view: WorkbenchViewInfo
}

const SUPPORTED_WORKBENCH_ICONS: Readonly<Record<string, IconName>> = {
  radio: 'radio',
  plug: 'plug',
  globe: 'globe',
  monitor: 'monitor',
  shield: 'shield',
  settings: 'settings',
  chat: 'chat',
  spark: 'spark',
  branch: 'branch',
  folder: 'folder',
  project: 'project',
  users: 'users',
  key: 'key',
  search: 'search',
  edit: 'edit',
  refresh: 'refresh',
  clock: 'clock',
  code: 'code',
  diff: 'diff',
  'file-text': 'file-text',
}

export function resolveWorkbenchIcon(icon?: string | null): IconName {
  if (!icon) return 'plug'
  return SUPPORTED_WORKBENCH_ICONS[icon.trim()] ?? 'plug'
}

export function collectActiveWorkbenchViews(
  extensions: readonly ExtensionStateView[],
  placement?: WorkbenchViewInfo['placement']
): ActiveWorkbenchViewEntry[] {
  const entries: ActiveWorkbenchViewEntry[] = []
  for (const extension of extensions) {
    if (!extension.enabled || !extension.loaded) continue
    for (const view of extension.declaration?.workbenchViews ?? []) {
      if (placement && view.placement !== placement) continue
      entries.push({ extension, view })
    }
  }
  entries.sort(
    (a, b) =>
      a.view.order - b.view.order ||
      a.extension.extensionId.localeCompare(b.extension.extensionId) ||
      a.view.id.localeCompare(b.view.id)
  )
  return entries
}
