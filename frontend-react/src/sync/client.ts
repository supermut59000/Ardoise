import type { Operation } from './operation'
import { getApiKey } from '@/lib/auth'
import { getGroupToken } from '@/lib/groupToken'
import { Capacitor, CapacitorHttp } from '@capacitor/core'

/** The over-the-wire operation: exactly our Operation minus the local `synced` flag. */
export type WireOp = Omit<Operation, 'synced'>

export interface GroupInfo {
  groupId: string
  shareCode: string
  groupToken: string
  serverGeneration: string
}

// Configurable at build time; defaults to a same-origin /api/v1 (prod behind a proxy).
export const API_BASE = import.meta.env.VITE_API_URL ?? '/api/v1'

/**
 * Public APP key embedded at build time (VITE_APP_KEY, mobile builds only).
 * It lets the app work without the owner's server password: normal app access
 * (groups still require their per-group token / invite code, stats readable),
 * while the server rejects it on admin endpoints (donations counter). A key
 * typed manually by the user always takes priority.
 */
const EMBEDDED_APP_KEY: string = import.meta.env.VITE_APP_KEY ?? ''
function apiKeyToSend(): string | null {
  const stored = getApiKey()
  return stored && stored.length > 0 ? stored : EMBEDDED_APP_KEY.length > 0 ? EMBEDDED_APP_KEY : null
}

export class SyncError extends Error {
  status?: number
  constructor(message: string, status?: number) {
    super(message)
    this.name = 'SyncError'
    this.status = status
  }
}

/** 429 from the server's per-client budgets (see rust/src/rate.rs). Carries the
 *  server's own waiting time so the UI can say something true. */
export class RateLimitedError extends SyncError {
  retryAfterMs: number
  constructor(message: string, retryAfterMs: number) {
    super(message, 429)
    this.name = 'RateLimitedError'
    this.retryAfterMs = retryAfterMs
  }
}

/** The throttle only works if the client stops trying: hammering during the
 *  window spends the budget again and turns a soft limit into a stuck app.
 *  One module-wide cooldown — every group, both streams, both transports —
 *  backed by the server's own Retry-After (never more than 2 min). */
let cooldownUntilMs = 0

function retryAfterMillis(headers: Headers | Record<string, string> | undefined): number {
  let raw: string | undefined
  if (headers instanceof Headers) {
    raw = headers.get('retry-after') ?? undefined
  } else if (headers) {
    // CapacitorHttp hands back a plain object whose key casing depends on the
    // native stack (Android lowercases, iOS keeps the wire casing).
    const wanted = 'retry-after'
    for (const [k, v] of Object.entries(headers)) {
      if (k.toLowerCase() === wanted) {
        raw = v
        break
      }
    }
  }
  const secs = Number(raw)
  if (!Number.isFinite(secs) || secs <= 0) return 30_000 // a 429 without Retry-After still means "wait"
  return Math.min(Math.round(secs * 1000), 120_000)
}

function beginCooldown(headers: Headers | Record<string, string> | undefined): never {
  const retryAfterMs = retryAfterMillis(headers)
  cooldownUntilMs = Math.max(cooldownUntilMs, Date.now() + retryAfterMs)
  throw new RateLimitedError('Trop de requetes vers le serveur', retryAfterMs)
}

function assertNotCoolingDown(): void {
  const wait = cooldownUntilMs - Date.now()
  if (wait > 0) throw new RateLimitedError('Trop de requetes vers le serveur', wait)
}

/** Test seam: forget the backoff window. */
export function resetRateCooldown(): void {
  cooldownUntilMs = 0
}

/** A request that never settles (half-open connection, wedged upstream) would
 *  otherwise hold the sync engine's in-flight lock forever. 15s is generous for
 *  a LAN/homelab round trip; the abort surfaces as a transient SyncError. */
const REQUEST_TIMEOUT_MS = 15_000

