export interface ParsedWorkspaceFileRef {
  relativePath: string
  lineStart?: number
  lineEnd?: number
}

function normalizeSlashes(raw: string): string {
  return raw.replace(/\\/g, '/')
}

function normalizeWorkspaceDirKey(raw: string): string {
  let normalized = normalizeSlashes(raw.trim())
  if (normalized.startsWith('//?/UNC/')) {
    normalized = `//${normalized.slice('//?/UNC/'.length)}`
  } else if (normalized.startsWith('//?/')) {
    normalized = normalized.slice('//?/'.length)
  }
  while (normalized.length > 1 && normalized.endsWith('/')) {
    if (/^[A-Za-z]:\/$/.test(normalized)) break
    normalized = normalized.slice(0, -1)
  }
  return normalized
}

/**
 * 比较两个工作区目录路径是否指向同一目录（归一化斜杠、尾斜杠以及 Windows 盘符大小写）。
 */
export function isSameWorkspaceDir(
  lhs?: string | null,
  rhs?: string | null
): boolean {
  if (!lhs || !rhs) return false
  const a = normalizeWorkspaceDirKey(lhs)
  const b = normalizeWorkspaceDirKey(rhs)
  if (!a || !b) return false
  const isWindowsPath =
    (/^[A-Za-z]:(?:\/|$)/.test(a) || a.startsWith('//')) &&
    (/^[A-Za-z]:(?:\/|$)/.test(b) || b.startsWith('//'))
  return isWindowsPath ? a.toLowerCase() === b.toLowerCase() : a === b
}

function stripLeadingFileScheme(raw: string): string {
  if (!/^file:\/\//i.test(raw)) return raw
  let rest = raw.replace(/^file:\/\//i, '')
  try {
    rest = decodeURIComponent(rest)
  } catch {
    // Keep undecoded string if percent-encoding is malformed
  }
  // Windows file:///C:/... -> C:/...
  if (/^\/[A-Za-z]:\//.test(rest)) {
    rest = rest.slice(1)
  }
  return rest
}

/**
 * 将相对路径或落于 `workingDir` 内的绝对路径标准化为相对工作区路径；
 * 拒绝越出工作区的绝对路径与 `..` 穿越。
 */
export function normalizeWorkspaceRelativePath(
  rawPath: string,
  workingDir?: string | null
): string | null {
  const trimmed = rawPath.trim()
  if (!trimmed || trimmed.includes('\0')) return null
  const unschemed = normalizeSlashes(stripLeadingFileScheme(trimmed))

  const isAbsolute = unschemed.startsWith('/') || /^[A-Za-z]:\//.test(unschemed)

  let relative = unschemed
  if (isAbsolute) {
    if (!workingDir) return null
    const rootNorm = normalizeSlashes(workingDir).replace(/\/+$/, '')
    const lowerRoot = rootNorm.toLowerCase()
    const lowerPath = unschemed.toLowerCase()
    if (lowerPath === lowerRoot || !lowerPath.startsWith(`${lowerRoot}/`)) {
      return null
    }
    relative = unschemed.slice(rootNorm.length + 1)
  }

  relative = relative.replace(/^(\.\/)+/, '').replace(/^\/+/, '')
  if (!relative) return null
  const segments = relative.split('/')
  if (segments.some((seg) => seg === '..' || seg === '')) {
    return null
  }
  return relative
}

/**
 * 解析形如 `file:///e:/repo/src/main.rs#L10-L25`、`crates/foo/lib.rs#L42`
 * 或 `src/App.tsx:12` 的文件引用。
 */
export function parseWorkspaceFileRef(
  href: string,
  workingDir?: string | null
): ParsedWorkspaceFileRef | null {
  const trimmed = href.trim()
  if (!trimmed || /^(https?:|mailto:|tel:|#)/i.test(trimmed)) {
    return null
  }

  let pathPart = trimmed
  let lineStart: number | undefined
  let lineEnd: number | undefined

  const hashMatch = /#L(\d+)(?:-L?(\d+))?$/i.exec(pathPart)
  if (hashMatch) {
    lineStart = Number(hashMatch[1])
    if (hashMatch[2]) lineEnd = Number(hashMatch[2])
    pathPart = pathPart.slice(0, hashMatch.index)
  } else {
    const colonMatch = /:(\d+)(?:-(\d+))?$/.exec(pathPart)
    if (colonMatch) {
      lineStart = Number(colonMatch[1])
      if (colonMatch[2]) lineEnd = Number(colonMatch[2])
      pathPart = pathPart.slice(0, colonMatch.index)
    }
  }

  const relativePath = normalizeWorkspaceRelativePath(pathPart, workingDir)
  if (!relativePath) return null

  return {
    relativePath,
    lineStart:
      lineStart != null && Number.isFinite(lineStart) && lineStart > 0
        ? lineStart
        : undefined,
    lineEnd:
      lineEnd != null && Number.isFinite(lineEnd) && lineEnd > 0
        ? lineEnd
        : undefined,
  }
}

export function basenameOf(path: string): string {
  const norm = normalizeSlashes(path)
  return norm.split('/').filter(Boolean).pop() ?? norm
}

export function splitWorkspacePath(path: string): {
  name: string
  dir: string
} {
  const norm = normalizeSlashes(path).replace(/\/+$/, '')
  const idx = norm.lastIndexOf('/')
  if (idx < 0) return { name: norm, dir: '' }
  return { name: norm.slice(idx + 1), dir: norm.slice(0, idx) }
}
