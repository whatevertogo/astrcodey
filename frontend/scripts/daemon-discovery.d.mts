export interface DaemonEndpointInfo {
  schemaVersion: number
  instanceId?: string
  pid?: number
  addr: string
  port: number
}

export interface DaemonDiscoveryOptions {
  env?: NodeJS.ProcessEnv
  platform?: NodeJS.Platform
  homedir?: string
  tmpdir?: string
  uid?: number
}

export function computeDaemonScopeId(
  dataDir: string,
  platform?: NodeJS.Platform
): string

export function resolveDaemonRuntimeDir(
  options?: DaemonDiscoveryOptions
): string

export function readDaemonEndpoint(
  options?: DaemonDiscoveryOptions
): DaemonEndpointInfo | undefined

export function resolveDaemonTarget(options?: DaemonDiscoveryOptions): string
