export interface ExternalLinkInfo {
  kind: 'web' | 'mailto'
  protocol: 'https' | 'http' | 'mailto'
  href: string
  host: string
  pathHint: string
}

export interface MenuPosition {
  left: number
  top: number
}

const MAX_EXTERNAL_URL_LEN = 8192

function hasControlChars(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i)
    if (code <= 0x1f || code === 0x7f) return true
  }
  return false
}

function isTauriInternalHost(hostname: string): boolean {
  const lower = hostname.replace(/\.+$/, '').toLowerCase()
  return lower === 'tauri.localhost' || lower.endsWith('.tauri.localhost')
}

function safeDecode(value: string): string {
  try {
    return decodeURI(value)
  } catch {
    return value
  }
}

function safeDecodeComponent(value: string): string {
  try {
    return decodeURIComponent(value)
  } catch {
    return value
  }
}

/**
 * 解析并校验外部链接（`http`/`https`/`mailto`），生成用于状态栏预览与右键菜单的展示元数据。
 * 拒绝控制字符、过长 URL、非白名单协议以及 Tauri 内部静态资源主机。
 */
export function classifyExternalLink(rawHref: string): ExternalLinkInfo | null {
  const trimmed = rawHref.trim()
  if (
    !trimmed ||
    trimmed.length > MAX_EXTERNAL_URL_LEN ||
    hasControlChars(trimmed)
  ) {
    return null
  }

  let parsed: URL
  try {
    parsed = new URL(trimmed)
  } catch {
    return null
  }

  if (parsed.protocol === 'https:' || parsed.protocol === 'http:') {
    if (!parsed.hostname || isTauriInternalHost(parsed.hostname)) {
      return null
    }
    const rawPath =
      parsed.pathname === '/' && !parsed.search && !parsed.hash
        ? ''
        : `${parsed.pathname}${parsed.search}${parsed.hash}`
    return {
      kind: 'web',
      protocol: parsed.protocol === 'https:' ? 'https' : 'http',
      href: trimmed,
      host: parsed.host,
      pathHint: rawPath ? safeDecode(rawPath) : '',
    }
  }

  if (parsed.protocol === 'mailto:') {
    const recipient = safeDecodeComponent(parsed.pathname.trim())
    const query = parsed.search.slice(1).trim()
    if (!recipient && !query) {
      return null
    }
    const subject = parsed.searchParams.get('subject')?.trim() ?? ''
    return {
      kind: 'mailto',
      protocol: 'mailto',
      href: trimmed,
      host: recipient || '邮件',
      pathHint: subject ? `主题: ${subject}` : '',
    }
  }

  return null
}

function hasUnbalancedParentheses(value: string): boolean {
  let depth = 0
  for (let i = 0; i < value.length; i += 1) {
    const ch = value[i]
    if (ch === '(') {
      depth += 1
    } else if (ch === ')') {
      depth -= 1
      if (depth < 0) return true
    }
  }
  return depth !== 0
}

/**
 * 生成安全的 Markdown 行内链接；当 URL 含空白或不平衡括号时自动以 `<...>` 包裹。
 */
export function formatMarkdownLink(
  label: string | undefined,
  href: string
): string {
  const normalizedHref = href.trim()
  const fallbackLabel =
    classifyExternalLink(normalizedHref)?.host ?? normalizedHref
  const rawLabel = (label ?? '').replace(/\s+/g, ' ').trim() || fallbackLabel
  const escapedLabel = rawLabel.replace(/[[\]]/g, '\\$&')
  const needsAngleBrackets =
    /\s/.test(normalizedHref) || hasUnbalancedParentheses(normalizedHref)
  const destination = needsAngleBrackets
    ? `<${normalizedHref}>`
    : normalizedHref
  return `[${escapedLabel}](${destination})`
}

/**
 * 计算右键菜单在视口内的安全落点：优先向右下方展开，空间不足时自动向左侧或上方翻转并钳制到安全边距内。
 */
export function clampMenuPosition(
  anchorX: number,
  anchorY: number,
  menuWidth: number,
  menuHeight: number,
  viewportWidth: number,
  viewportHeight: number,
  margin = 8
): MenuPosition {
  const maxLeft = Math.max(margin, viewportWidth - menuWidth - margin)
  const maxTop = Math.max(margin, viewportHeight - menuHeight - margin)

  const preferredLeft =
    anchorX + menuWidth + margin > viewportWidth &&
    anchorX - menuWidth >= margin
      ? anchorX - menuWidth
      : anchorX
  const preferredTop =
    anchorY + menuHeight + margin > viewportHeight &&
    anchorY - menuHeight >= margin
      ? anchorY - menuHeight
      : anchorY

  return {
    left: Math.min(Math.max(preferredLeft, margin), maxLeft),
    top: Math.min(Math.max(preferredTop, margin), maxTop),
  }
}
