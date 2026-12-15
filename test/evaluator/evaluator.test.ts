import 'fake-indexeddb/auto'
import { describe, test, expect, beforeEach } from 'vitest'
import type { NostrEvent } from 'nostr-tools/pure'
import { createCharterEvaluator } from '../../src/evaluator/evaluator.js'
import { generateKeypair, makeClauseEvent, baseSchedulePayload } from './fixtures.js'

class FakeWebSocket {
  static instances: FakeWebSocket[] = []
  static byUrl: Record<string, FakeWebSocket> = {}
  readonly url: string
  private listeners: Record<string, Array<(evt: unknown) => void>> = {}
  sent: string[] = []
  closed = false

  constructor(url: string) {
    this.url = url
    FakeWebSocket.instances.push(this)
    FakeWebSocket.byUrl[url] = this
  }

  static reset(): void {
    FakeWebSocket.instances = []
    FakeWebSocket.byUrl = {}
  }

  addEventListener(name: string, cb: (evt: unknown) => void): void {
    if (!this.listeners[name]) this.listeners[name] = []
    this.listeners[name].push(cb)
  }

  send(payload: string): void {
    this.sent.push(payload)
  }

  close(): void {
    this.closed = true
    this.fire('close', {})
  }

  fire(name: string, evt: unknown): void {
    for (const cb of this.listeners[name] ?? []) cb(evt)
  }

  fireOpen(): void {
    this.fire('open', {})
  }

  deliverEvent(subId: string, event: NostrEvent): void {
    this.fire('message', { data: JSON.stringify(['EVENT', subId, event]) })
  }

  deliverEose(subId: string): void {
    this.fire('message', { data: JSON.stringify(['EOSE', subId]) })
  }
}

const factory = (url: string) => new FakeWebSocket(url) as unknown as WebSocket

function parseReq(payload: string): { subId: string } {
  const arr = JSON.parse(payload) as unknown[]
  return { subId: arr[1] as string }
}

let dbCounter = 0
beforeEach(() => {
  dbCounter++
  FakeWebSocket.reset()
})
function uniqueDbName(): string {
  return `charter_evaluator_test_${dbCounter}`
}

describe('createCharterEvaluator — pre-init', () => {
  test('check() before init returns no_pairing (allow)', () => {
    const app = generateKeypair()
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
    })
    const subject = generateKeypair().pubkey
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_pairing' })
  })

  test('check() with malformed pubkey returns no_pairing', () => {
    const app = generateKeypair()
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
    })
    expect(ev.check('not-hex')).toEqual({ allow: true, reason: 'no_pairing' })
  })
})

describe('createCharterEvaluator.init', () => {
  test('returns no-pairing flags when session is missing required fields', async () => {
    const app = generateKeypair()
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
    })
    const result = await ev.init({
      charterAuthors: [],
      charterRelays: [],
      depCanonicalPubkey: null,
      subjectPubkey: '',
    })
    expect(result).toEqual({ relayConnected: false, hasInitialClause: false })
    expect(FakeWebSocket.instances).toHaveLength(0)
  })

  test('opens connections to every charter relay in parallel', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
      coldStartTimeoutMs: 100,
    })

    const promise = ev.init({
      charterAuthors: [parent.pubkey],
      charterRelays: ['wss://a', 'wss://b'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })

    await Promise.resolve()
    expect(FakeWebSocket.byUrl['wss://a']).toBeDefined()
    expect(FakeWebSocket.byUrl['wss://b']).toBeDefined()

    FakeWebSocket.byUrl['wss://a']!.fireOpen()
    FakeWebSocket.byUrl['wss://b']!.fireOpen()
    // No events delivered; timeout will resolve init.
    const result = await promise
    expect(result.relayConnected).toBe(true)
  })
})

