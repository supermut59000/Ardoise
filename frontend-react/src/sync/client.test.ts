import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest'
import { getGroupTokenFromPath, getStats, openEventStream, SyncError } from './client'
import { clearAllGroupTokens, setGroupToken } from '@/lib/groupToken'

vi.mock('@/lib/groupToken', () => {
  const store = new Map<string, string>()
  return {
    getGroupToken: (id: string) => store.get(id) ?? null,
    setGroupToken: (id: string, t: string) => {
      store.set(id, t)
    },
    clearGroupToken: (id: string) => {
      store.delete(id)
    },
    clearAllGroupTokens: () => store.clear(),
  }
})

/** Build a fake SSE response whose body streams the given chunks then closes. */
function sseResponse(chunks: string[], status = 200): Response {
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const c of chunks) controller.enqueue(new TextEncoder().encode(c))
      controller.close()
    },
  })
  return new Response(stream, {
    status,
    headers: { 'Content-Type': 'text/event-stream; charset=utf-8' },
  })
}

afterEach(() => {
  vi.restoreAllMocks()
  clearAllGroupTokens()
})

describe('getGroupTokenFromPath', () => {
  it('resolves tokens for per-group and multi-group SSE paths (with API prefix)', () => {
    setGroupToken('a1', 'sk_g_a')
    setGroupToken('b2', 'sk_g_b')
    expect(getGroupTokenFromPath('/api/v1/groups/a1/sync')).toBe('sk_g_a')
    expect(getGroupTokenFromPath('/api/v1/groups/a1/events')).toBe('sk_g_a')
    // Multi-group stream: any requested group's token (first stored wins).
    expect(getGroupTokenFromPath('/api/v1/groups/events?groups=a1,b2')).toBe('sk_g_a')
    expect(getGroupTokenFromPath('/api/v1/groups/events?groups=b2,a1')).toBe('sk_g_b')
    expect(getGroupTokenFromPath('/groups/events?groups=a1,b2')).toBe('sk_g_a')
    // No token stored (dev mode) or non-group path: null, no header sent.
    expect(getGroupTokenFromPath('/api/v1/groups/events?groups=zz')).toBeNull()
    expect(getGroupTokenFromPath('/api/v1/system/status')).toBeNull()
  })
})

describe('openEventStream', () => {
  it('fires onOp for each op frame, ignores comments/keepalives, resolves on close', async () => {
    const onOp = vi.fn()
    globalThis.fetch = vi.fn(async () =>
      sseResponse([
        ': connected\n\n',
        'event: op\ndata: {"seq":1}\n\n',
        ': keepalive\n\n',
        'event: op\ndata: {"seq":', // frame split across chunks, like the wire
        '2}\n\n',
        'event: op\ndata: {"seq":3}\n\n',
      ]),
    ) as typeof fetch

    await openEventStream('g1', onOp, new AbortController().signal)

    expect(onOp).toHaveBeenCalledTimes(3)
    const [url, init] = vi.mocked(fetch).mock.calls[0]
    expect(String(url)).toContain('/groups/g1/events')
    const headers = (init?.headers ?? {}) as Record<string, string>
    expect(headers['Accept']).toBe('text/event-stream')
  })

  it('rejects with SyncError on a non-2xx response', async () => {
    globalThis.fetch = vi.fn(async () => sseResponse([], 401)) as typeof fetch
    await expect(openEventStream('g1', () => {}, new AbortController().signal)).rejects.toMatchObject({
      status: 401,
      name: 'SyncError',
    })
  })

  it('sends X-Group-Token when a token is stored (zero-trust SSE gate)', async () => {
    // A gated server 403s a tokenless SSE stream: without the header this
    // call rejects, so the stream below only opens if the header was sent.
    setGroupToken('g1', 'sk_g_g1')
    globalThis.fetch = vi.fn(async (_input, init) => {
      const headers = (init?.headers ?? {}) as Record<string, string>
      const tok = Object.entries(headers).find(([k]) => k.toLowerCase() === 'x-group-token')?.[1]
      return tok === 'sk_g_g1' ? sseResponse([': connected\n\n']) : sseResponse([], 403)
    }) as typeof fetch

    await openEventStream('g1', () => {}, new AbortController().signal)
    const headers = (vi.mocked(fetch).mock.calls[0][1]?.headers ?? {}) as Record<string, string>
    expect(headers['X-Group-Token']).toBe('sk_g_g1')
  })

  it('resolves cleanly when aborted mid-stream, after delivering earlier wakes', async () => {
    const ac = new AbortController()
    // One wake arrives, then the stream idles. Aborting must error the body
    // (like a real fetch signal) and end the reader cleanly.
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode('event: op\ndata: {"seq":1}\n\n'))
        ac.signal.addEventListener('abort', () => {
          controller.error(new DOMException('Aborted', 'AbortError'))
        })
      },
    })
    globalThis.fetch = vi.fn(async () =>
      new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } }),
    ) as typeof fetch

    const onOp = vi.fn()
    const p = openEventStream('g1', onOp, ac.signal)
    await vi.waitFor(() => expect(onOp).toHaveBeenCalledTimes(1))
    ac.abort()
    await expect(p).resolves.toBeUndefined()
    expect(onOp).toHaveBeenCalledTimes(1)
  })
})

describe('SyncError', () => {
  it('carries the HTTP status', () => {
    expect(new SyncError('nope', 404).status).toBe(404)
  })
})

// Native bridge: on the Android app the JSON endpoints go through the
// Capacitor HTTP bridge (no WebView CORS / mixed-content). Default stays
// native=false so the fetch-based tests above are untouched.
const nativeMock = vi.hoisted(() => ({
  isNative: false,
  calls: [] as Array<Record<string, unknown>>,
  response: { data: null, status: 200, headers: {}, url: '' } as Record<string, unknown>,
}))
vi.mock('@capacitor/core', () => ({
  Capacitor: { isNativePlatform: () => nativeMock.isNative },
  CapacitorHttp: {
    request: vi.fn(async (opts: Record<string, unknown>) => {
      nativeMock.calls.push(opts)
      return nativeMock.response
    }),
  },
}))

describe('native bridge (CapacitorHttp)', () => {
  beforeEach(() => {
    nativeMock.isNative = false
    nativeMock.calls.length = 0
  })

  it('uses the bridge on native and returns the parsed data', async () => {
    nativeMock.isNative = true
    nativeMock.response = {
      data: {
        month: '2026-11', monthly_users: 3, users_goal: 100,
        monthly_donations: 1.5, donations_goal: 50, donations_month: '2026-11',
        currency: 'EUR',
      },
      status: 200,
      headers: {},
      url: '',
    }
    const s = await getStats()
    expect(s?.monthly_users).toBe(3)
    expect(nativeMock.calls).toHaveLength(1)
    expect(String(nativeMock.calls[0].url)).toContain('/system/stats')
    expect(nativeMock.calls[0].method).toBe('GET')
  })

  it('rethrows 401 through the bridge so the caller opens the key dialog', async () => {
    nativeMock.isNative = true
    nativeMock.response = { data: { detail: 'x' }, status: 401, headers: {}, url: '' }
    await expect(getStats()).rejects.toMatchObject({ status: 401 })
  })
})
