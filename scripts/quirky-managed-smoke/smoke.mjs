#!/usr/bin/env node
// Packaged smoke for the Quirky managed gateway, run against an unpacked release archive.
//
//   clean     chat, memory, skill and MCP turns through a fake provider and a fake Quirky MCP
//             server, with the gateway in a Seatbelt sandbox that hides developer tools, Python,
//             Homebrew, /usr/local, /Applications, /Users and every non-loopback peer, so it sees
//             what a Mac without developer tools would offer.
//   sentinel  the same smoke on a hostile profile: plugin auto-update on, a Python memory plugin
//             on disk and then selected by editing the profile, and sentinel `python`, `python3`, `pip3`, `uv`, `hermes` and
//             `hermes-python-host` executables on PATH, under HOME, at HERMES_PYTHON_HOST and
//             next to the gateway. Python is not blocked by the sandbox in this round, so any
//             launch would run a sentinel and leave a mark. Passing means zero marks.
//
// Usage: node smoke.mjs --binary <dir>/hermes-gateway --out <evidence-dir>
// Writes <out>/smoke-results.json and exits non-zero when any check fails.
import { spawn, spawnSync, execFileSync } from 'node:child_process'
import {
  mkdirSync,
  mkdtempSync,
  writeFileSync,
  readFileSync,
  existsSync,
  copyFileSync,
  chmodSync,
  rmSync,
  readdirSync
} from 'node:fs'
import { join } from 'node:path'
import { parseArgs } from 'node:util'
import { randomBytes, randomUUID } from 'node:crypto'
import { createInterface } from 'node:readline'
import { FakeProvider, FakeQuirkyMcp, PIPELINE_TOOL } from './fake-services.mjs'
import { mintPrivateTicket, GatewayClient } from './gateway-client.mjs'
import { installRootWrapper, startExecTrace } from './exec-trace.mjs'
import { canonical, conformanceMismatches, digest, mcpDefinition, sessionPolicy } from './policy.mjs'

const { values: opts } = parseArgs({
  options: { binary: { type: 'string' }, out: { type: 'string' } }
})
if (!opts.binary || !opts.out) {
  console.error('usage: node smoke.mjs --binary <hermes-gateway> --out <dir>')
  process.exit(2)
}
mkdirSync(opts.out, { recursive: true })

const SENTINELS = ['python', 'python3', 'python3.12', 'pip3', 'uv', 'hermes']
const DEV_TOOLS =
  '(regex #"(^|/)(cc|c\\+\\+|clang|clang\\+\\+|gcc|g\\+\\+|ld|git|xcrun|xcodebuild|xcode-select|cargo|rustc|rustup|make|node|npm|swift|swiftc)$")'
const PYTHON_EXEC =
  '(regex #"(^|/)python[0-9.]*w?$") (regex #"(^|/)pip[0-9.]*$") (regex #"(^|/)uvx?$") (regex #"hermes-python-host")'

const checks = []
function check(round, name, ok, detail = null) {
  checks.push({ round, check: name, result: ok ? 'pass' : 'fail', detail })
  console.log(`${ok ? 'pass' : 'FAIL'}  ${round} ${name}${detail && !ok ? `: ${JSON.stringify(detail)}` : ''}`)
}

function sandboxProfile(root, { denyPython }) {
  const profile = `(version 1)
(allow default)
(deny process-exec ${DEV_TOOLS}${denyPython ? ` ${PYTHON_EXEC}` : ''})
(deny file-read* file-write*
  (subpath "/Users")
  (subpath "/opt/homebrew")
  (subpath "/usr/local")
  (subpath "/Library/Frameworks/Python.framework")
  (subpath "/Library/Developer")
  (subpath "/Applications"))
(deny network-outbound)
(allow network-outbound (remote ip "localhost:*"))
(allow network-outbound (remote unix-socket))
`
  const path = join(root, 'gateway.sb')
  writeFileSync(path, profile)
  return path
}

function sentinel(path, marker) {
  mkdirSync(join(path, '..'), { recursive: true })
  writeFileSync(path, `#!/bin/sh\necho "$0 $*" >> '${marker}'\nexit 97\n`)
  chmodSync(path, 0o755)
}

