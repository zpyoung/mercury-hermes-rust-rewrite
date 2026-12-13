// The exec-trace wrapper stops only its own tracer, within its bound, and reports how it stopped.
// QM_REQUIRE_SUDO=1 also requires the root-owned install path the smoke uses.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { statSync } from 'node:fs'
import { dirname } from 'node:path'
import { installRootWrapper, processExists, startExecTrace } from './exec-trace.mjs'

const ticker = (onTerm) => ['/bin/sh', '-c', `trap '${onTerm}' TERM; while :; do echo tick; sleep 0.2; done`]
const COOPERATIVE = ticker('exit 0')
const STUBBORN = ticker('')

test('a tracer that honours SIGTERM stops cleanly and its output closes', async () => {
  const trace = await startExecTrace({ sudo: false, command: COOPERATIVE, graceSeconds: 2 })
  assert.ok(trace.alive(), trace.error())
  const { tracer } = trace.pids()
  const result = await trace.stop({ settleMs: 200 })
  assert.equal(result.stopped, true, trace.error())
  assert.ok(result.lines.includes('tick'))
  assert.equal(processExists(tracer), false)
  assert.match(trace.error(), /tracer-stopped/)
})

test('a tracer that ignores SIGTERM is killed within the grace period and reported as not stopped', async () => {
  const trace = await startExecTrace({ sudo: false, command: STUBBORN, graceSeconds: 1 })
  const { tracer } = trace.pids()
  const started = Date.now()
  const result = await trace.stop({ settleMs: 0 })
  assert.equal(result.stopped, false)
  assert.equal(result.exit?.code, 3)
  assert.equal(processExists(tracer), false)
  assert.ok(Date.now() - started < 8000, 'the stop is bounded')
})

test('a tracer that exited before the stop is reported, not counted as stopped', async () => {
  const trace = await startExecTrace({ sudo: false, command: ['/bin/sh', '-c', 'echo tick; exit 0'], graceSeconds: 1 })
  const result = await trace.stop({ settleMs: 300 })
  assert.equal(result.stopped, false)
  assert.equal(result.exit?.code, 4)
})

test('stopping a trace leaves an identical process it did not start running', async () => {
  const decoy = spawn(STUBBORN[0], STUBBORN.slice(1), { stdio: 'ignore' })
  try {
    const trace = await startExecTrace({ sudo: false, command: STUBBORN, graceSeconds: 1 })
    await trace.stop({ settleMs: 0 })
    assert.equal(processExists(decoy.pid), true, 'the decoy survived')
  } finally {
    decoy.kill('SIGKILL')
  }
})

test('the root-owned wrapper runs as root, stops by its own PID and is removed', { skip: process.env.QM_REQUIRE_SUDO !== '1' && 'needs passwordless sudo' }, async () => {
  const installed = installRootWrapper()
  try {
    const stat = statSync(installed.path)
    assert.equal(stat.uid, 0)
    assert.equal(stat.mode & 0o777, 0o555)
    const dir = statSync(dirname(installed.path))
    assert.equal(dir.uid, 0)
    assert.equal(dir.mode & 0o022, 0, 'only root can change the directory')
    const trace = await startExecTrace({ wrapper: installed.path, command: ['/bin/sh', '-c', 'id -u; ' + COOPERATIVE[2]], graceSeconds: 2 })
    assert.equal(trace.lines[0], '0', 'the tracer runs as root')
    const { tracer } = trace.pids()
    const result = await trace.stop({ settleMs: 200 })
    assert.equal(result.stopped, true, trace.error())
    assert.equal(processExists(tracer), false)
  } finally {
    assert.equal(installed.remove(), true, 'the wrapper directory is removed')
  }
})
