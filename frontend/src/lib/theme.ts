export type ThemePreference = 'light' | 'dark' | 'system'
export type ResolvedTheme = 'light' | 'dark'

type ThemeListener = (
  preference: ThemePreference,
  resolved: ResolvedTheme
) => void

const STORAGE_KEY = 'astrocode-theme'
const listeners = new Set<ThemeListener>()

function notifyThemeListeners(
  preference: ThemePreference,
  resolved: ResolvedTheme
): void {
  for (const listener of listeners) {
    listener(preference, resolved)
  }
}

export function getStoredTheme(): ThemePreference {
  try {
    const stored = localStorage.getItem(STORAGE_KEY)
    if (stored === 'light' || stored === 'dark' || stored === 'system') {
      return stored
    }
  } catch {
    // Ignore storage errors (e.g. private mode or restricted iframe/webview).
  }
  return 'system'
}

export function resolveTheme(preference: ThemePreference): ResolvedTheme {
  if (preference === 'system') {
    return window.matchMedia('(prefers-color-scheme: dark)').matches
      ? 'dark'
      : 'light'
  }
  return preference
}

export function getResolvedTheme(): ResolvedTheme {
  const attr = document.documentElement.dataset.theme
  if (attr === 'light' || attr === 'dark') {
    return attr
  }
  return resolveTheme(getStoredTheme())
}

export function applyTheme(preference: ThemePreference): ResolvedTheme {
  const resolved = resolveTheme(preference)
  document.documentElement.dataset.theme = resolved
  return resolved
}

export function setTheme(preference: ThemePreference): ResolvedTheme {
  try {
    localStorage.setItem(STORAGE_KEY, preference)
  } catch {
    // Ignore storage errors (e.g. quota exceeded or restricted storage).
  }
  const resolved = applyTheme(preference)
  notifyThemeListeners(preference, resolved)
  return resolved
}

export function subscribeTheme(listener: ThemeListener): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export function initTheme(): ThemePreference {
  const preference = getStoredTheme()
  applyTheme(preference)

  window
    .matchMedia('(prefers-color-scheme: dark)')
    .addEventListener('change', () => {
      if (getStoredTheme() === 'system') {
        const resolved = applyTheme('system')
        notifyThemeListeners('system', resolved)
      }
    })

  return preference
}