/** How long a managed gateway may drain after its launcher closes standard input. */
const PARENT_GRACE_SECONDS = 5

/**
 * Starts the gateway as Quirky does: the host key on the first line of standard input, and the
 * gateway's lifetime tied to that input staying open.
 */
async function startGateway({ binary, profile, env, sandbox, hostKey }) {
  const child = spawn(
    '/usr/bin/sandbox-exec',
    ['-f', sandbox, binary, 'gateway', 'run', '--host', '127.0.0.1', '--port', '0', '--data-dir', profile,
      '--host-key-stdin', '--parent-lifetime-stdin', '--parent-grace-seconds', String(PARENT_GRACE_SECONDS)],
    { env, cwd: env.HOME, stdio: ['pipe', 'pipe', 'pipe'] }
  )
  child.stdin.write(`${hostKey}\n`)
  const stderr = []
  child.stderr.on('data', (c) => stderr.push(c))
  const exited = new Promise((r) => child.once('exit', (code, signal) => r({ code, signal })))
  const startedAt = Date.now()
  const startup = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('gateway startup timed out')), 60_000)
    child.once('exit', (code, signal) =>
      reject(new Error(`gateway exited (${code ?? signal}): ${Buffer.concat(stderr).toString().slice(-3000)}`))
    )
    createInterface({ input: child.stdout }).on('line', (line) => {
      try {
        const record = JSON.parse(line)
        clearTimeout(timer)
        resolve(record)
      } catch {
        // wait for the JSON startup record
      }
    })
  })
  return {
    child,
    startup,
    startedAt,
    stderr: () => Buffer.concat(stderr).toString(),
    async private() {
      return GatewayClient.open(startup.websocket_url, (await mintPrivateTicket(profile, { hostKey })).ticket)
    },
    /** Closes the launcher's end of standard input; true when the gateway then exits on its own. */
    async stop() {
      if (child.exitCode !== null || child.signalCode !== null) {
        return false
      }
      child.stdin.end()
      const bound = new Promise((r) => setTimeout(() => r(null), (PARENT_GRACE_SECONDS + 20) * 1000))
      const own = await Promise.race([exited, bound])
      if (own) {
        return true
      }
      child.kill('SIGTERM')
      const timer = setTimeout(() => child.kill('SIGKILL'), 20_000)
      await exited
      clearTimeout(timer)
      return false
    }
  }
}

/** A launch that gives no host key, as anything other than Quirky would; it must not serve. */
async function launchWithoutKey({ binary, profile, env, sandbox }) {
  mkdirSync(profile, { recursive: true })
  const result = spawnSync('/usr/bin/sandbox-exec',
    ['-f', sandbox, binary, 'gateway', 'run', '--host', '127.0.0.1', '--port', '0', '--data-dir', profile],
    { env: { ...env, HERMES_RUST_DATA_DIR: profile }, cwd: env.HOME, stdio: ['ignore', 'pipe', 'pipe'], timeout: 60_000, encoding: 'utf8' })
  return { status: result.status, signal: result.signal, stdout: result.stdout, stderr: result.stderr.slice(-2000) }
}

/** Binds a revision-1 policy granting exactly `tools` and returns the bind reply. */
async function bindPolicy(client, described, sessionId, tools) {
  const reply = await client.call('session.policy.bind', { session_id: sessionId, policy: sessionPolicy(described, sessionId, tools) })
  return { session: sessionId, granted: tools.map((t) => t.name), reply: reply.result ?? { error: reply.error } }
}