function requestTimeout(): AbortSignal | undefined {
  // Older WebViews may lack AbortSignal.timeout; they just skip the guard.
  return typeof AbortSignal.timeout === 'function' ? AbortSignal.timeout(REQUEST_TIMEOUT_MS) : undefined
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  assertNotCoolingDown()
  const key = apiKeyToSend()
  const groupToken = getGroupTokenFromPath(path)
  const url = `${API_BASE}${path}`
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    ...(key ? { 'X-API-Key': key } : {}),
    ...(groupToken ? { 'X-Group-Token': groupToken } : {}),
  }
  let status: number
  let data: unknown
  let responseHeaders: Headers | Record<string, string> | undefined
  if (Capacitor.isNativePlatform()) {
    // Native HTTP bridge: bypasses the WebView's CORS and mixed-content
    // blocks (playbook ~/Work/guide-app-android/ §5.7, pattern VroomVroom).
    // JSON endpoints only — the SSE stream (openEventStream) stays on raw
    // fetch, because the bridge buffers the whole response before resolving.
    try {
      const res = await CapacitorHttp.request({
        url,
        method: (init?.method ?? 'GET').toUpperCase(),
        headers,
        data: init?.body ?? undefined,
        readTimeout: REQUEST_TIMEOUT_MS,
      })
      status = res.status
      data = res.data
      responseHeaders = res.headers
    } catch (e) {
      // Network unreachable / offline / timed out: transient, not a rejection.
      throw new SyncError(e instanceof Error ? e.message : 'network error')
    }
  } else {
    let res: Response
    try {
      res = await fetch(url, {
        ...init,
        signal: requestTimeout(),
        headers: { ...headers, ...init?.headers },
      })
    } catch (e) {
      // Network unreachable / offline / timed out: transient, not a rejection.
      throw new SyncError(e instanceof Error ? e.message : 'network error')
    }
    status = res.status
    responseHeaders = res.headers
    if (res.ok) data = await res.json()
  }
  if (status === 429) beginCooldown(responseHeaders)
  if (status === 401) {
    // Missing/wrong shared password. Callers decide whether to prompt.
    throw new SyncError('Mot de passe du serveur requis', 401)
  }
  if (status < 200 || status >= 300) {
    throw new SyncError(`HTTP ${status}`, status)
  }
  return data as T
}

/** Donations panel data (server: GET /system/stats). */
export interface AppStats {
  month: string
  monthly_users: number
  /** Monthly user capacity reached on the donation ladder (server-side tiers). */
  users_capacity: number
  monthly_donations: number
  /** Legacy linear target; used only when the server has no ladder yet. */
  donations_goal: number
  donations_month: string
  currency: string
  /** Ladder steps (EUR/month -> users), ascending. Absent on older servers. */
  capacity_tiers?: { at: number; users: number }[]
  /** Next step to aim for, null when the top tier is reached. */
  next_tier_at?: number | null
  next_tier_users?: number | null
}

/**
 * Fetch the monthly stats for the donations panel. Returns null when the
 * endpoint is missing (older server build) or offline — the panel degrades to
 * a hint. A 401 (missing server password) is rethrown so the caller can open
 * the key dialog, like the rest of the app.
 */
export async function getStats(): Promise<AppStats | null> {
  try {
    return await request<AppStats>('/system/stats')
  } catch (e) {
    if (e instanceof SyncError && e.status === 401) throw e
    return null
  }
}

/** Validate a candidate password against the server. Used by the key dialog. */
export type AuthCheckResult = 'ok' | 'rejected' | 'unreachable'

export async function checkApiKey(key: string): Promise<AuthCheckResult> {
  if (Capacitor.isNativePlatform()) {
    try {
      const res = await CapacitorHttp.request({
        url: `${API_BASE}/system/auth-check`,
        method: 'GET',
        headers: { 'X-API-Key': key },
        readTimeout: REQUEST_TIMEOUT_MS,
      })
      return res.status >= 200 && res.status < 300 ? 'ok' : 'rejected'
    } catch {
      return 'unreachable'
    }
  }
  try {
    const res = await fetch(`${API_BASE}/system/auth-check`, {
      signal: requestTimeout(),
      headers: { 'X-API-Key': key },
    })
    return res.ok ? 'ok' : 'rejected'
  } catch {
    return 'unreachable'
  }
}

