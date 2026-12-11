import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import {
  healthCheckOptions,
  isReadyStatus,
  resolveDevServerHost,
} from './dev-server.mjs'
import {
  computeDaemonScopeId,
  resolveDaemonRuntimeDir,
  resolveDaemonTarget,
} from './daemon-discovery.mjs'

assert.equal(resolveDevServerHost({}), '127.0.0.1')
assert.equal(
  resolveDevServerHost({ TAURI_DEV_HOST: '192.168.1.10' }),
  '192.168.1.10'
)

assert.deepEqual(healthCheckOptions('127.0.0.1', 5173), {
  hostname: '127.0.0.1',
  port: 5173,
  path: '/',
})
assert.equal('family' in healthCheckOptions('127.0.0.1', 5173), false)
assert.equal(isReadyStatus(200), true)
assert.equal(isReadyStatus(304), true)
assert.equal(isReadyStatus(404), false)
assert.equal(isReadyStatus(500), false)
assert.equal(isReadyStatus(undefined), false)

// Daemon discovery & dynamic target resolution
const tempRuntime = fs.mkdtempSync(
  path.join(os.tmpdir(), 'astrcode-daemon-disc-')
)
try {
  assert.equal(
    resolveDaemonRuntimeDir({ env: { ASTRCODE_RUNTIME_DIR: tempRuntime } }),
    tempRuntime
  )
  assert.equal(
    resolveDaemonTarget({ env: { ASTRCODE_RUNTIME_DIR: tempRuntime } }),
    'http://127.0.0.1:3847'
  )

  fs.writeFileSync(
    path.join(tempRuntime, 'endpoint.json'),
    JSON.stringify({
      schemaVersion: 1,
      instanceId: 'inst-1',
      pid: 1234,
      addr: '127.0.0.1:54321',
      port: 54321,
      protocolVersion: 1,
      appVersion: '0.4.1',
      mode: 'managedByLeases',
      startedAt: '2026-12-10T10:00:00Z',
    })
  )
  assert.equal(
    resolveDaemonTarget({ env: { ASTRCODE_RUNTIME_DIR: tempRuntime } }),
    'http://127.0.0.1:54321'
  )

  // Updating endpoint.json dynamically updates target without restarting Vite.
  fs.writeFileSync(
    path.join(tempRuntime, 'endpoint.json'),
    JSON.stringify({
      schemaVersion: 1,
      instanceId: 'inst-2',
      pid: 2345,
      addr: '127.0.0.1:55555',
      port: 55555,
      protocolVersion: 1,
      appVersion: '0.4.1',
      mode: 'managedByLeases',
      startedAt: '2026-12-10T10:05:00Z',
    })
  )
  assert.equal(
    resolveDaemonTarget({ env: { ASTRCODE_RUNTIME_DIR: tempRuntime } }),
    'http://127.0.0.1:55555'
  )

  assert.equal(
    resolveDaemonTarget({
      env: {
        ASTRCODE_RUNTIME_DIR: tempRuntime,
        ASTRCODE_SERVER_URL: 'http://127.0.0.1:9999/',
      },
    }),
    'http://127.0.0.1:9999'
  )

  // Malformed endpoint.addr values must fall back to DEFAULT_SERVER_URL.
  for (const invalidAddr of [
    '127.0.0.1:55555/evil',
    'user@127.0.0.1:55555',
    '127.0.0.1',
    '127.0.0.1:99999',
    'http://127.0.0.1:55555',
  ]) {
    fs.writeFileSync(
      path.join(tempRuntime, 'endpoint.json'),
      JSON.stringify({
        schemaVersion: 1,
        addr: invalidAddr,
        port: 55555,
      })
    )
    assert.equal(
      resolveDaemonTarget({ env: { ASTRCODE_RUNTIME_DIR: tempRuntime } }),
      'http://127.0.0.1:3847',
      `invalid addr must be rejected: ${invalidAddr}`
    )
  }

  // IPv6 bracketed host:port and default HTTP port 80 remain valid.
  for (const validAddr of ['[::1]:8080', '127.0.0.1:80']) {
    fs.writeFileSync(
      path.join(tempRuntime, 'endpoint.json'),
      JSON.stringify({
        schemaVersion: 1,
        addr: validAddr,
        port: 80,
      })
    )
    assert.equal(
      resolveDaemonTarget({ env: { ASTRCODE_RUNTIME_DIR: tempRuntime } }),
      `http://${validAddr}`
    )
  }

  const scope1 = computeDaemonScopeId(tempRuntime)
  const scope2 = computeDaemonScopeId(path.join(tempRuntime, '.'))
  assert.equal(scope1.length, 16)
  assert.equal(scope1, scope2)
} finally {
  fs.rmSync(tempRuntime, { recursive: true, force: true })
}
