import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest'
import { ArdoiseDB } from '@/db/dexie'
import { foldOps } from './fold'
import { addExpense, addMember, addSettlement, createGroup, deleteGroup } from './ops'
import { activeSettlements } from './fold'
import { PUSH_BATCH, countUnsyncedFor, countUnsyncedShared, joinGroup, leaveGroup, shareGroup, syncAllGroups, syncGroup } from './engine'
import { clearGroupToken, getGroupToken } from '@/lib/groupToken'
import type { WireOp } from './client'

// Node's global localStorage is a stub without setItem in this test env, so
// stand in a Map for the token store (production runs in real browsers).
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

/**
 * In-memory stand-in for the FastAPI backend, shared by all "devices" in a test.
 * Mirrors the real endpoints: register (idempotent), resolve, push (dedup +
 * seq), pull (seq > since). `offline` makes every request throw like a dropped
 * network.
 */
function installMockServer() {
  const groups = new Map<string, { shareCode: string }>()
  const codes = new Map<string, string>() // shareCode -> groupId
  const tokens = new Map<string, string>() // groupId -> group token (stable, like the server)
  const ops: (WireOp & { seq: number })[] = []
  let seq = 0
  let generationNumber = 1
  const server = {
    offline: false,
    authFail: false,
    /** Groups that enforce the x-group-token header (zero-trust mode). */
    gatedGroups: new Set<string>(),
    ops,
    groups, // live reference so tests can assert what is (not) registered
    requests: 0,
    pushCalls: 0,
    /** Total server data loss: DB volume wiped / recreated from scratch. */
    wipe() {
      groups.clear()
      codes.clear()
      tokens.clear()
      ops.length = 0
      seq = 0
      generationNumber++
    },
    /** Restore from an older backup: everything after `toSeq` is lost and the
     *  autoincrement counter rewinds with it. Groups/codes survive. */
    restore(toSeq: number) {
      for (let i = ops.length - 1; i >= 0; i--) {
        if (ops[i].seq > toSeq) ops.splice(i, 1)
      }
      seq = toSeq
    },
  }

  function json(data: unknown, status = 200) {
    return { ok: status < 400, status, json: async () => data } as Response
  }

  globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    server.requests++
    if (server.offline) throw new TypeError('Failed to fetch')
    if (server.authFail) return json({ detail: 'unauthorized' }, 401)

    const url = new URL(String(input), 'http://test')
    const path = url.pathname
    const method = init?.method ?? 'GET'
    const body = init?.body ? JSON.parse(String(init.body)) : undefined

    let m: RegExpMatchArray | null

    if (path === '/api/v1/groups/register' && method === 'POST') {
      const gid = body.groupId
      if (!groups.has(gid)) {
        const shareCode = `CODE${groups.size + 1}`
        groups.set(gid, { shareCode })
        codes.set(shareCode, gid)
        tokens.set(gid, `sk_g_${gid}`)
      }
      return json({
        groupId: gid,
        shareCode: groups.get(gid)!.shareCode,
        serverGeneration: `gen-${generationNumber}`,
        groupToken: tokens.get(gid),
      })
    }

    if ((m = path.match(/^\/api\/v1\/groups\/resolve\/(.+)$/)) && method === 'GET') {
      const gid = codes.get(m[1])
      if (!gid) return json({ detail: 'not found' }, 404)
      return json({
        groupId: gid,
        shareCode: m[1],
        serverGeneration: `gen-${generationNumber}`,
        groupToken: tokens.get(gid),
      })
    }

    if ((m = path.match(/^\/api\/v1\/groups\/([^/]+)\/sync$/)) && method === 'POST') {
      // Push + pull in one round trip, like the real endpoint. The old
      // separate POST/GET /ops routes are intentionally gone: a regression to
      // the push-then-pull client would 404 here and fail loudly.
      const gid = m[1]
      if (!groups.has(gid)) return json({ detail: 'not registered' }, 404)
      if (server.gatedGroups.has(gid)) {
        // HTTP headers are case-insensitive; the mock fetch passes a plain object.
        const h = init?.headers as Record<string, string> | undefined
        const tok = h ? Object.entries(h).find(([k]) => k.toLowerCase() === 'x-group-token')?.[1] : undefined
        if (tok !== tokens.get(gid)) return json({ detail: 'Jeton de groupe invalide' }, 403)
      }
      if (Number(body.since) < 0) return json({ detail: 'since must be >= 0' }, 422)
      server.pushCalls++
      let accepted = 0
      for (const o of body.ops as WireOp[]) {
        if (ops.some((e) => e.opId === o.opId)) continue
        ops.push({ ...o, seq: ++seq })
        accepted++
      }
      const since = Number(body.since)
      const rows = ops
        .filter((o) => o.groupId === gid && o.seq > since)
        .sort((a, b) => a.seq - b.seq)
      // Like the real server: an empty pull returns the group's REAL max seq
      // (not `since` echoed), so a client ahead of the server detects a rewind.
      const groupMax = ops.filter((o) => o.groupId === gid).reduce((mx, o) => Math.max(mx, o.seq), 0)
      const cursor = rows.length ? rows[rows.length - 1].seq : groupMax
      // strip seq from the wire payload, like the real server
      return json({
        accepted,
        ops: rows.map(({ seq: _seq, ...w }) => w),
        cursor,
        serverGeneration: `gen-${generationNumber}`,
      })
    }

    return json({ detail: 'unhandled' }, 404)
  }) as typeof fetch

  return server
}