describe('createCharterEvaluator.check — with delivered clauses', () => {
  test('delivered always-allow clause grants check()', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
      coldStartTimeoutMs: 1000,
    })

    const clauseEvent = makeClauseEvent({
      parent,
      appPubkey: app.pubkey,
      subjectPubkey: subject,
      payload: baseSchedulePayload({ windows: [] }),
    })

    const initP = ev.init({
      charterAuthors: [parent.pubkey],
      charterRelays: ['wss://a'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })

    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    const { subId } = parseReq(ws.sent[0]!)
    ws.deliverEvent(subId, clauseEvent)
    ws.deliverEose(subId)

    await initP
    const result = ev.check(subject)
    expect(result.allow).toBe(true)
    expect(result.reason).toBe('always_allow')
  })

  test('delivered revoked clause denies check()', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
      coldStartTimeoutMs: 1000,
    })

    const clauseEvent = makeClauseEvent({
      parent,
      appPubkey: app.pubkey,
      subjectPubkey: subject,
      payload: baseSchedulePayload({ revoked: true }),
    })

    const initP = ev.init({
      charterAuthors: [parent.pubkey],
      charterRelays: ['wss://a'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })

    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    const { subId } = parseReq(ws.sent[0]!)
    ws.deliverEvent(subId, clauseEvent)
    ws.deliverEose(subId)

    await initP
    const result = ev.check(subject)
    expect(result.allow).toBe(false)
    expect(result.reason).toBe('clause_revoked')
  })

  test('clause from non-authorized author is dropped', async () => {
    const app = generateKeypair()
    const authorisedParent = generateKeypair()
    const rogueParent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
      coldStartTimeoutMs: 1000,
    })

    // Rogue author tries to deny.
    const rogueClause = makeClauseEvent({
      parent: rogueParent,
      appPubkey: app.pubkey,
      subjectPubkey: subject,
      payload: baseSchedulePayload({ revoked: true }),
    })

    const initP = ev.init({
      charterAuthors: [authorisedParent.pubkey],
      charterRelays: ['wss://a'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })

    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    const { subId } = parseReq(ws.sent[0]!)
    ws.deliverEvent(subId, rogueClause)
    ws.deliverEose(subId)

    await initP
    // No clause from the authorised parent → no_clause (allow).
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_clause' })
  })

  test('relay TCP failure (zero connects) gives relay_unavailable on check', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const throwingFactory = () => { throw new Error('relay unreachable') }

    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: throwingFactory,
      coldStartTimeoutMs: 50,
    })

    await ev.init({
      charterAuthors: [parent.pubkey],
      charterRelays: ['wss://broken'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })

    expect(ev.check(subject)).toEqual({ allow: false, reason: 'relay_unavailable' })
  })

  test('TCP-connected but no EOSE or clause within timeout → relay_unavailable (deny)', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
      coldStartTimeoutMs: 50,
    })

    const initP = ev.init({
      charterAuthors: [parent.pubkey],
      charterRelays: ['wss://a'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })

    await Promise.resolve()
    FakeWebSocket.byUrl['wss://a']!.fireOpen()
    // No events delivered before timeout.

    await initP
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'relay_unavailable' })
    await ev.shutdown()
  })

  test('init waits for EOSE; an empty answer then gives no_clause (allow)', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app, dbName: uniqueDbName(), webSocketFactory: factory, coldStartTimeoutMs: 5000,
    })
    let done = false
    const initP = ev.init({
      charterAuthors: [parent.pubkey], charterRelays: ['wss://a'],
      depCanonicalPubkey: null, subjectPubkey: subject,
    }).then((r) => { done = true; return r })

    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    await new Promise((r) => setTimeout(r, 30))
    expect(done).toBe(false)

    const { subId } = parseReq(ws.sent[0]!)
    ws.deliverEose(subId)
    const result = await initP
    expect(result.relayConnected).toBe(true)
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_clause' })
    await ev.shutdown()
  })

  test('clause delivered before EOSE is enforced when init resolves', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app, dbName: uniqueDbName(), webSocketFactory: factory, coldStartTimeoutMs: 5000,
    })
    const initP = ev.init({
      charterAuthors: [parent.pubkey], charterRelays: ['wss://a'],
      depCanonicalPubkey: null, subjectPubkey: subject,
    })
    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    const { subId } = parseReq(ws.sent[0]!)
    ws.deliverEvent(subId, makeClauseEvent({
      parent, appPubkey: app.pubkey, subjectPubkey: subject,
      payload: baseSchedulePayload({ revoked: true }),
    }))
    ws.deliverEose(subId)
    await initP
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'clause_revoked' })
    await ev.shutdown()
  })
})

