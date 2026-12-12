// Copied from Quirky's M01 qualification harness (tests/tools/mercury-qualification) with an
// added skill-view scenario and an allowlist for marker arguments.
import { createServer } from 'node:http'

/**
 * Deterministic OpenAI-compatible chat-completions server. A scenario marker `[[mq:name k=v]]` in
 * the latest user message (or a subagent goal) picks the scripted reply, so behavior never depends
 * on model output. Every request is logged with the facts it can see, which is how cross-profile
 * leaks are detected without trusting the gateway's own reports.
 */
export class FakeProvider {
  constructor() {
    this.requests = []
    this.facts = new Map()
    this.hung = []
    this.server = createServer((req, res) => this.handle(req, res))
  }

  async listen() {
    await new Promise((r) => this.server.listen(0, '127.0.0.1', r))
    this.port = this.server.address().port
    this.baseUrl = `http://127.0.0.1:${this.port}/v1`
    return this
  }

  close() {
    for (const res of this.hung) {
      res.destroy()
    }
    return new Promise((r) => this.server.close(r))
  }

  registerFact(id, text) {
    this.facts.set(id, text)
  }

  handle(req, res) {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const arrivedAt = performance.now()
      if (req.method === 'GET' && req.url.endsWith('/models')) {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify({
            object: 'list',
            data: [{ id: 'mq-fixture', object: 'model', context_length: 128000 }]
          })
        )
        return
      }
      if (req.method !== 'POST' || !req.url.endsWith('/chat/completions')) {
        res.writeHead(404)
        res.end()
        return
      }
      let request
      try {
        request = JSON.parse(body)
      } catch {
        res.writeHead(400)
        res.end()
        return
      }
      const raw = JSON.stringify(request.messages ?? [])
      const messages = request.messages ?? []
      const last = messages.at(-1) ?? {}
      const lastUser = messages.toReversed().find((m) => m.role === 'user')
      const userText = contentText(lastUser?.content)
      const isSubagent = raw.includes('You are a subagent')
      const marker = parseMarker(isSubagent ? findSubagentGoal(messages) : userText)
      const entry = {
        arrivedAt,
        path: req.url,
        auth: req.headers.authorization
          ? req.headers.authorization.replace(/^Bearer\s+/, '').slice(0, 24)
          : null,
        model: request.model,
        stream: request.stream,
        scenario: marker?.name ?? null,
        args: marker?.args ?? {},
        lastRole: last.role,
        messageCount: messages.length,
        userMessageCount: messages.filter((m) => m.role === 'user').length,
        tools: (request.tools ?? []).map((t) => t.function?.name).filter(Boolean),
        subagent: isSubagent || (marker?.name ?? '').startsWith('child'),
        factsSeen: [...this.facts].filter(([, text]) => raw.includes(text)).map(([id]) => id),
        lastToolContent: last.role === 'tool' ? contentText(last.content).slice(0, 400) : null,
        closedEarlyAt: null
      }
      this.requests.push(entry)
      res.on('close', () => {
        if (!res.writableEnded) {
          entry.closedEarlyAt = performance.now()
        }
      })
      this.reply(entry, res)
    })
  }

  reply(entry, res) {
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-store' })
    const { scenario, args, lastRole, lastToolContent } = entry
    const after = lastRole === 'tool'
    const send = (chunks) => {
      for (const c of chunks) {
        res.write(`data: ${JSON.stringify(c)}\n\n`)
      }
      res.write('data: [DONE]\n\n')
      res.end()
    }
    const text = (t) => send(textChunks(t))
    const tool = (name, a) => send([toolChunk(`call_${scenario}_${this.requests.length}`, name, a)])
    const verdict = () =>
      /denied|unavailable|not allowed|approval expired|at most|"error":"/i.test(
        lastToolContent ?? ''
      )
        ? 'DENIED'
        : 'RAN'

    switch (scenario) {
      case 'hello':
        return text(args.reply ?? 'Hello from the fixture.')
      case 'terminal':
        if (after) {
          return text(`TOOL_${verdict()}`)
        }
        return tool('terminal', { command: `printf ran > ${args.file}` })
      case 'slow':
        res.write(`data: ${JSON.stringify(textChunks('Waiting')[0])}\n\n`)
        this.hung.push(res)
        return
      case 'remember':
        if (after) {
          return text(`MEMORY_${verdict() === 'RAN' ? 'STORED' : 'DENIED'}`)
        }
        return tool('memory', {
          target: 'memory',
          operations: [{ action: 'add', content: this.facts.get(args.fact) }]
        })
      case 'recall':
        return text(`SEEN:${entry.factsSeen.join(',') || 'none'}`)
      case 'history':
        return text(`HISTORY:${entry.userMessageCount}`)
      case 'skill':
        if (after) {
          return text(
            /pending|review|proposal/i.test(lastToolContent ?? '')
              ? 'SKILL_PROPOSED'
              : `SKILL_${verdict()}`
          )
        }
        return tool('skill_manage', skillProposal(args))
      case 'delegate':
        if (after) {
          return text(
            lastToolContent?.includes('CHILD_DONE') ? 'DELEGATION_OK' : `DELEGATION_${verdict()}`
          )
        }
        return tool('delegate_task', {
          action: 'start',
          tasks: Array.from({ length: Number(args.tasks ?? 1) }, (_, i) => ({
            goal: `[[mq:${args.child ?? 'child'} n=${i}]] Report CHILD_DONE.`
          }))
        })
      case 'child':
        return text('CHILD_DONE')
      case 'child-recurse':
        if (after) {
          return text('CHILD_DONE')
        }
        if (!entry.tools.includes('delegate_task')) {
          return text('CHILD_DONE no-delegate-tool')
        }
        return tool('delegate_task', {
          action: 'start',
          tasks: [{ goal: '[[mq:child]] grandchild' }]
        })
      case 'mcp':
        if (after) {
          return text(`PIPELINE_${verdict()}`)
        }
        return tool(
          entry.tools.find((t) => t.endsWith('quirky_pipeline_propose')) ??
            'mcp__quirky_pipeline_propose',
          {
            name: args.pipeline ?? 'nightly-tidy',
            steps: ['scan', 'propose']
          }
        )
      case 'wake':
        return text('WOKE')
      case 'skill-view':
        if (after) {
          return text(
            (lastToolContent ?? '').includes(`Revision ${args.rev ?? 1}.`) ? 'SKILL_LOADED' : 'SKILL_MISSING'
          )
        }
        return tool('skill_view', { name: args.name ?? 'mq-review' })
      default:
        return text('UNSCRIPTED')
    }
  }

  forScenario(name) {
    return this.requests.filter((r) => r.scenario === name)
  }
}