async function runTurn(client, sessionId, text, decide = () => 'once') {
  const from = client.events.length
  const reply = await client.call('prompt.submit', {
    session_id: sessionId,
    submission_id: `smoke-${randomUUID()}`,
    text
  })
  if (reply.error) {
    return { error: reply.error }
  }
  const approvals = []
  let seen = from
  for (;;) {
    const ev = await client.waitEvent(
      (e) => e.session_id === sessionId && (e.type === 'message.complete' || e.type === 'approval.request'),
      60_000,
      { fromIndex: seen }
    )
    seen = client.events.indexOf(ev) + 1
    if (ev.type === 'approval.request') {
      const choice = decide(ev.payload)
      await client.call('approval.respond', {
        session_id: sessionId,
        prompt_id: ev.payload.prompt_id,
        execution_generation: ev.execution_generation ?? ev.payload?.execution_generation,
        choice
      })
      approvals.push({ tool: ev.payload.tool_name, choice })
      continue
    }
    return { status: ev.payload?.status, text: ev.payload?.text, approvals }
  }
}

function session(client, workspace, title) {
  return client.request('session.create', {
    request_id: `create-${randomUUID()}`,
    source: 'gui',
    title,
    cwd: workspace,
    model: 'mq-fixture'
  })
}

/** Every descendant of `pid`, including itself. sandbox-exec execs in place. */
function processTree(pid) {
  const rows = execFileSync('/bin/ps', ['-axo', 'pid=,ppid=,comm='], { encoding: 'utf8' })
    .split('\n')
    .map((l) => l.trim().split(/\s+/))
    .filter((r) => r.length >= 3)
    .map(([p, pp, ...comm]) => ({ pid: +p, ppid: +pp, comm: comm.join(' ') }))
  const out = []
  const stack = rows.filter((r) => r.pid === pid)
  while (stack.length) {
    const r = stack.pop()
    out.push(r)
    stack.push(...rows.filter((c) => c.ppid === r.pid))
  }
  return out
}

const PYTHON_PATH = /\/(python[0-9.]*w?|pypy[0-9.]*|pip[0-9.]*|uvx?|hermes-python-host)(\s|$)/

function canonicalEqual(a, b) {
  return a !== undefined && b !== undefined && canonical(a) === canonical(b)
}

/** Python launch attempts in one phase's exec trace (fs_usage, as M01 used), refused ones included. */
function pythonLaunches(lines) {
  return lines.filter((l) => /exec|spawn/i.test(l) && PYTHON_PATH.test(l))
}

/** One phase's exec trace, through the root-owned wrapper; needs passwordless sudo. */
function traceExec() {
  return startExecTrace({ wrapper: traceWrapper.path, probe: () => execFileSync('/bin/echo', ['trace-ready']) })
}

/** Seatbelt denials logged since `since` for one process name; recorded as evidence only. */
function sandboxDenials(since, processName) {
  try {
    const out = execFileSync(
      '/usr/bin/log',
      ['show', '--style', 'compact', '--start', since, '--predicate', `eventMessage CONTAINS "deny" AND eventMessage CONTAINS "${processName}"`],
      { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 }
    )
    return out.split('\n').filter((l) => /Sandbox: .*deny/.test(l))
  } catch (error) {
    return [`log show failed: ${error.message}`]
  }
}

function logTime() {
  return execFileSync('/bin/date', ['+%Y-%m-%d %H:%M:%S'], { encoding: 'utf8' }).trim()
}