let server: ReturnType<typeof installMockServer>
let n = 0
const freshDb = async () => {
  const d = new ArdoiseDB(`engine-${n++}`)
  await d.open()
  return d
}

beforeEach(() => {
  server = installMockServer()
})
afterEach(() => {
  vi.restoreAllMocks()
})

async function seedGroup(dbx: ArdoiseDB) {
  const g = await createGroup({ name: 'Trip' }, dbx)
  const a = await addMember(g, 'Alice', dbx)
  const b = await addMember(g, 'Bob', dbx)
  await addExpense(
    g,
    { description: 'Hotel', amountCents: 10000, paidBy: a, spentAt: '2026-07-13', shares: [a, b].map((m) => ({ memberId: m, weight: 1 })) },
    dbx,
  )
  return g
}

describe('shareGroup', () => {
  it('registers, pushes all ops, and marks them synced', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)

    expect(code).toMatch(/^CODE/)
    // every local op is now marked synced
    const unsynced = (await db1.operations.toArray()).filter((o) => o.synced === 0)
    expect(unsynced).toHaveLength(0)
    // the server received them
    expect(server.ops.filter((o) => o.groupId === g).length).toBe(4)
  })
})

describe('two devices over the wire', () => {
  it('a second device joins by code and converges', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)

    const db2 = await freshDb()
    const joinedId = await joinGroup(code, db2)
    expect(joinedId).toBe(g)

    const s1 = foldOps(await db1.operations.toArray())
    const s2 = foldOps(await db2.operations.toArray())
    expect(s2).toEqual(s1)
  })

  it('edits round-trip both directions', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const db2 = await freshDb()
    await joinGroup(code, db2)

    // db2 adds an expense, pushes
    const members2 = Object.values(foldOps(await db2.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Diner', amountCents: 4000, paidBy: members2[0].id, spentAt: '2026-07-14', shares: members2.map((m) => ({ memberId: m.id, weight: 1 })) },
      db2,
    )
    await syncGroup(g, db2)

    // db1 pulls it
    await syncGroup(g, db1)

    const s1 = foldOps(await db1.operations.toArray())
    const s2 = foldOps(await db2.operations.toArray())
    expect(s1).toEqual(s2)
    expect(Object.values(s1.expenses).some((e) => e.description === 'Diner')).toBe(true)
  })
})