/** Extract the group token for a request path. `path` may be relative or a full
 *  URL (dev API_BASE). Handles both shapes: /groups/{id}/... and the multi-group
 *  /groups/events stream — for the latter any requested group's token works; the
 *  server keeps only the groups that token is valid for. Null for non-group paths
 *  (and in dev mode: the server then checks nothing). */
export function getGroupTokenFromPath(path: string): string | null {
  const u = new URL(path, 'http://local')
  // Multi-group SSE first: /groups/{id}/events would otherwise capture 'events'
  // as an id via the regex below.
  if (u.pathname.endsWith('/groups/events')) {
    for (const gid of u.searchParams.get('groups')?.split(',') ?? []) {
      const token = getGroupToken(gid)
      if (token) return token
    }
    return null
  }
  const match = u.pathname.match(/\/groups\/([^/]+)/)
  return match ? getGroupToken(decodeURIComponent(match[1])) : null
}

export function toWire(op: Operation): WireOp {
  return {
    opId: op.opId,
    groupId: op.groupId,
    entity: op.entity,
    entityId: op.entityId,
    action: op.action,
    payload: op.payload,
    actor: op.actor,
    lamport: op.lamport,
    createdAt: op.createdAt,
  }
}

export function registerGroup(groupId: string): Promise<GroupInfo> {
  return request<GroupInfo>('/groups/register', {
    method: 'POST',
    body: JSON.stringify({ groupId }),
  })
}

export function resolveCode(shareCode: string): Promise<GroupInfo> {
  return request<GroupInfo>(`/groups/resolve/${encodeURIComponent(shareCode)}`)
}

/** One round trip: push `ops` and pull everything new since `since` in the
 *  same request (replaces the old push-then-pull pair). `accepted` counts the
 *  ops actually stored (duplicates are not re-stored but are still accepted). */
export function syncOps(
  groupId: string,
  ops: WireOp[],
  since: number,
  reseed = false,
): Promise<{ accepted: number; ops: WireOp[]; cursor: number; serverGeneration: string }> {
  return request(`/groups/${groupId}/sync`, {
    method: 'POST',
    body: JSON.stringify({ ops, since, reseed }),
  })
}

/**
 * Open a wake stream. `EventSource` cannot send the X-API-Key header, hence
 * fetch + ReadableStream. Rejects on non-2xx (e.g. 401/404 as a SyncError).
 */
async function openSse(url: string, signal: AbortSignal): Promise<Response> {
  // Same credential resolution as `request`: a stored owner password first,
  // else the embedded public app key (mobile builds). Using getApiKey() alone
  // sent NO key on native builds → permanent 401 reconnect loop on streams.
  const key = apiKeyToSend()
  // Derive group token from the URL (incl. ?groups= for the multi-group stream)
  const groupToken = getGroupTokenFromPath(url)
  let res: Response
  try {
    res = await fetch(url, {
      signal,
      headers: { Accept: 'text/event-stream', ...(key ? { 'X-API-Key': key } : {}), ...(groupToken ? { 'X-Group-Token': groupToken } : {}) },
    })
  } catch (e) {
    throw new SyncError(e instanceof Error ? e.message : 'network error')
  }
  if (res.status === 429) beginCooldown(res.headers)
  if (!res.ok || !res.body) throw new SyncError(`HTTP ${res.status}`, res.status)
  return res
}

/**
 * Shared SSE body reader for both wake streams. Frames are separated by a
 * blank line; a frame may arrive split across chunks, so buffer until the
 * terminator is complete. Comments (": connected", ": keepalive") arrive as
 * ('message', '') and are ignored by the callers. Resolves when the stream
 * ends (server close, proxy idle timeout, network drop); the caller
 * reconnects with backoff.
 */