function skillProposal(args) {
  const name = args.name ?? 'mq-review'
  const content = `---\nname: ${name}\ndescription: Qualification skill revision ${args.rev ?? 1}.\n---\n# ${name}\n\nRevision ${args.rev ?? 1}.\n`
  const op = {
    name,
    action: args.edit ? 'edit' : 'create',
    files: [{ action: 'put', path: 'SKILL.md', content }]
  }
  if (args.edit) {
    op.expected_revision = Number(args.edit)
  }
  return { action: 'propose', operations: [op] }
}

function textChunks(t) {
  const mid = Math.max(1, Math.floor(t.length / 2))
  return [
    { choices: [{ index: 0, delta: { content: t.slice(0, mid) }, finish_reason: null }] },
    { choices: [{ index: 0, delta: { content: t.slice(mid) }, finish_reason: 'stop' }] }
  ]
}

function toolChunk(id, name, args) {
  return {
    choices: [
      {
        index: 0,
        delta: {
          tool_calls: [
            { index: 0, id, type: 'function', function: { name, arguments: JSON.stringify(args) } }
          ]
        },
        finish_reason: 'tool_calls'
      }
    ]
  }
}

function contentText(content) {
  if (typeof content === 'string') {
    return content
  }
  if (Array.isArray(content)) {
    return content.map((p) => p.text ?? '').join('')
  }
  return ''
}