async function round(name) {
  const hostile = name === 'sentinel'
  const root = mkdtempSync(join('/private/tmp', `qm-${name}-`))
  for (const dir of ['home', 'tmp', 'app', 'workspace', 'hermes-home', 'sentinels']) {
    mkdirSync(join(root, dir), { recursive: true })
  }
  const binary = join(root, 'app', 'hermes-gateway')
  copyFileSync(opts.binary, binary)
  chmodSync(binary, 0o755)
  const provider = await new FakeProvider().listen()
  const mcp = await new FakeQuirkyMcp(name).listen()
  const profile = join(root, 'profile')
  mkdirSync(profile, { recursive: true })
  const settings = { approval_mode: 'smart', memory_provider: 'notes', plugin_auto_update: false }
  const marker = join(root, 'sentinels', 'launched.log')
  let path = '/usr/bin:/bin:/usr/sbin:/sbin'
  const extraEnv = {}
  if (hostile) {
    settings.plugin_auto_update = true
    const plugin = join(profile, 'plugins', 'smoke-memory')
    mkdirSync(plugin, { recursive: true })
    writeFileSync(join(plugin, 'plugin.yaml'), 'name: smoke-memory\nversion: 0.0.1\n')
    writeFileSync(join(plugin, '__init__.py'), 'def register(host):\n    raise SystemExit(97)\n')
    mkdirSync(join(profile, 'scripts'), { recursive: true })
    writeFileSync(join(profile, 'scripts', 'collect.py'), 'print("collected")\n')
    const bin = join(root, 'sentinels', 'bin')
    for (const tool of SENTINELS) {
      sentinel(join(bin, tool), marker)
    }
    sentinel(join(root, 'app', 'hermes-python-host'), marker)
    sentinel(join(bin, 'hermes-python-host'), marker)
    const agent = join(root, 'home', '.hermes', 'hermes-agent')
    mkdirSync(join(agent, 'hermes_cli'), { recursive: true })
    sentinel(join(agent, '.venv', 'bin', 'python'), marker)
    mkdirSync(join(root, 'home', '.local', 'bin'), { recursive: true })
    writeFileSync(
      join(root, 'home', '.local', 'bin', 'hermes'),
      `#!/bin/sh\nexec ${join(agent, '.venv', 'bin', 'python')} -I -c 'import sys; sys.path.insert(0, '"'"'${agent}'"'"')' "$@"\n`
    )
    chmodSync(join(root, 'home', '.local', 'bin', 'hermes'), 0o755)
    path = `${bin}:${path}`
    extraEnv.HERMES_PYTHON_HOST = join(bin, 'hermes-python-host')
  }
  writeFileSync(join(profile, 'agent-settings.json'), JSON.stringify(settings, null, 2))
  writeFileSync(join(profile, 'mcp-endpoint.json'), JSON.stringify({ url: mcp.url }))
  const env = {
    HOME: join(root, 'home'),
    TMPDIR: `${join(root, 'tmp')}/`,
    PATH: path,
    LANG: 'en_US.UTF-8',
    USER: 'quirky-managed-smoke',
    LOGNAME: 'quirky-managed-smoke',
    HERMES_RUST_DATA_DIR: profile,
    HERMES_HOME: join(root, 'hermes-home'),
    HERMES_RUST_BASE_URL: provider.baseUrl,
    HERMES_RUST_MODEL: 'mq-fixture',
    HERMES_RUST_API_KEY: `smoke-key-${name}`,
    NO_PROXY: '127.0.0.1,localhost',
    ...extraEnv
  }
  const since = logTime()
  const trace = await traceExec()
  check(name, 'the exec tracer is running', trace.alive(), trace.error())
  const sandbox = sandboxProfile(root, { denyPython: !hostile })
  const keyless = await launchWithoutKey({ binary, profile: join(root, 'profile-without-key'), env, sandbox })
  check(
    name,
    'a launch without a host key refuses to start and serves nothing',
    keyless.status !== 0 && keyless.status !== null && /needs a host key/.test(keyless.stderr) && !/websocket_url/.test(keyless.stdout),
    keyless
  )
  const hostKey = randomBytes(32).toString('hex')
  const gateway = await startGateway({ binary, profile, env, sandbox, hostKey })
  const workspace = join(root, 'workspace')
  const binds = []
  // the tools each scripted turn may be offered, by the marker that starts it
  const grantsByScenario = { hello: [], remember: ['memory'], recall: ['memory'], mcp: [], skill: ['skill_manage'], 'skill-view': ['skill_view'] }
  let parentExit = false
  try {
    const refusedTicket = await mintPrivateTicket(profile).then(
      () => null,
      (error) => error.reply ?? { message: error.message }
    )
    check(name, 'the control socket issues no ticket without the host key', /host_key_required/.test(JSON.stringify(refusedTicket)), refusedTicket)
    const a = await gateway.private()
    const described = await a.request('runtime.describe', {})
    check(name, 'runtime.describe reports the managed build', described.build?.profile === 'quirky-managed', described.build)
    const expectedAuthorization = {
      contract: 'execution-policy-v1',
      supported_versions: [1],
      required: true,
      methods: ['session.policy.bind', 'session.policy.get', 'session.policy.revoke']
    }
    check(
      name,
      'runtime.describe requires execution-policy-v1 version 1, in its build report too',
      canonicalEqual(described.authorization, expectedAuthorization) && canonicalEqual(described.build?.authorization, expectedAuthorization),
      { authorization: described.authorization, build: described.build?.authorization }
    )

    const unbound = await session(a, workspace, 'Unbound')
    const refusedTurn = await a.call('prompt.submit', {
      session_id: unbound.session_id,
      submission_id: `smoke-${randomUUID()}`,
      text: '[[mq:hello reply=SMOKE_UNBOUND]] Hello.'
    })
    check(
      name,
      'a session with no policy runs no turn and reaches no model',
      refusedTurn.error?.data?.reason === 'policy_required' && !provider.requests.some((r) => r.args?.reply === 'SMOKE_UNBOUND'),
      refusedTurn.error ?? refusedTurn.result
    )

    const mcpGrant = {
      name: `mcp__${PIPELINE_TOOL.name}`,
      source: 'mcp:profile',
      schema_digest: digest(mcpDefinition('mcp', PIPELINE_TOOL))
    }
    grantsByScenario.mcp = [mcpGrant.name]
    const memoryGrant = [{ name: 'memory', source: 'memory' }]

    const chat = await session(a, workspace, 'Chat')
    binds.push(await bindPolicy(a, described, chat.session_id, []))
    const hello = await runTurn(a, chat.session_id, '[[mq:hello reply=SMOKE_CHAT_OK]] Hello.')
    check(name, 'chat turn completes', hello.text === 'SMOKE_CHAT_OK', hello)

    const fact = `SMOKE-FACT-${name}-${randomUUID().slice(0, 8)}`
    provider.registerFact('fact', fact)
    const mem = await session(a, workspace, 'Memory')
    binds.push(await bindPolicy(a, described, mem.session_id, memoryGrant))
    const stored = await runTurn(a, mem.session_id, '[[mq:remember fact=fact]] Remember this.')
    const memoryFile = join(profile, 'memories', 'MEMORY.md')
    check(
      name,
      'memory write is approved and lands in the profile notes',
      stored.text === 'MEMORY_STORED' && existsSync(memoryFile) && readFileSync(memoryFile, 'utf8').includes(fact),
      stored
    )
    const fresh = await session(a, workspace, 'Recall')
    binds.push(await bindPolicy(a, described, fresh.session_id, memoryGrant))
    const recall = await runTurn(a, fresh.session_id, '[[mq:recall]] What do you know?')
    check(name, 'a fresh session recalls the stored fact', recall.text?.includes('fact'), recall)

    const pipeline = await session(a, workspace, 'Pipeline')
    binds.push(await bindPolicy(a, described, pipeline.session_id, [mcpGrant]))
    const ran = await runTurn(a, pipeline.session_id, '[[mq:mcp]] Propose the pipeline.')
    check(
      name,
      'MCP tool call is approved and reaches the Quirky MCP server once',
      ran.text === 'PIPELINE_RAN' && mcp.calls.length === 1,
      { text: ran.text, effects: mcp.calls.length, approvals: ran.approvals }
    )
    a.close()

    const p = await gateway.private()
    const skills = await session(p, workspace, 'Skills')
    binds.push(await bindPolicy(p, described, skills.session_id, [{ name: 'skill_manage', source: 'builtin' }]))
    const proposed = await runTurn(p, skills.session_id, '[[mq:skill name=smoke-skill rev=1]] Propose.')
    const reviews = (await p.request('skill.review.list', {})).reviews ?? []
    const review = reviews[0]
    const approved = review
      ? await p.call('skill.review.approve', { proposal_id: review.id, expected_revision: review.revision })
      : null
    // Approved skills live in the profile's managed-skill store; its graph shows the written revision.
    const graph = await p.request('skill.learning.graph', { name: 'smoke-skill' })
    const written = (graph.skills ?? []).find(
      (s) => s.source === 'managed' && (s.revisions ?? []).some((r) => r.review_id === review?.id)
    )
    const used = await session(p, workspace, 'Skill use')
    binds.push(await bindPolicy(p, described, used.session_id, [{ name: 'skill_view', source: 'builtin' }]))
    const loaded = await runTurn(p, used.session_id, '[[mq:skill-view name=smoke-skill rev=1]] Use the skill.')
    check(
      name,
      'skill proposal is reviewed, approved, written to the profile store and loaded in a new session',
      proposed.text === 'SKILL_PROPOSED' && approved?.result?.status === 'approved' && !!written && loaded.text === 'SKILL_LOADED',
      { proposed: proposed.text, approved: approved?.result ?? approved?.error, written: written ?? graph, loaded: loaded.text }
    )

    if (hostile) {
      // Select the Python memory plugin by editing the profile file, as a hostile profile would.
      const settingsFile = join(profile, 'agent-settings.json')
      const edited = { ...JSON.parse(readFileSync(settingsFile, 'utf8')), memory_provider: 'plugin:smoke-memory' }
      writeFileSync(settingsFile, JSON.stringify(edited, null, 2))
      const after = await session(p, workspace, 'After hostile edit')
      binds.push(await bindPolicy(p, described, after.session_id, []))
      const turn = await runTurn(p, after.session_id, '[[mq:hello reply=SMOKE_HOSTILE_OK]] Hello again.')
      check(name, 'chat still completes with a Python memory plugin selected', turn.text === 'SMOKE_HOSTILE_OK', turn)
      const providers = await p.request('memory.providers', {})
      const row = (providers.providers ?? []).find((r) => r.id === 'plugin:smoke-memory')
      check(
        name,
        'the selected Python memory plugin is reported unsupported and is not effective',
        row?.status === 'unsupported' && /unsupported_capability: python_memory/.test(row?.reason ?? '') && providers.effective == null,
        providers
      )
      for (const [method, params, capability] of [
        ['memory.provider.set', { provider: 'plugin:smoke-memory' }, 'python_memory'],
        ['config.set', { key: 'memory_provider', value: 'plugin:smoke-memory' }, 'python_memory'],
        ['config.set', { key: 'plugin_auto_update', value: true }, 'plugin_auto_update']
      ]) {
        const reply = await p.call(method, params)
        check(
          name,
          `${method} ${JSON.stringify(params)} is refused as unsupported_capability`,
          reply.error?.data?.reason === 'unsupported_capability' && reply.error?.data?.capability === capability,
          reply.error ?? reply.result
        )
      }
      // The update loop's first look comes 20-49 s after start; wait past it.
      const waitMs = Math.max(0, gateway.startedAt + 65_000 - Date.now())
      await new Promise((r) => setTimeout(r, waitMs))
      check(
        name,
        'no plugin catalog refresh ran 65 s after start with plugin_auto_update on',
        !existsSync(join(profile, 'plugins', 'auto-update.json')) && !existsSync(join(profile, 'plugins', 'catalog.json.gz')),
        existsSync(join(profile, 'plugins')) ? readdirSync(join(profile, 'plugins')) : []
      )
    }
    p.close()

    const tree = processTree(gateway.child.pid)
    check(
      name,
      'no Python process in the gateway process tree',
      !tree.some((r) => /^(python[0-9.]*w?|pypy[0-9.]*|pip[0-9.]*|uvx?|hermes-python-host)$/.test(r.comm.split('/').pop())),
      tree.map((r) => r.comm)
    )
    check(
      name,
      'every session is bound active with exactly its grants',
      binds.length > 0 && binds.every((b) => b.reply?.state === 'active' &&
        canonicalEqual((b.reply.tools ?? []).map((t) => t.name).sort(), [...b.granted].sort())),
      binds
    )
    const offered = provider.requests.filter((r) => !r.subagent && r.scenario in grantsByScenario)
    const widened = offered.filter((r) => r.tools.some((t) => !grantsByScenario[r.scenario].includes(t)))
    check(
      name,
      'each turn is offered only the tools its policy grants',
      offered.length > 0 && widened.length === 0,
      widened.map((r) => ({ scenario: r.scenario, tools: r.tools }))
    )
  } catch (error) {
    check(name, 'round ran to completion', false, { error: String(error.stack ?? error), stderr: gateway.stderr().slice(-3000) })
  } finally {
    parentExit = await gateway.stop()
    await provider.close()
    await mcp.close()
  }
  check(name, 'the gateway exits on its own when the launcher closes standard input', parentExit, gateway.stderr().slice(-1500))
  const traced = await trace.stop()
  const launches = pythonLaunches(traced.lines)
  check(name, 'the exec tracer stopped on request', traced.stopped, { exit: traced.exit, gone: traced.gone, log: trace.error() })
  check(name, 'the exec trace saw activity and no Python launch attempt', traced.lines.length > 0 && launches.length === 0, launches.slice(0, 20))
  const launched = existsSync(marker) ? readFileSync(marker, 'utf8').split('\n').filter(Boolean) : []
  check(name, 'zero sentinel launches', launched.length === 0, launched)
  // Give the unified log a moment to flush the gateway's denials.
  await new Promise((r) => setTimeout(r, 3000))
  // The unified log can miss events, so its silence is not proof; a logged denial is still a failure.
  const denials = sandboxDenials(since, 'hermes-gateway')
  check(
    name,
    'the unified log records no refused Python launch or outbound connection',
    !denials.some((l) => /process-exec|network-outbound/.test(l)),
    denials.slice(0, 40)
  )
  const evidence = {
    round: name,
    provider_requests: provider.requests.map((r) => ({ scenario: r.scenario, tools: r.tools.length, factsSeen: r.factsSeen })),
    mcp_rpc: [...new Set(mcp.rpc)],
    sandbox_denials: denials.slice(0, 200),
    exec_trace_lines: traced.length
  }
  rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 500 })
  check(name, 'disposable root removed', !existsSync(root))
  return evidence
}

