import { clsx, type ClassValue } from 'clsx'
import { twMerge } from 'tailwind-merge'

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function toggleSetItem<T>(current: ReadonlySet<T>, item: T): Set<T> {
  const next = new Set(current)
  if (next.has(item)) {
    next.delete(item)
  } else {
    next.add(item)
  }
  return next
}

export function projectNameFromDir(workingDir: string): string {
  return workingDir.split(/[\\/]/).filter(Boolean).pop() ?? workingDir
}

function localCalendarDayDiff(fromMs: number, toMs: number): number {
  const from = new Date(fromMs)
  const to = new Date(toMs)
  const fromDayUtc = Date.UTC(
    from.getFullYear(),
    from.getMonth(),
    from.getDate()
  )
  const toDayUtc = Date.UTC(to.getFullYear(), to.getMonth(), to.getDate())
  return Math.max(0, Math.round((toDayUtc - fromDayUtc) / 86_400_000))
}

/** 格式化为紧凑相对时间（如 `now`、`5m`、`8h`、`1d`、`3d`），非法时间返回空串。 */
export function formatRelativeTime(
  isoString: string | null | undefined,
  nowMs: number = Date.now()
): string {
  if (!isoString) return ''
  const parsed = Date.parse(isoString)
  if (!Number.isFinite(parsed)) return ''
  const diffSec = Math.max(0, Math.floor((nowMs - parsed) / 1000))
  if (diffSec < 60) return 'now'
  const diffMin = Math.floor(diffSec / 60)
  if (diffMin < 60) return `${diffMin}m`
  const diffHours = Math.floor(diffMin / 60)
  const calendarDays = localCalendarDayDiff(parsed, nowMs)
  if (calendarDays === 0 || diffHours < 6) return `${diffHours}h`
  const diffDays = Math.max(1, calendarDays, Math.floor(diffHours / 24))
  if (diffDays < 30) return `${diffDays}d`
  if (diffDays < 365) {
    return `${Math.max(1, Math.min(11, Math.floor(diffDays / 30)))}mo`
  }
  return `${Math.floor(diffDays / 365)}y`
}