describe('createCharterEvaluator reconnect', () => {
  test('reconnects after a close, resubscribes and picks up a tightened clause', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app, dbName: uniqueDbName(), webSocketFactory: factory,
      coldStartTimeoutMs: 5000, reconnectBaseMs: 10, reconnectMaxMs: 40,
    })
    const initP = ev.init({
      charterAuthors: [parent.pubkey], charterRelays: ['wss://a'],
      depCanonicalPubkey: null, subjectPubkey: subject,
    })
    await Promise.resolve()
    const ws1 = FakeWebSocket.byUrl['wss://a']!
    ws1.fireOpen()
    ws1.deliverEose(parseReq(ws1.sent[0]!).subId)
    expect((await initP).relayConnected).toBe(true)
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_clause' })

    ws1.fire('close', {})
    await new Promise((r) => setTimeout(r, 50))
    expect(FakeWebSocket.instances.length).toBe(2)
    const ws2 = FakeWebSocket.instances[1]!
    ws2.fireOpen()
    expect(ws2.sent.length).toBe(1)
    ws2.deliverEvent(parseReq(ws2.sent[0]!).subId, makeClauseEvent({
      parent, appPubkey: app.pubkey, subjectPubkey: subject,
      payload: baseSchedulePayload({ revoked: true }),
    }))
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'clause_revoked' })
    await ev.shutdown()
  })

  test('backoff is capped and shutdown cancels the pending reconnect', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app, dbName: uniqueDbName(), webSocketFactory: factory,
      coldStartTimeoutMs: 20, reconnectBaseMs: 5, reconnectMaxMs: 10,
    })
    await ev.init({
      charterAuthors: [parent.pubkey], charterRelays: ['wss://a'],
      depCanonicalPubkey: null, subjectPubkey: subject,
    })
    // Never opens: each attempt fails by closing.
    FakeWebSocket.instances[0]!.fire('close', {})
    await new Promise((r) => setTimeout(r, 25))
    FakeWebSocket.instances.at(-1)!.fire('close', {})
    await new Promise((r) => setTimeout(r, 25))
    FakeWebSocket.instances.at(-1)!.fire('close', {})
    expect(FakeWebSocket.instances.length).toBeGreaterThanOrEqual(3)

    await ev.shutdown()
    const count = FakeWebSocket.instances.length
    await new Promise((r) => setTimeout(r, 40))
    expect(FakeWebSocket.instances.length).toBe(count)
  })

  test('relayConnected reflects live sockets, not past connects', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app, dbName: uniqueDbName(), webSocketFactory: factory,
      coldStartTimeoutMs: 5000, reconnectBaseMs: 1000,
    })
    const initP = ev.init({
      charterAuthors: [parent.pubkey], charterRelays: ['wss://a'],
      depCanonicalPubkey: null, subjectPubkey: subject,
    })
    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    // Closes before EOSE: init settles, but no socket is live.
    ws.fire('close', {})
    expect((await initP).relayConnected).toBe(false)
    await ev.shutdown()
  })
})