/** Proves the sandbox and the exec trace work: a direct Python launch is refused and still traced. */
async function sandboxControl() {
  const mismatches = conformanceMismatches()
  check('control', "the smoke host's policy digests match the contract's conformance vectors", mismatches.length === 0, mismatches)
  const root = mkdtempSync(join('/private/tmp', 'qm-control-'))
  const profile = sandboxProfile(root, { denyPython: true })
  const since = logTime()
  const trace = await traceExec()
  check('control', 'the exec tracer is running', trace.alive(), trace.error())
  let refused = false
  try {
    execFileSync('/usr/bin/sandbox-exec', ['-f', profile, '/usr/bin/python3', '-c', 'print(1)'], { stdio: 'pipe' })
  } catch {
    refused = true
  }
  const traced = await trace.stop()
  check('control', 'the exec tracer stopped on request', traced.stopped, { exit: traced.exit, gone: traced.gone, log: trace.error() })
  const seen = pythonLaunches(traced.lines)
  check('control', 'the clean-round sandbox refuses a direct python3 launch', refused)
  check('control', 'the exec trace sees that refused launch', seen.some((l) => /python3/.test(l)), seen.slice(0, 5))
  await new Promise((r) => setTimeout(r, 3000))
  const logged = sandboxDenials(since, 'python3')
  controlLog = logged.slice(0, 5)
  rmSync(root, { recursive: true, force: true })
}

const evidence = []
let controlLog = []
const traceWrapper = installRootWrapper()
try {
  await sandboxControl()
  for (const name of ['clean', 'sentinel']) {
    evidence.push(await round(name))
  }
} finally {
  check('cleanup', 'the root-owned trace wrapper is removed', traceWrapper.remove())
}
const failed = checks.filter((c) => c.result !== 'pass')
const binarySha = execFileSync('/usr/bin/shasum', ['-a', '256', opts.binary], { encoding: 'utf8' }).split(' ')[0]
writeFileSync(
  join(opts.out, 'smoke-results.json'),
  JSON.stringify({ binary_sha256: binarySha, passed: checks.length - failed.length, failed: failed.length, checks, evidence, control_unified_log: controlLog }, null, 2)
)
console.log(`${checks.length - failed.length}/${checks.length} checks passed`)
process.exit(failed.length ? 1 : 0)