async function readSseFrames(
  body: ReadableStream<Uint8Array>,
  onFrame: (event: string, data: string) => void,
): Promise<void> {
  const reader = body.getReader()
  const decoder = new TextDecoder()
  let buf = ''
  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done) return
      buf += decoder.decode(value, { stream: true })
      let nl: number
      while ((nl = buf.indexOf('\n\n')) >= 0) {
        const frame = buf.slice(0, nl)
        buf = buf.slice(nl + 2)
        let event = 'message'
        let data = ''
        for (const line of frame.split('\n')) {
          if (line.startsWith('event:')) event = line.slice(6).trim()
          else if (line.startsWith('data:')) data += line.slice(5).trim()
        }
        onFrame(event, data)
      }
    }
  } finally {
    reader.releaseLock()
  }
}

/**
 * Live wake-up: `/groups/{id}/events` is an SSE stream on which the server
 * sends a minimal `event: op` frame (`{"seq": N}`) whenever new ops land for
 * the group. The frame carries only the wake-up, never the data: the caller
 * re-syncs to get the actual ops.
 *
 * Resolves when the stream ends (server close, proxy idle timeout, network
 * drop); the caller is expected to reconnect with backoff. Rejects on non-2xx
 * (e.g. 401/404 as a SyncError). Aborting the signal ends the stream cleanly.
 */
export async function openEventStream(groupId: string, onOp: () => void, signal: AbortSignal): Promise<void> {
  const res = await openSse(`${API_BASE}/groups/${encodeURIComponent(groupId)}/events`, signal)
  try {
    await readSseFrames(res.body!, (event, data) => {
      // Only a clean `op` wake-up matters; anything else is covered by the
      // re-sync itself + the polling fallback.
      if (event === 'op' && data) onOp()
    })
  } catch (e) {
    // Aborting ends the stream cleanly; anything else is a real error.
    if (signal.aborted) return
    throw e
  }
}

/**
 * One live wake-up stream for ALL of a group list (Rust endpoint
 * `/groups/events?groups=a,b,c`): a user in G groups holds 1 connection
 * instead of G. Frame: `event: op` + `data: {"group":"<id>","seq":N}` — the
 * wake-up names its group; the caller re-syncs to get the actual ops.
 *
 * The Python backend has no such endpoint (404); `useSync` falls back to one
 * stream per group in that case. Same abort/reconnect contract as
 * `openEventStream`.
 */
export async function openGroupEventStreams(
  groupIds: string[],
  onOp: (groupId: string) => void,
  signal: AbortSignal,
): Promise<void> {
  const qs = groupIds.map((g) => encodeURIComponent(g)).join(',')
  const res = await openSse(`${API_BASE}/groups/events?groups=${qs}`, signal)
  try {
    await readSseFrames(res.body!, (event, data) => {
      if (event !== 'op' || !data) return
      try {
        const frame = JSON.parse(data) as { group?: string }
        if (frame.group) onOp(frame.group)
      } catch {
        /* malformed frame (proxy interference): skip, re-sync covers it */
      }
    })
  } catch (e) {
    if (signal.aborted) return
    throw e
  }
}

// ---- Web Push ----

export function getVapidPublicKey(): Promise<{ publicKey: string }> {
  // 503 (SyncError) when the server has no VAPID key configured.
  return request('/push/vapid-public-key')
}

export interface PushSubscriptionBody {
  endpoint: string
  keys: { p256dh: string; auth: string }
  deviceId: string
  groupIds: string[]
}

export function subscribePush(body: PushSubscriptionBody): Promise<{ ok: boolean }> {
  return request('/push/subscribe', { method: 'POST', body: JSON.stringify(body) })
}

export function unsubscribePush(endpoint: string): Promise<{ ok: boolean }> {
  return request('/push/unsubscribe', { method: 'POST', body: JSON.stringify({ endpoint }) })
}
