// The host side of execution-policy-v1 as the smoke plays it: canonical digests, MCP tool
// definitions as the model sees them, and policy documents for one session.
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'

export const CONFORMANCE = new URL('../../crates/gateway/tests/fixtures/execution-policy-v1.json', import.meta.url)

/** UTF-8 JSON with object keys sorted by code point and no insignificant whitespace. */
export function canonical(value) {
  if (Array.isArray(value)) {
    return `[${value.map(canonical).join(',')}]`
  }
  if (value !== null && typeof value === 'object') {
    const keys = Object.keys(value).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
    return `{${keys.map((k) => `${JSON.stringify(k)}:${canonical(value[k])}`).join(',')}}`
  }
  return JSON.stringify(value)
}

export function digest(value) {
  return `sha256:${createHash('sha256').update(canonical(value), 'utf8').digest('hex')}`
}

/** An MCP tool as the gateway offers it to the model, which is what its schema digest covers. */
export function mcpDefinition(prefix, tool) {
  return {
    type: 'function',
    function: { name: `${prefix}__${tool.name}`, description: tool.description ?? 'External MCP tool', parameters: tool.inputSchema }
  }
}

/** Mismatches between this implementation and the contract's conformance vectors; empty when it agrees. */
export function conformanceMismatches(path = CONFORMANCE) {
  const vectors = JSON.parse(readFileSync(path, 'utf8'))
  const problems = []
  for (const p of vectors.policies ?? []) {
    if (canonical(p.normalized) !== p.canonical || digest(p.normalized) !== p.digest) problems.push(`policy ${p.name}`)
  }
  for (const t of vectors.tools ?? []) {
    const definition = mcpDefinition(t.prefix, t.mcp_tool)
    if (canonical(definition) !== t.canonical || digest(definition) !== t.digest) problems.push(`tool ${t.name}`)
  }
  if (!vectors.policies?.length || !vectors.tools?.length) problems.push('no vectors')
  return problems
}

/** A revision-1 policy for one session of the described gateway. */
export function sessionPolicy(described, sessionId, tools, revision = 1) {
  return {
    version: 1,
    policy_id: `quirky-smoke-${sessionId}`,
    revision,
    actor: 'quirky-supervisor',
    role: 'reviewer',
    profile: described.profile_id,
    session: sessionId,
    gateway_generation: described.authority_epoch,
    tools
  }
}