describe('createCharterEvaluator cache seeding', () => {
  test('a cached clause does not replace a newer one already received', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const dbName = uniqueDbName()
    const session = {
      charterAuthors: [parent.pubkey], charterRelays: ['wss://a'],
      depCanonicalPubkey: null, subjectPubkey: subject,
    }
    const now = Math.floor(Date.now() / 1000)

    // First session caches an older, permissive clause.
    const ev1 = createCharterEvaluator({ appKeypair: app, dbName, webSocketFactory: factory, coldStartTimeoutMs: 5000 })
    const p1 = ev1.init(session)
    await Promise.resolve()
    const ws1 = FakeWebSocket.byUrl['wss://a']!
    ws1.fireOpen()
    const sub1 = parseReq(ws1.sent[0]!).subId
    ws1.deliverEvent(sub1, makeClauseEvent({
      parent, appPubkey: app.pubkey, subjectPubkey: subject,
      payload: baseSchedulePayload(), createdAt: now - 100,
    }))
    ws1.deliverEose(sub1)
    await p1
    await new Promise((r) => setTimeout(r, 50))
    await ev1.shutdown()
    FakeWebSocket.reset()

    // Second session: the newer (revoked) clause lands before the cache read finishes.
    const ev2 = createCharterEvaluator({ appKeypair: app, dbName, webSocketFactory: factory, coldStartTimeoutMs: 5000 })
    const p2 = ev2.init(session)
    await Promise.resolve()
    const ws2 = FakeWebSocket.byUrl['wss://a']!
    ws2.fireOpen()
    const sub2 = parseReq(ws2.sent[0]!).subId
    ws2.deliverEvent(sub2, makeClauseEvent({
      parent, appPubkey: app.pubkey, subjectPubkey: subject,
      payload: baseSchedulePayload({ revoked: true }), createdAt: now,
    }))
    ws2.deliverEose(sub2)
    await p2
    expect(ev2.check(subject)).toEqual({ allow: false, reason: 'clause_revoked' })
    await ev2.shutdown()
  })
})

describe('createCharterEvaluator.shutdown', () => {
  test('closes open WebSockets and resets check() to no_pairing', async () => {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app,
      dbName: uniqueDbName(),
      webSocketFactory: factory,
      coldStartTimeoutMs: 1000,
    })

    const initP = ev.init({
      charterAuthors: [parent.pubkey],
      charterRelays: ['wss://a'],
      depCanonicalPubkey: null,
      subjectPubkey: subject,
    })
    await Promise.resolve()
    const ws = FakeWebSocket.byUrl['wss://a']!
    ws.fireOpen()
    const { subId } = parseReq(ws.sent[0]!)
    ws.deliverEose(subId)
    await initP

    await ev.shutdown()
    expect(ws.closed).toBe(true)
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_pairing' })
  })
})

