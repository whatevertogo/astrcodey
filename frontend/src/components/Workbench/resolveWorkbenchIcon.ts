import type { IconName } from '../ui'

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
