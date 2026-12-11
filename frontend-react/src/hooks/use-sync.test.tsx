// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { useSync } from './use-sync'

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

// The SSE calls park forever; we observe the signals instead of the frames.
const streamSignals: AbortSignal[] = []
const perGroupSignals: AbortSignal[] = []
let syncCount = 0
let multiCalls = 0
// 'park' keeps the stream open; 'reject401' makes it fail with an auth error.
let multiMode: 'park' | 'reject401' = 'park'

vi.mock('@/sync/client', () => {
  // Declared inside the factory: vi.mock hoists above the test-file body.
  class SyncError extends Error {
    status: number
    constructor(message: string, status: number) {
      super(message)
      this.status = status
    }
  }
  return {
  openGroupEventStreams: (_ids: string[], _onOp: () => void, signal: AbortSignal) => {
    multiCalls++
    if (multiMode === 'reject401') return Promise.reject(new SyncError('HTTP 401', 401))
    streamSignals.push(signal)
    return new Promise<void>(() => {}) // open until aborted
  },
  openEventStream: (_gid: string, _onOp: () => void, signal: AbortSignal) => {
    perGroupSignals.push(signal)
    return new Promise<void>(() => {})
  },
  SyncError,
  }
})
vi.mock('@/db/dexie', () => ({
  db: { syncState: { toArray: async () => [{ groupId: 'g1' }] } },
}))
vi.mock('@/sync/engine', () => ({
  countUnsyncedShared: async () => 0,
  syncAllGroups: async () => {
    syncCount++
    return { authError: false }
  },
}))
vi.mock('@/lib/auth', () => ({ promptForApiKey: vi.fn() }))

let visibility = 'visible'
function setVisibility(v: 'visible' | 'hidden') {
  visibility = v
  document.dispatchEvent(new Event('visibilitychange'))
}

function Harness() {
  useSync()
  return null
}

let root: Root
beforeEach(() => {
  streamSignals.length = 0
  perGroupSignals.length = 0
  syncCount = 0
  multiCalls = 0
  multiMode = 'park'
  visibility = 'visible'
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    get: () => visibility,
  })
  const container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
})

afterEach(() => {
  act(() => root.unmount())
})

async function flush() {
  await act(async () => {
    await Promise.resolve()
    await new Promise((r) => setTimeout(r, 0))
  })
}

describe('useSync streams and tab visibility', () => {
  it('opens one multi stream for the user groups on mount', async () => {
    act(() => root.render(<Harness />))
    await flush()
    expect(streamSignals).toHaveLength(1)
    expect(streamSignals[0].aborted).toBe(false)
  })

  it('releases the stream when hidden and re-opens it (with a sync) when visible again', async () => {
    act(() => root.render(<Harness />))
    await flush()
    expect(streamSignals).toHaveLength(1)

    act(() => setVisibility('hidden'))
    expect(streamSignals[0].aborted).toBe(true)

    act(() => setVisibility('visible'))
    await flush()
    await vi.waitFor(() => expect(streamSignals).toHaveLength(2))
    expect(streamSignals[1].aborted).toBe(false)
    // the catch-up sync ran on re-visibility (1 mount + 1 visible)
    expect(syncCount).toBe(2)
  })

  it('stops retrying the multi stream on 401 instead of storming the server', async () => {
    multiMode = 'reject401'
    act(() => root.render(<Harness />))
    await flush()
    expect(multiCalls).toBe(1)
    // Without the guard the loop would retry after its 1s backoff.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 1_300))
    })
    expect(multiCalls).toBe(1)
  })

  it('does not re-open a stream while the tab stays hidden', async () => {
    act(() => root.render(<Harness />))
    await flush()

    act(() => setVisibility('hidden'))
    act(() => setVisibility('hidden')) // duplicate event: idempotent
    await flush()
    expect(streamSignals).toHaveLength(1)
  })
})