describe('settlements sync like any other op', () => {
  it('a settlement recorded on one device reaches the other', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const db2 = await freshDb()
    await joinGroup(code, db2)

    // db1 records that Bob paid Alice back; push it.
    const members = Object.values(foldOps(await db1.operations.toArray()).members)
    await addSettlement(
      g,
      { fromMemberId: members[1].id, toMemberId: members[0].id, amountCents: 2500, settledAt: '2026-07-14' },
      db1,
    )
    await syncGroup(g, db1)

    // db2 pulls and sees the settlement.
    await syncGroup(g, db2)
    const settlements2 = activeSettlements(foldOps(await db2.operations.toArray()), g)
    expect(settlements2).toHaveLength(1)
    expect(settlements2[0].amountCents).toBe(2500)
  })
})

describe('offline resilience', () => {
  it('keeps unsynced ops when offline and pushes them on reconnect', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1) // online: everything pushed

    // Go offline, add an expense locally.
    server.offline = true
    const members = Object.values(foldOps(await db1.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Cafe', amountCents: 300, paidBy: members[0].id, spentAt: '2026-07-15', shares: [{ memberId: members[0].id, weight: 1 }] },
      db1,
    )
    // syncAllGroups must not throw while offline; it reports the network failure.
    await expect(syncAllGroups(db1)).resolves.toEqual({ authError: false, networkError: true })
    expect((await db1.operations.toArray()).filter((o) => o.synced === 0)).toHaveLength(1)

    // Reconnect: the queued op gets pushed.
    server.offline = false
    await syncAllGroups(db1)
    expect((await db1.operations.toArray()).filter((o) => o.synced === 0)).toHaveLength(0)
    expect(server.ops.some((o) => o.payload.description === 'Cafe')).toBe(true)
  })

  it('local-only (never shared) groups are not synced', async () => {
    const db1 = await freshDb()
    await seedGroup(db1) // never shared
    await syncAllGroups(db1)
    expect(server.ops).toHaveLength(0)
  })
})

describe('sync status reporting', () => {
  it('reports authError when the server rejects the password, without throwing', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1)

    server.authFail = true
    // add an offline-from-the-server-view change, then sync
    const members = Object.values(foldOps(await db1.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Bar', amountCents: 900, paidBy: members[0].id, spentAt: '2026-07-14', shares: [{ memberId: members[0].id, weight: 1 }] },
      db1,
    )
    const summary = await syncAllGroups(db1)
    expect(summary.authError).toBe(true)
    expect(summary.networkError).toBe(false)
  })

  it('countUnsyncedShared reflects pending pushes and clears after sync', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    // Before sharing, nothing is "shared" so nothing counts as pending-to-server.
    expect(await countUnsyncedShared(db1)).toBe(0)

    await shareGroup(g, db1) // registers + pushes all seed ops
    expect(await countUnsyncedShared(db1)).toBe(0)

    // A new local change is pending until synced.
    const members = Object.values(foldOps(await db1.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Taxi', amountCents: 1500, paidBy: members[0].id, spentAt: '2026-07-14', shares: [{ memberId: members[0].id, weight: 1 }] },
      db1,
    )
    expect(await countUnsyncedShared(db1)).toBe(1)
    await syncGroup(g, db1)
    expect(await countUnsyncedShared(db1)).toBe(0)
  })
})