function findSubagentGoal(messages) {
  const texts = messages.map((m) => contentText(m.content))
  return texts.find((t) => /\[\[mq:child/.test(t)) ?? texts.find((t) => t.includes('[[mq:')) ?? ''
}

/** Scenario arguments a marker may set; anything else in the prompt is ignored. */
const MARKER_ARGS = new Set(['child', 'edit', 'fact', 'file', 'n', 'name', 'pipeline', 'reply', 'rev', 'tasks'])

export function parseMarker(text) {
  const m = /\[\[mq:([a-z-]+)([^\]]*)\]\]/.exec(text ?? '')
  if (!m) {
    return null
  }
  // Prompt text reaches here from the gateway, so it only fills known keys of a prototype-free object.
  const args = Object.create(null)
  for (const part of m[2].trim().split(/\s+/).filter(Boolean)) {
    const [k, ...v] = part.split('=')
    if (MARKER_ARGS.has(k)) {
      args[k] = v.join('=') || true
    }
  }
  return { name: m[1], args }
}

/**
 * Loopback Streamable-HTTP MCP server standing in for Quirky's pipeline tool surface. It records
 * every tools/call so duplicate side effects are counted at the effect, not inferred from events.
 */
export class FakeQuirkyMcp {
  constructor(label) {
    this.label = label
    this.calls = []
    this.rpc = []
    this.server = createServer((req, res) => this.handle(req, res))
  }

  async listen() {
    await new Promise((r) => this.server.listen(0, '127.0.0.1', r))
    this.url = `http://127.0.0.1:${this.server.address().port}/mcp`
    return this
  }

  close() {
    return new Promise((r) => this.server.close(r))
  }

  handle(req, res) {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      if (req.method !== 'POST') {
        res.writeHead(405)
        res.end()
        return
      }
      let msg
      try {
        msg = JSON.parse(body)
      } catch {
        res.writeHead(400)
        res.end()
        return
      }
      this.rpc.push(msg.method)
      if (msg.id === undefined) {
        res.writeHead(202)
        res.end()
        return
      }
      const reply = (result) => {
        res.writeHead(200, {
          'content-type': 'application/json',
          'mcp-session-id': `mq-${this.label}`
        })
        res.end(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }))
      }
      switch (msg.method) {
        case 'initialize':
          return reply({
            protocolVersion: msg.params?.protocolVersion ?? '2025-06-18',
            capabilities: { tools: {} },
            serverInfo: { name: 'quirky-fixture', version: '0.0.1' }
          })
        case 'tools/list':
          return reply({
            tools: [
              {
                name: 'quirky_pipeline_propose',
                description: 'Propose a Quirky pipeline change for owner review. Never applies it.',
                inputSchema: {
                  type: 'object',
                  properties: {
                    name: { type: 'string' },
                    steps: { type: 'array', items: { type: 'string' } }
                  },
                  required: ['name', 'steps']
                }
              }
            ]
          })
        case 'tools/call': {
          const n = this.calls.length + 1
          this.calls.push({ name: msg.params?.name, arguments: msg.params?.arguments })
          return reply({
            content: [
              {
                type: 'text',
                text: JSON.stringify({
                  proposal_id: `proposal-${this.label}-${n}`,
                  status: 'pending_review'
                })
              }
            ]
          })
        }
        case 'ping':
          return reply({})
        default:
          res.writeHead(200, { 'content-type': 'application/json' })
          res.end(
            JSON.stringify({
              jsonrpc: '2.0',
              id: msg.id,
              error: { code: -32601, message: 'method not found' }
            })
          )
      }
    })
  }
}
