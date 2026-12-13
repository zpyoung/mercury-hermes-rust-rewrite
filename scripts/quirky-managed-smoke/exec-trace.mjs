// Starts and stops a system-wide exec trace through exec-trace.sh, so the trace stops by its own
// recorded tracer PID and the smoke never signals a root process it does not own.
import { spawn, spawnSync, execFileSync } from 'node:child_process'
import { existsSync } from 'node:fs'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { fileURLToPath } from 'node:url'

export const WRAPPER = fileURLToPath(new URL('./exec-trace.sh', import.meta.url))
export const FS_USAGE = ['/usr/bin/fs_usage', '-w', '-f', 'exec']

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

/**
 * Copies the wrapper into a fresh root-owned directory, so nothing unprivileged can change it
 * while it runs as root. `remove()` deletes the directory and reports whether it is gone.
 */
export function installRootWrapper() {
  const dir = execFileSync('/usr/bin/sudo', ['-n', '/usr/bin/mktemp', '-d', '/private/tmp/qm-trace.XXXXXX'], {
    encoding: 'utf8'
  }).trim()
  const path = join(dir, 'exec-trace.sh')
  // readable by the smoke user so it can check the copy; still writable only by root
  execFileSync('/usr/bin/sudo', ['-n', '/bin/chmod', '0755', dir])
  execFileSync('/usr/bin/sudo', ['-n', '/usr/bin/install', '-o', 'root', '-g', 'wheel', '-m', '0555', WRAPPER, path])
  return {
    path,
    remove: () => spawnSync('/usr/bin/sudo', ['-n', '/bin/rm', '-rf', dir], { timeout: 10000 }).status === 0 && !existsSync(dir)
  }
}

/** Whether a process exists, including one owned by root that this user cannot signal. */
export function processExists(pid) {
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    return error.code === 'EPERM'
  }
}

/**
 * Starts `command` under the wrapper (`sudo` runs it as root) and waits until it prints its
 * first line, running `probe` to give an idle tracer something to report.
 */
export async function startExecTrace({ wrapper = WRAPPER, command = FS_USAGE, sudo = true, graceSeconds = 10, probe } = {}) {
  const argv = [wrapper, String(graceSeconds), ...command]
  const child = sudo
    ? spawn('/usr/bin/sudo', ['-n', '/bin/bash', ...argv], { stdio: ['pipe', 'pipe', 'pipe'] })
    : spawn('/bin/bash', argv, { stdio: ['pipe', 'pipe', 'pipe'] })
  const lines = []
  const stderr = []
  child.stderr.on('data', (c) => stderr.push(c))
  createInterface({ input: child.stdout }).on('line', (line) => lines.push(line))
  const exited = new Promise((r) => child.once('exit', (code, signal) => r({ code, signal })))
  const closed = new Promise((r) => child.stdout.once('close', r))
  const log = () => Buffer.concat(stderr).toString()
  const pids = () => {
    const m = /wrapper-pid (\d+) tracer-pid (\d+)/.exec(log())
    return m ? { wrapper: Number(m[1]), tracer: Number(m[2]) } : null
  }
  for (let i = 0; i < 20 && lines.length === 0 && child.exitCode === null; i++) {
    if (probe) probe()
    await sleep(500)
  }
  return {
    lines,
    pids,
    error: () => log().slice(-500),
    alive: () => child.exitCode === null && lines.length > 0 && pids() !== null,
    /**
     * Asks the wrapper to stop by closing its stdin and waits, bounded, for it to exit and for the
     * trace output to close. `stopped` holds only when the tracer ended on SIGTERM and is gone.
     */
    async stop({ settleMs = 1500 } = {}) {
      await sleep(settleMs)
      const recorded = pids()
      child.stdin.end()
      const bound = (graceSeconds + 10) * 1000
      const finished = await Promise.race([Promise.all([exited, closed]).then(([e]) => e), sleep(bound).then(() => null)])
      if (!finished && recorded) {
        const kill = sudo ? ['/usr/bin/sudo', ['-n', '/bin/kill', '-KILL']] : ['/bin/kill', ['-KILL']]
        spawnSync(kill[0], [...kill[1], String(recorded.tracer), String(recorded.wrapper)], { timeout: 10000 })
        await Promise.race([exited, sleep(5000)])
      }
      const gone = recorded !== null && !processExists(recorded.tracer)
      return { lines, exit: finished, gone, stopped: finished?.code === 0 && gone }
    }
  }
}