describe('self-healing after server data loss', () => {
  it('re-registers and re-pushes the full log after a total server wipe (404)', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1)
    expect(server.ops).toHaveLength(4)

    // Homelab disaster: DB volume recreated from scratch. Every call 404s.
    server.wipe()

    // One ordinary sync pass heals everything: no error surfaced, group
    // re-registered, full history re-pushed (the device IS the source of truth).
    const summary = await syncAllGroups(db1)
    expect(summary).toEqual({ authError: false, networkError: false })
    expect(server.ops.filter((o) => o.groupId === g)).toHaveLength(4)
    expect((await db1.operations.toArray()).filter((o) => o.synced === 0)).toHaveLength(0)

    // A friend can join again with the (new) share code and gets everything.
    const state = await db1.syncState.get(g)
    const db2 = await freshDb()
    await joinGroup(state!.shareCode, db2)
    expect(foldOps(await db2.operations.toArray())).toEqual(foldOps(await db1.operations.toArray()))
  })

  it('detects a wiped DB even when its new cursor overtakes the old cursor', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const db2 = await freshDb()
    await joinGroup(code, db2)

    // Only device 2 knows this expense; its old-server cursor becomes 5.
    const members2 = Object.values(foldOps(await db2.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Unique B', amountCents: 700, paidBy: members2[0].id, spentAt: '2026-07-14', shares: [{ memberId: members2[0].id, weight: 1 }] },
      db2,
    )
    await syncGroup(g, db2)

    // Device 1 has enough local-only changes that its reseed creates a new max
    // cursor above 5. Cursor comparison alone would make device 2 skip seq 1..5
    // and never re-upload its unique expense.
    for (let i = 0; i < 8; i++) {
      const members1 = Object.values(foldOps(await db1.operations.toArray()).members)
      await addExpense(
        g,
        { description: `A${i}`, amountCents: 100, paidBy: members1[0].id, spentAt: '2026-07-14', shares: [{ memberId: members1[0].id, weight: 1 }] },
        db1,
      )
    }
    server.wipe()
    await syncGroup(g, db1)
    expect(Math.max(...server.ops.map((o) => o.seq))).toBeGreaterThan(5)

    await syncGroup(g, db2)
    expect(server.ops.some((o) => o.payload.description === 'Unique B')).toBe(true)
  })

  it('detects a rewound server (restore from an older backup) and re-seeds the lost ops', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1) // seed ops land as seq 1..4
    const db2 = await freshDb()
    await joinGroup(code, db2) // db2 cursor = 4

    // db2 records an expense and pushes it (seq 5, db2 cursor = 5).
    const members2 = Object.values(foldOps(await db2.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Perdu', amountCents: 700, paidBy: members2[0].id, spentAt: '2026-07-14', shares: [{ memberId: members2[0].id, weight: 1 }] },
      db2,
    )
    await syncGroup(g, db2)
    expect(server.ops).toHaveLength(5)

    // The server is restored from the backup taken at seq 4: seq 5 is lost.
    server.restore(4)
    expect(server.ops).toHaveLength(4)

    // db2's next sync sees the cursor rewind, resets, and re-pushes the lost op.
    await syncGroup(g, db2)
    expect(server.ops.filter((o) => o.groupId === g)).toHaveLength(5)
    expect(server.ops.some((o) => o.payload.description === 'Perdu')).toBe(true)

    // db1 pulls and everyone converges again.
    await syncGroup(g, db1)
    expect(foldOps(await db1.operations.toArray())).toEqual(foldOps(await db2.operations.toArray()))
  })
})

describe('push batching', () => {
  it('splits a large first push into multiple requests, none oversized', async () => {
    const db1 = await freshDb()
    const g = await createGroup({ name: 'Gros historique' }, db1)
    const a = await addMember(g, 'Alice', db1)
    const extra = PUSH_BATCH + 5 // forces at least two batches
    for (let i = 0; i < extra; i++) {
      await addExpense(
        g,
        { description: `e${i}`, amountCents: 100, paidBy: a, spentAt: '2026-07-14', shares: [{ memberId: a, weight: 1 }] },
        db1,
      )
    }

    await shareGroup(g, db1)

    const total = extra + 2 // + group create + member create
    expect(server.ops.filter((o) => o.groupId === g)).toHaveLength(total)
    expect(server.pushCalls).toBeGreaterThan(1) // batched, not one giant body
    expect((await db1.operations.toArray()).filter((o) => o.synced === 0)).toHaveLength(0)
  })
})

