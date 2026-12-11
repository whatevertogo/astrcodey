import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const DAEMON_SCHEMA_VERSION = 1
const DAEMON_SCOPE_HEX_LEN = 16
const DEFAULT_SERVER_URL = 'http://127.0.0.1:3847'

function stripWindowsVerbatimPrefix(raw) {
  if (raw.startsWith('\\\\?\\UNC\\')) {
    return `\\\\${raw.slice(8)}`
  }
  if (raw.startsWith('\\\\?\\')) {
    return raw.slice(4)
  }
  return raw
}

function canonicalizeExistingPrefix(targetPath) {
  try {
    return fs.realpathSync(targetPath)
  } catch {
    // Walk upward until an existing ancestor can be canonicalized.
  }
  const tail = []
  let current = targetPath
  while (true) {
    const parent = path.dirname(current)
    const base = path.basename(current)
    if (!base || parent === current) {
      return targetPath
    }
    tail.push(base)
    current = parent
    try {
      const canonical = fs.realpathSync(current)
      return path.join(canonical, ...tail.reverse())
    } catch {
      // Keep walking upward.
    }
  }
}

/**
 * Matches `astrcode_infra::paths::daemon_scope_id` across Windows, macOS, and Linux.
 */
export function computeDaemonScopeId(dataDir, platform = process.platform) {
  const resolved = canonicalizeExistingPrefix(dataDir)
  let normalized = stripWindowsVerbatimPrefix(resolved).replace(/\\/g, '/')
  while (normalized.length > 1 && normalized.endsWith('/')) {
    if (
      platform === 'win32' &&
      normalized.length === 3 &&
      normalized[1] === ':'
    ) {
      break
    }
    normalized = normalized.slice(0, -1)
  }
  if (platform === 'win32') {
    normalized = normalized.toLowerCase()
  }
  return crypto
    .createHash('sha256')
    .update(normalized, 'utf8')
    .digest('hex')
    .slice(0, DAEMON_SCOPE_HEX_LEN)
}

function osRuntimeBaseDir({
  env = process.env,
  platform = process.platform,
  homedir = os.homedir(),
  tmpdir = os.tmpdir(),
  uid = typeof process.getuid === 'function' ? process.getuid() : 0,
} = {}) {
  if (platform === 'win32') {
    const localAppData =
      env.LOCALAPPDATA?.trim() || path.join(homedir, 'AppData', 'Local')
    return path.join(localAppData, 'astrcode', 'run')
  }
  if (platform === 'darwin') {
    return path.join(tmpdir, 'astrcode-run')
  }
  const xdgRuntimeDir = env.XDG_RUNTIME_DIR?.trim()
  if (xdgRuntimeDir) {
    return path.join(xdgRuntimeDir, 'astrcode')
  }
  return path.join(tmpdir, `astrcode-run-${uid}`)
}

export function resolveDaemonRuntimeDir({
  env = process.env,
  platform = process.platform,
  homedir = os.homedir(),
  tmpdir = os.tmpdir(),
  uid = typeof process.getuid === 'function' ? process.getuid() : 0,
} = {}) {
  const explicit = env.ASTRCODE_RUNTIME_DIR?.trim()
  if (explicit) {
    return explicit
  }
  const astrcodeHome = env.ASTRCODE_HOME_DIR?.trim() || homedir
  const dataDir = path.join(astrcodeHome, '.astrcode')
  const base = osRuntimeBaseDir({ env, platform, homedir, tmpdir, uid })
  return path.join(base, computeDaemonScopeId(dataDir, platform))
}

function isValidHostPort(raw) {
  if (typeof raw !== 'string') return false
  const trimmed = raw.trim()
  if (!trimmed || /[\s/?#@]/.test(trimmed)) return false
  const portMatch = /:(\d{1,5})$/.exec(trimmed)
  if (!portMatch) return false
  const port = Number(portMatch[1])
  if (!Number.isInteger(port) || port < 1 || port > 65535) return false
  try {
    const parsed = new URL(`http://${trimmed}`)
    return (
      parsed.protocol === 'http:' &&
      parsed.pathname === '/' &&
      parsed.search === '' &&
      parsed.hash === '' &&
      parsed.username === '' &&
      parsed.password === '' &&
      Boolean(parsed.hostname)
    )
  } catch {
    return false
  }
}

export function readDaemonEndpoint(options = {}) {
  const runtimeDir = resolveDaemonRuntimeDir(options)
  const endpointPath = path.join(runtimeDir, 'endpoint.json')
  try {
    const raw = fs.readFileSync(endpointPath, 'utf8')
    const parsed = JSON.parse(raw)
    if (
      parsed &&
      parsed.schemaVersion === DAEMON_SCHEMA_VERSION &&
      isValidHostPort(parsed.addr) &&
      typeof parsed.port === 'number' &&
      parsed.port > 0
    ) {
      return { ...parsed, addr: parsed.addr.trim() }
    }
    return undefined
  } catch {
    return undefined
  }
}

export function resolveDaemonTarget(options = {}) {
  const env = options.env ?? process.env
  const explicitUrl = env.ASTRCODE_SERVER_URL?.trim()
  if (explicitUrl) {
    return explicitUrl.replace(/\/+$/, '')
  }
  const endpoint = readDaemonEndpoint(options)
  if (endpoint && isValidHostPort(endpoint.addr)) {
    return `http://${endpoint.addr}`
  }
  return DEFAULT_SERVER_URL
}
