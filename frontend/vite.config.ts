import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import tls from 'node:tls'
import react, { reactCompilerPreset } from '@vitejs/plugin-react'
import babel from '@rolldown/plugin-babel'
import tailwindcss from '@tailwindcss/vite'
import { defineConfig, type Plugin } from 'vite'
import { resolveDaemonTarget } from './scripts/daemon-discovery.mjs'

interface TargetEndpoint {
  isHttps: boolean
  hostname: string
  port: number
  origin: string
  hostHeader: string
}

function resolveTargetEndpoint(): TargetEndpoint {
  const url = new URL(resolveDaemonTarget())
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new Error(`Unsupported daemon target protocol: ${url.protocol}`)
  }
  const isHttps = url.protocol === 'https:'
  const defaultPort = isHttps ? 443 : 80
  const port = Number(url.port || defaultPort)
  return {
    isHttps,
    hostname: url.hostname,
    port,
    origin: url.origin,
    hostHeader: port === defaultPort ? url.hostname : `${url.hostname}:${port}`,
  }
}

function dynamicDaemonProxyPlugin(): Plugin {
  return {
    name: 'astrcode-dynamic-daemon-proxy',
    configureServer(server) {
      server.middlewares.use('/api', (req, res, next) => {
        const originalUrl = req.originalUrl
        if (!originalUrl || !originalUrl.startsWith('/api')) {
          next()
          return
        }

        const target = resolveTargetEndpoint()
        const requestFn = target.isHttps ? https.request : http.request
        const upstreamReq = requestFn(
          {
            hostname: target.hostname,
            port: target.port,
            path: originalUrl,
            method: req.method,
            headers: { ...req.headers, host: target.hostHeader },
          },
          (upstreamRes) => {
            upstreamRes.on('error', () => {
              if (!res.writableEnded) {
                res.destroy()
              }
            })
            res.writeHead(upstreamRes.statusCode ?? 502, upstreamRes.headers)
            res.flushHeaders()
            upstreamRes.pipe(res)
          }
        )

        upstreamReq.on('error', (error) => {
          if (!res.headersSent) {
            res.statusCode = 502
            res.setHeader('Content-Type', 'application/json')
            res.end(
              JSON.stringify({
                code: 'daemon_unreachable',
                message: `Unable to reach AstrCode daemon at ${target.origin}: ${error.message}`,
              })
            )
          } else {
            res.end()
          }
        })

        req.on('close', () => {
          if (!req.complete) {
            upstreamReq.destroy()
          }
        })
        res.on('close', () => {
          if (!res.writableEnded) {
            upstreamReq.destroy()
          }
        })
        req.pipe(upstreamReq)
      })

      server.httpServer?.on('upgrade', (req, clientSocket, head) => {
        const url = req.url ?? ''
        if (!url.startsWith('/api/')) {
          return
        }

        const target = resolveTargetEndpoint()
        const onUpstreamConnect = () => {
          const lines = [`${req.method ?? 'GET'} ${url} HTTP/1.1`]
          for (let i = 0; i < req.rawHeaders.length; i += 2) {
            const name = req.rawHeaders[i]
            const value = req.rawHeaders[i + 1]
            lines.push(
              name.toLowerCase() === 'host'
                ? `Host: ${target.hostHeader}`
                : `${name}: ${value}`
            )
          }
          if (!req.headers.host) {
            lines.push(`Host: ${target.hostHeader}`)
          }
          upstreamSocket.write(`${lines.join('\r\n')}\r\n\r\n`)
          if (head.length > 0) {
            upstreamSocket.write(head)
          }
          upstreamSocket.pipe(clientSocket)
          clientSocket.pipe(upstreamSocket)
        }
        const upstreamSocket = target.isHttps
          ? tls.connect(
              {
                host: target.hostname,
                port: target.port,
                servername: target.hostname,
              },
              onUpstreamConnect
            )
          : net.connect(target.port, target.hostname, onUpstreamConnect)

        const teardown = () => {
          upstreamSocket.destroy()
          clientSocket.destroy()
        }
        upstreamSocket.on('error', teardown)
        clientSocket.on('error', teardown)
      })
    },
  }
}

const devHost = process.env.TAURI_DEV_HOST
const host = devHost || '127.0.0.1'

export default defineConfig({
  plugins: [
    react(),
    babel({ presets: [reactCompilerPreset()] }),
    tailwindcss(),
    dynamicDaemonProxyPlugin(),
  ],
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
    host,
    hmr: devHost ? { protocol: 'ws', host: devHost, port: 5174 } : undefined,
    watch: { ignored: ['**/src-tauri/**'] },
  },
})