describe('single round trip', () => {
  it('an idle sync is exactly one request', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const db2 = await freshDb()
    await joinGroup(code, db2)

    // Nothing unsynced on db2: the sync pass must be ONE /sync call.
    const before = server.requests
    await syncGroup(g, db2)
    expect(server.requests - before).toBe(1)
  })

  it('a change reaches the peer with one request per device', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const db2 = await freshDb()
    await joinGroup(code, db2)

    // db2 adds an expense: one /sync pushes it AND pulls (nothing new).
    const members2 = Object.values(foldOps(await db2.operations.toArray()).members)
    await addExpense(
      g,
      { description: 'Fast', amountCents: 100, paidBy: members2[0].id, spentAt: '2026-07-14', shares: [{ memberId: members2[0].id, weight: 1 }] },
      db2,
    )
    const before2 = server.requests
    await syncGroup(g, db2)
    expect(server.requests - before2).toBe(1)
    expect(server.ops.some((o) => o.payload.description === 'Fast')).toBe(true)

    // db1 picks it up with its own single request.
    const before1 = server.requests
    await syncGroup(g, db1)
    expect(server.requests - before1).toBe(1)
    const s1 = foldOps(await db1.operations.toArray())
    expect(Object.values(s1.expenses).some((e) => e.description === 'Fast')).toBe(true)
  })
})

describe('leaveGroup (this device only)', () => {
  it('drops the group locally, keeps other groups, and re-joining restores it', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const gLocal = await createGroup({ name: 'Perso' }, db1) // untouched bystander
    expect(await countUnsyncedFor(g, db1)).toBe(0)

    await leaveGroup(g, db1)

    expect(await db1.operations.where('groupId').equals(g).count()).toBe(0)
    expect(await db1.syncState.get(g)).toBeUndefined()
    expect(await db1.operations.where('groupId').equals(gLocal).count()).toBe(1)
    // the server kept everything: re-joining brings the full history back
    await joinGroup(code, db1)
    expect(await db1.operations.where('groupId').equals(g).count()).toBe(4)
  })
})

describe('deleting a shared group stops tracking it once the tombstone syncs', () => {
  it('keeps the syncState row until the delete op reaches the server, then drops it', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1)
    expect(await db1.syncState.get(g)).toBeDefined()

    await deleteGroup(g, db1)
    // While unsynced the row must survive, or the delete op would never be
    // pushed (syncAllGroups iterates syncState rows).
    expect(await db1.syncState.get(g)).toBeDefined()

    await syncGroup(g, db1)
    expect(await db1.syncState.get(g)).toBeUndefined()
  })

  it('does not re-register a deleted group after a later server wipe', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1)
    await deleteGroup(g, db1)
    await syncGroup(g, db1)
    expect(await db1.syncState.get(g)).toBeUndefined()

    // Homelab disaster: DB volume recreated. With no syncState row left, the
    // device has nothing to re-register: the dead group is not resurrected on
    // the server (and no new share code is minted for it).
    server.wipe()
    await syncAllGroups(db1)
    expect(server.groups.has(g)).toBe(false)
  })
})

describe('idempotent repeated sync', () => {
  it('syncing twice adds no duplicate ops and is stable', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    const code = await shareGroup(g, db1)
    const db2 = await freshDb()
    await joinGroup(code, db2)

    const before = (await db2.operations.toArray()).length
    await syncGroup(g, db2)
    await syncGroup(g, db2)
    const after = (await db2.operations.toArray()).length
    expect(after).toBe(before)
    // server op count also stable (no duplicate pushes)
    expect(server.ops.filter((o) => o.groupId === g).length).toBe(4)
  })
})

describe('group token (zero-trust)', () => {
  it('shareGroup stores the group token from the register response', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1)
    expect(getGroupToken(g)).toBe(`sk_g_${g}`)
  })

  it('recovers a missing token on 403 (first sync after the zero-trust update)', async () => {
    const db1 = await freshDb()
    const g = await seedGroup(db1)
    await shareGroup(g, db1)
    // The server now enforces the token, but this legacy device never stored it.
    server.gatedGroups.add(g)
    clearGroupToken(g)
    const res = await syncGroup(g, db1)
    expect(res).toEqual({ pushed: 0, pulled: 0 })
    expect(getGroupToken(g)).toBe(`sk_g_${g}`)
  })
})