describe('createCharterEvaluator init generations', () => {
  const SUPERSEDED = { relayConnected: false, hasInitialClause: false }
  function mk(coldStartTimeoutMs = 5000) {
    const app = generateKeypair()
    const parent = generateKeypair()
    const subject = generateKeypair().pubkey
    const ev = createCharterEvaluator({
      appKeypair: app, dbName: uniqueDbName(), webSocketFactory: factory, coldStartTimeoutMs,
    })
    const session = (url: string) => ({
      charterAuthors: [parent.pubkey], charterRelays: [url],
      depCanonicalPubkey: null, subjectPubkey: subject,
    })
    return { app, parent, subject, ev, session }
  }

  test('init(A) then init(B): A answering does not satisfy B, A resolves superseded', async () => {
    const { subject, ev, session } = mk()
    const pA = ev.init(session('wss://a'))
    await Promise.resolve()
    const wsA = FakeWebSocket.byUrl['wss://a']!
    const pB = ev.init(session('wss://b'))
    // A is retired promptly, without waiting for its relay.
    expect(await pA).toEqual(SUPERSEDED)
    await Promise.resolve()
    const wsB = FakeWebSocket.byUrl['wss://b']!

    // A's late traffic is ignored.
    wsA.fireOpen()
    wsA.deliverEose('whatever')
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'relay_unavailable' })

    let done = false
    void pB.then(() => { done = true })
    wsB.fireOpen()
    await new Promise((r) => setTimeout(r, 20))
    expect(done).toBe(false)
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'relay_unavailable' })

    wsB.deliverEose(parseReq(wsB.sent[0]!).subId)
    const r = await pB
    expect(r.relayConnected).toBe(true)
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_clause' })
    await ev.shutdown()
  })

  test('B keeps its own deadline when A is superseded', async () => {
    const { subject, ev, session } = mk(60)
    const pA = ev.init(session('wss://a'))
    await Promise.resolve()
    const pB = ev.init(session('wss://b'))
    await Promise.resolve()
    FakeWebSocket.byUrl['wss://b']!.fireOpen()
    await pA
    // B never gets EOSE; its deadline still fires and it reports unavailable.
    const r = await pB
    expect(r.relayConnected).toBe(true)
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'relay_unavailable' })
    await ev.shutdown()
  })

  test('shutdown() during init resolves it superseded and leaves it uninitialised', async () => {
    const { subject, ev, session } = mk()
    const p = ev.init(session('wss://a'))
    await Promise.resolve()
    FakeWebSocket.byUrl['wss://a']!.fireOpen()
    await ev.shutdown()
    expect(await p).toEqual(SUPERSEDED)
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_pairing' })
  })

  test('shutdown() then init() un-awaited: only the new session counts', async () => {
    const { subject, ev, session } = mk()
    const pA = ev.init(session('wss://a'))
    await Promise.resolve()
    const wsA = FakeWebSocket.byUrl['wss://a']!
    wsA.fireOpen()
    const subA = parseReq(wsA.sent[0]!).subId
    void ev.shutdown()
    const pB = ev.init(session('wss://b'))
    await Promise.resolve()
    expect(await pA).toEqual(SUPERSEDED)
    wsA.deliverEose(subA)
    expect(ev.check(subject)).toEqual({ allow: false, reason: 'relay_unavailable' })

    const wsB = FakeWebSocket.byUrl['wss://b']!
    wsB.fireOpen()
    wsB.deliverEose(parseReq(wsB.sent[0]!).subId)
    expect((await pB).relayConnected).toBe(true)
    expect(ev.check(subject)).toEqual({ allow: true, reason: 'no_clause' })
    await ev.shutdown()
  })

  test('a late cache read from a retired session does not seed the new one', async () => {
    const { app, parent, subject, ev, session } = mk()
    const dbName = uniqueDbName()
    // Seed the cache with a revoked clause via a first evaluator.
    const seeder = createCharterEvaluator({ appKeypair: app, dbName, webSocketFactory: factory, coldStartTimeoutMs: 5000 })
    const p0 = seeder.init(session('wss://seed'))
    await Promise.resolve()
    const ws0 = FakeWebSocket.byUrl['wss://seed']!
    ws0.fireOpen()
    const sub0 = parseReq(ws0.sent[0]!).subId
    ws0.deliverEvent(sub0, makeClauseEvent({
      parent, appPubkey: app.pubkey, subjectPubkey: subject,
      payload: baseSchedulePayload({ revoked: true }),
    }))
    ws0.deliverEose(sub0)
    await p0
    await new Promise((r) => setTimeout(r, 50))
    await seeder.shutdown()

    // Same db: init, retire immediately (cache read still in flight), re-init
    // with a subject that has no cached clause.
    const ev2 = createCharterEvaluator({ appKeypair: app, dbName, webSocketFactory: factory, coldStartTimeoutMs: 5000 })
    const pA = ev2.init(session('wss://a'))
    const other = generateKeypair().pubkey
    const pB = ev2.init({ ...session('wss://b'), subjectPubkey: other })
    await pA
    await Promise.resolve()
    const wsB = FakeWebSocket.byUrl['wss://b']!
    wsB.fireOpen()
    wsB.deliverEose(parseReq(wsB.sent[0]!).subId)
    await pB
    await new Promise((r) => setTimeout(r, 50))
    // Subject-A's revoked clause must not leak into session B.
    expect(ev2.check(other)).toEqual({ allow: true, reason: 'no_clause' })
    expect(ev2.check(subject).allow).toBe(true)
    await ev2.shutdown()
    void ev
  })
})
