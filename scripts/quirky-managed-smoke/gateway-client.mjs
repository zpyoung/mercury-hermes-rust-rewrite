// Adapted from Quirky's M01 qualification harness (tests/tools/mercury-qualification). The smoke
// never reads the profile's reusable gateway token: every socket uses a one-use interactive ticket
// from the private control socket of the exact profile under test, over loopback only.
import { connect as netConnect } from 'node:net'
import { existsSync, realpathSync } from 'node:fs'
import { join } from 'node:path'

/**
 * Asks the profile owner's private control socket at `<dataDir>/gateway.sock` for an interactive
 * ticket, after checking that the owner answering is the one for `dataDir`. A managed owner
 * issues one only to a caller presenting its host key.
 */
export async function mintPrivateTicket(dataDir, { hostKey } = {}) {
  const socketPath = join(dataDir, 'gateway.sock')
  if (!existsSync(socketPath)) {
    throw new Error(`no control socket at ${socketPath}`)
  }
  const identify = await controlCall(socketPath, 'identify', {})
  const home = identify.hermes_home ?? identify.profile_id
  if (typeof home !== 'string' || !existsSync(home) || realpathSync(home) !== realpathSync(dataDir)) {
    throw new Error(`control socket ${socketPath} belongs to another profile`)
  }
  const ticket = await controlCall(socketPath, 'session-ticket', {
    profile_id: home,
    instance_id: identify.instance_id,
    purpose: 'interactive',
    ...(hostKey ? { host_key: hostKey } : {})
  })
  return { ticket: ticket.ticket, identify }
}

/** The gateway's WebSocket URL, accepted only on plain loopback with the native path. */
export function loopbackSocketUrl(wsUrl) {
  const url = new URL(wsUrl)
  if (url.protocol !== 'ws:' || url.hostname !== '127.0.0.1' || url.pathname !== '/api/ws') {
    throw new Error(`refusing a non-loopback gateway socket: ${url.protocol}//${url.host}${url.pathname}`)
  }
  return url
}

function controlCall(socketPath, verb, params) {
  return new Promise((resolve, reject) => {
    const sock = netConnect(socketPath)
    let buf = ''
    const timer = setTimeout(() => {
      sock.destroy()
      reject(new Error(`control socket ${verb} timed out`))
    }, 5000)
    sock.on('error', (e) => {
      clearTimeout(timer)
      reject(e)
    })
    sock.on('connect', () =>
      sock.write(`${JSON.stringify({ protocol: 1, id: 1, verb, params })}\n`)
    )
    sock.on('data', (d) => {
      buf += d
      const nl = buf.indexOf('\n')
      if (nl === -1) {
        return
      }
      clearTimeout(timer)
      sock.end()
      const reply = JSON.parse(buf.slice(0, nl))
      if (reply.ok === false) {
        reject(Object.assign(new Error(`control ${verb} refused`), { reply }))
      } else {
        resolve(reply.result)
      }
    })
  })
}

/** JSON-RPC client over the native gateway WebSocket with an event log and predicate waits. */
export class GatewayClient {
  static async open(wsUrl, ticket, { native = true } = {}) {
    const url = loopbackSocketUrl(wsUrl)
    if (native) {
      url.searchParams.set('native_dial', '1')
    } else {
      url.searchParams.set('ticket', ticket)
    }
    const protocols = native ? ['hermes-gateway-v1', `hermes-gateway-ticket.${ticket}`] : undefined
    const ws = new WebSocket(url, protocols)
    const client = new GatewayClient(ws)
    await new Promise((resolve, reject) => {
      setTimeout(() => reject(new Error('websocket open timed out')), 15_000)
      ws.addEventListener('open', resolve, { once: true })
      ws.addEventListener(
        'error',
        (e) => reject(new Error(`websocket error: ${e.message ?? 'unknown'}`)),
        { once: true }
      )
      ws.addEventListener(
        'close',
        (e) => reject(new Error(`websocket closed during open: ${e.code} ${e.reason}`)),
        { once: true }
      )
    })
    client.ready = await client.waitEvent((e) => e.type === 'gateway.ready', 10_000)
    return client
  }

  constructor(ws) {
    this.ws = ws
    this.nextId = 1
    this.pending = new Map()
    this.events = []
    this.frames = []
    this.waiters = []
    this.closed = null
    ws.addEventListener('message', (m) => this.onFrame(String(m.data)))
    ws.addEventListener('close', (e) => {
      this.closed = { code: e.code, reason: e.reason }
      for (const p of this.pending.values()) {
        p.reject(new Error(`socket closed ${e.code} ${e.reason}`))
      }
      this.pending.clear()
    })
  }

  onFrame(text) {
    const msg = JSON.parse(text)
    const at = performance.now()
    this.frames.push({ at, msg })
    if (msg.id !== undefined && this.pending.has(msg.id)) {
      const p = this.pending.get(msg.id)
      this.pending.delete(msg.id)
      p.resolve({ ...msg, receivedAt: at })
      return
    }
    if (msg.method === 'event') {
      const event = { ...msg.params, receivedAt: at }
      this.events.push(event)
      this.waiters = this.waiters.filter((w) => {
        if (!w.pred(event)) {
          return true
        }
        clearTimeout(w.timer)
        w.resolve(event)
        return false
      })
    }
  }

  /** Raw call: resolves with the whole reply frame, including `error`. */
  call(method, params = {}, timeoutMs = 30_000) {
    const id = this.nextId++
    const sentAt = performance.now()
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id)
        reject(new Error(`${method} timed out`))
      }, timeoutMs)
      this.pending.set(id, {
        resolve: (v) => {
          clearTimeout(timer)
          resolve({ ...v, sentAt, method, params })
        },
        reject: (e) => {
          clearTimeout(timer)
          reject(e)
        }
      })
      this.ws.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }))
    })
  }

  /** Call that throws on a JSON-RPC error. */
  async request(method, params = {}, timeoutMs) {
    const reply = await this.call(method, params, timeoutMs)
    if (reply.error) {
      throw Object.assign(new Error(`${method}: ${reply.error.message}`), { rpcError: reply.error })
    }
    return reply.result
  }

  waitEvent(pred, timeoutMs = 30_000, { fromIndex = 0 } = {}) {
    const existing = this.events.slice(fromIndex).find(pred)
    if (existing) {
      return Promise.resolve(existing)
    }
    return new Promise((resolve, reject) => {
      const waiter = { pred, resolve }
      waiter.timer = setTimeout(() => {
        this.waiters = this.waiters.filter((w) => w !== waiter)
        reject(new Error('timed out waiting for event'))
      }, timeoutMs)
      this.waiters.push(waiter)
    })
  }

  eventsFor(sessionId, fromIndex = 0) {
    return this.events.slice(fromIndex).filter((e) => e.session_id === sessionId)
  }

  close() {
    try {
      this.ws.close()
    } catch {
      // already closed
    }
  }
}

/** Opens a native socket with the private control-socket ticket of `dataDir`'s owner. */
export async function openPrivate(startup, dataDir, options) {
  const { ticket } = await mintPrivateTicket(dataDir, options)
  return GatewayClient.open(startup.websocket_url, ticket)
}
