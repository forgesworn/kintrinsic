import { verifyEvent, type NostrEvent } from 'nostr-tools/pure'
import { nip44 } from 'nostr-tools'
import { hexToBytes } from '@noble/hashes/utils.js'
import {
  evaluateSchedule,
  validateClausePayload,
  type ChartedClause,
  type EvaluateScheduleResult,
} from '../schedule/schedule.js'

const HEX_64 = /^[0-9a-f]{64}$/i
const ATTESTATION_KIND = 31000
const DEFAULT_DB_NAME = 'charter_clause_cache'
const DB_VERSION = 1
const STORE = 'clauses'
const DEFAULT_COLD_START_MS = 5000
const RECONNECT_BASE_MS = 1000
const RECONNECT_MAX_MS = 30000

export interface ChartedSession {
  charterAuthors: string[]
  charterRelays: string[]
  depCanonicalPubkey: string | null
  subjectPubkey: string
}

export interface CreateEvaluatorOptions {
  appKeypair: {
    pubkey: string
    privkey: string
  }
  dbName?: string
  coldStartTimeoutMs?: number
  /** First reconnect delay; doubles per failed attempt up to `reconnectMaxMs`. */
  reconnectBaseMs?: number
  reconnectMaxMs?: number
  webSocketFactory?: (url: string) => WebSocket
}

export type CharterCheckResult =
  | { allow: true; reason?: 'always_allow' | 'no_clause' | 'no_pairing' }
  | { allow: false; reason: 'clause_revoked' | 'clause_expired' | 'schedule_locked' | 'relay_unavailable' }

export interface CharterEvaluator {
  init(session: ChartedSession): Promise<{ relayConnected: boolean; hasInitialClause: boolean }>
  check(subjectPubkey: string, now?: Date): CharterCheckResult
  shutdown(): Promise<void>
}

interface ClauseRecord {
  payload: ChartedClause
  eventId: string
  created_at: number
  receivedAt: number
}

interface RelayHandle {
  url: string
  ws: WebSocket | null
  subId: string
  /** True while the socket is open. */
  live: boolean
  /** True once shutdown or a new init has retired this handle. */
  dead: boolean
  attempts: number
  timer: ReturnType<typeof setTimeout> | null
  /** Resolves the init wait for this relay (EOSE, clause, or failure). */
  settle: () => void
}

function defaultWebSocketFactory(url: string): WebSocket {
  return new (globalThis as { WebSocket: new (u: string) => WebSocket }).WebSocket(url)
}

/**
 * Live Charter clause evaluator. Subscribes to a parent's charter_relays
 * for kind-31000 clause events addressed to the consumer's app pubkey,
 * NIP-44 decrypts, caches the latest clause per (subject, consumer) in
 * IndexedDB, and exposes a synchronous gate the engine calls per session.
 *
 * Generalised from examplegame's `charter-evaluator.js` (Phase 1α rev. 7).
 * Self-report (kind-30471) is intentionally deferred from v0.1 — caller
 * can layer it on top by listening for `check()` results and publishing
 * their own gift-wrapped audit events.
 */
export function createCharterEvaluator(opts: CreateEvaluatorOptions): CharterEvaluator {
  const dbName = opts.dbName ?? DEFAULT_DB_NAME
  const coldStartMs = opts.coldStartTimeoutMs ?? DEFAULT_COLD_START_MS
  const factory = opts.webSocketFactory ?? defaultWebSocketFactory
  const reconnectBaseMs = opts.reconnectBaseMs ?? RECONNECT_BASE_MS
  const reconnectMaxMs = opts.reconnectMaxMs ?? RECONNECT_MAX_MS
  const appPubkey = opts.appKeypair.pubkey.toLowerCase()
  const appPrivkeyBytes = hexToBytes(opts.appKeypair.privkey)

  let session: ChartedSession | null = null
  let initialized = false
  // True once any relay has sent end-of-stored-events or a clause arrived.
  let relayAnswered = false
  // Bumped by every init() and shutdown(); retires all earlier work.
  let generation = 0
  // Ends the current init's wait early (clears its deadline timer).
  let cancelInitWait: (() => void) | null = null
  const clauseCache = new Map<string, ClauseRecord>()
  const seenEventIds = new Set<string>()
  const relayHandles: RelayHandle[] = []

  function openDb(): Promise<IDBDatabase> {
    return new Promise((resolve, reject) => {
      const req = indexedDB.open(dbName, DB_VERSION)
      req.onupgradeneeded = () => {
        const db = req.result
        if (!db.objectStoreNames.contains(STORE)) {
          db.createObjectStore(STORE, { keyPath: 'key' })
        }
      }
      req.onsuccess = () => resolve(req.result)
      req.onerror = () => reject(req.error ?? new Error('open failed'))
    })
  }

  async function persistClause(subject: string, consumer: string, record: ClauseRecord): Promise<void> {
    const db = await openDb()
    try {
      await new Promise<void>((resolve, reject) => {
        const tx = db.transaction(STORE, 'readwrite')
        tx.oncomplete = () => resolve()
        tx.onerror = () => reject(tx.error)
        tx.objectStore(STORE).put({
          key: `${subject}:${consumer}`,
          subject_pubkey: subject,
          consumer_pubkey: consumer,
          payload: record.payload,
          eventId: record.eventId,
          created_at: record.created_at,
          cachedAt: Date.now(),
        })
      })
    } finally {
      db.close()
    }
  }

  async function loadCachedClauseFromIdb(subject: string, consumer: string): Promise<{
    payload: ChartedClause
    eventId: string
    created_at: number
    cachedAt: number
  } | null> {
    const db = await openDb()
    try {
      return await new Promise((resolve) => {
        const tx = db.transaction(STORE, 'readonly')
        const req = tx.objectStore(STORE).get(`${subject}:${consumer}`)
        req.onsuccess = () => resolve((req.result as {
          payload: ChartedClause; eventId: string; created_at: number; cachedAt: number
        }) ?? null)
        req.onerror = () => resolve(null)
      })
    } finally {
      db.close()
    }
  }

  function processIncomingEvent(event: NostrEvent): void {
    if (!session) return
    if (!event || typeof event.id !== 'string') return
    if (seenEventIds.has(event.id)) return
    seenEventIds.add(event.id)

    if (!verifyEvent(event)) return
    if (!session.charterAuthors.includes(event.pubkey)) return

    const dTag = (event.tags ?? []).find((t) => Array.isArray(t) && t[0] === 'd')
    if (!dTag || typeof dTag[1] !== 'string') return
    const parts = dTag[1].split(':')
    if (parts.length !== 2) return
    const [subject, consumer] = parts as [string, string]
    if (consumer !== appPubkey) return

    let payload: unknown
    try {
      const conv = nip44.v2.utils.getConversationKey(appPrivkeyBytes, event.pubkey)
      const plaintext = nip44.v2.decrypt(event.content, conv)
      payload = JSON.parse(plaintext)
    } catch {
      return
    }
    if (!validateClausePayload(payload)) return

    const key = `${subject}:${consumer}`
    const existing = clauseCache.get(key)
    if (existing && typeof existing.created_at === 'number' && existing.created_at > event.created_at) {
      return
    }

    const record: ClauseRecord = {
      payload,
      eventId: event.id,
      created_at: event.created_at,
      receivedAt: Date.now(),
    }
    clauseCache.set(key, record)
    relayAnswered = true
    persistClause(subject, consumer, record).catch(() => { /* best-effort */ })
  }

  function buildSubjectFilter(): Record<string, unknown> {
    const subject = (session!.depCanonicalPubkey ?? session!.subjectPubkey).toLowerCase()
    return {
      kinds: [ATTESTATION_KIND],
      authors: session!.charterAuthors.slice(),
      '#t': ['charter-clause'],
      '#p': [appPubkey],
      '#d': [`${subject}:${appPubkey}`],
    }
  }

  function liveRelayCount(): number {
    let n = 0
    for (const h of relayHandles) if (h.live) n++
    return n
  }

  function scheduleReconnect(handle: RelayHandle, filter: Record<string, unknown>): void {
    if (handle.dead || handle.timer) return
    const delay = Math.min(reconnectMaxMs, reconnectBaseMs * 2 ** handle.attempts)
    handle.attempts++
    handle.timer = setTimeout(() => {
      handle.timer = null
      if (!handle.dead) openSocket(handle, filter)
    }, delay)
  }

  function openSocket(handle: RelayHandle, filter: Record<string, unknown>): void {
    let ws: WebSocket
    try {
      ws = factory(handle.url)
    } catch {
      handle.settle()
      scheduleReconnect(handle, filter)
      return
    }
    const subId = 'ce-' + Math.random().toString(36).slice(2, 10)
    handle.ws = ws
    handle.subId = subId
    const stale = (): boolean => handle.dead || handle.ws !== ws

    ws.addEventListener('open', () => {
      if (stale()) return
      handle.live = true
      handle.attempts = 0
      try {
        ws.send(JSON.stringify(['REQ', subId, filter]))
      } catch { /* swallow */ }
    })
    ws.addEventListener('message', (evt: MessageEvent) => {
      if (stale()) return
      let msg: unknown
      try { msg = JSON.parse(typeof evt.data === 'string' ? evt.data : '') } catch { return }
      if (!Array.isArray(msg)) return
      if (msg[0] === 'EVENT' && msg[1] === subId && msg[2] && typeof msg[2] === 'object') {
        processIncomingEvent(msg[2] as NostrEvent)
      } else if (msg[0] === 'EOSE' && msg[1] === subId) {
        relayAnswered = true
        handle.settle()
      }
      // EOSE/CLOSED don't close the subscription: clauses can land later.
    })
    ws.addEventListener('error', () => {
      if (stale()) return
      handle.settle()
      // Make sure a failed socket reaches the close path so it is retried.
      try { ws.close() } catch { /* swallow */ }
    })
    ws.addEventListener('close', () => {
      if (stale()) return
      handle.live = false
      handle.ws = null
      handle.settle()
      scheduleReconnect(handle, filter)
    })
  }

  /** Resolves once this relay has answered the subscription or failed. */
  function connectAndSubscribe(url: string, filter: Record<string, unknown>): Promise<void> {
    return new Promise<void>((resolve) => {
      const handle: RelayHandle = {
        url, ws: null, subId: '', live: false, dead: false, attempts: 0, timer: null, settle: resolve,
      }
      relayHandles.push(handle)
      openSocket(handle, filter)
    })
  }

  async function init(input: ChartedSession): Promise<{ relayConnected: boolean; hasInitialClause: boolean }> {
    retireAll()
    const myGen = generation

    if (
      !input ||
      !Array.isArray(input.charterAuthors) || input.charterAuthors.length === 0 ||
      !Array.isArray(input.charterRelays) || input.charterRelays.length === 0 ||
      typeof input.subjectPubkey !== 'string' || !HEX_64.test(input.subjectPubkey)
    ) {
      session = null
      initialized = true
      return { relayConnected: false, hasInitialClause: false }
    }

    session = {
      charterAuthors: input.charterAuthors.slice(),
      charterRelays: input.charterRelays.slice(),
      depCanonicalPubkey: input.depCanonicalPubkey ? input.depCanonicalPubkey.toLowerCase() : null,
      subjectPubkey: input.subjectPubkey.toLowerCase(),
    }
    relayAnswered = false

    const subjectKey = session.depCanonicalPubkey ?? session.subjectPubkey

    // Start relay subscriptions FIRST so the cold-start clock measures the
    // network round-trip, not the IDB read. IDB cache load runs in parallel
    // and seeds the cache for the synchronous gate.
    const filter = buildSubjectFilter()
    const subPromises = session.charterRelays.map((url) => connectAndSubscribe(url, filter))

    const cachedP = loadCachedClauseFromIdb(subjectKey, appPubkey).then((cached) => {
      if (myGen !== generation) return
      if (cached && cached.payload && validateClausePayload(cached.payload)) {
        // Never let the cache replace a newer clause already received.
        const existing = clauseCache.get(`${subjectKey}:${appPubkey}`)
        if (existing && existing.created_at >= cached.created_at) return
        clauseCache.set(`${subjectKey}:${appPubkey}`, {
          payload: cached.payload,
          eventId: cached.eventId,
          created_at: cached.created_at,
          receivedAt: cached.cachedAt,
        })
        seenEventIds.add(cached.eventId)
      }
    })

    // Wait for end-of-stored-events from every relay (or its failure), or the
    // cold-start deadline, whichever comes first.
    let timer: ReturnType<typeof setTimeout> | null = null
    await Promise.race([
      Promise.all([...subPromises, cachedP.catch(() => { /* cache is best-effort */ })]),
      new Promise<void>((r) => {
        timer = setTimeout(r, coldStartMs)
        cancelInitWait = () => { if (timer) clearTimeout(timer); r() }
      }),
    ])
    if (timer) clearTimeout(timer)
    if (myGen !== generation) return { relayConnected: false, hasInitialClause: false }
    cancelInitWait = null
    // Give the message loop a moment to deliver buffered events before reporting.
    await new Promise<void>((r) => setTimeout(r, 0))
    if (myGen !== generation) return { relayConnected: false, hasInitialClause: false }

    initialized = true
    return {
      relayConnected: liveRelayCount() > 0,
      hasInitialClause: clauseCache.has(`${subjectKey}:${appPubkey}`),
    }
  }

  function check(subjectPubkeyHex: string, now?: Date): CharterCheckResult {
    if (!session) {
      return { allow: true, reason: 'no_pairing' }
    }
    // A paired session whose init() has not finished: its clauses are unknown,
    // so refuse rather than treat the subject as unpaired.
    if (!initialized) {
      return { allow: false, reason: 'relay_unavailable' }
    }
    if (typeof subjectPubkeyHex !== 'string' || !HEX_64.test(subjectPubkeyHex)) {
      return { allow: true, reason: 'no_pairing' }
    }
    const subject = subjectPubkeyHex.toLowerCase()
    const sessionSubject = session.depCanonicalPubkey ?? session.subjectPubkey
    const lookupKeys = sessionSubject === subject
      ? [`${subject}:${appPubkey}`]
      : [`${sessionSubject}:${appPubkey}`, `${subject}:${appPubkey}`]

    let cached: ClauseRecord | undefined
    for (const k of lookupKeys) {
      const c = clauseCache.get(k)
      if (c) { cached = c; break }
    }

    if (!cached) {
      if (!relayAnswered && session.charterRelays.length > 0) {
        return { allow: false, reason: 'relay_unavailable' }
      }
      return { allow: true, reason: 'no_clause' }
    }

    const result = evaluateSchedule(cached.payload, now ?? new Date())
    if (result.allow) {
      return { allow: true, reason: result.reason as 'always_allow' | 'no_clause' | undefined }
    }
    return { allow: false, reason: result.reason as 'clause_revoked' | 'clause_expired' | 'schedule_locked' }
  }

  /** Synchronously retire every earlier init, handle and timer, and reset state. */
  function retireAll(): void {
    generation++
    const cancel = cancelInitWait
    cancelInitWait = null
    cancel?.()
    for (const h of relayHandles) {
      h.dead = true
      h.live = false
      if (h.timer) clearTimeout(h.timer)
      h.timer = null
      try { h.ws?.close() } catch { /* swallow */ }
      h.ws = null
      h.settle()
    }
    relayHandles.length = 0
    session = null
    initialized = false
    relayAnswered = false
    clauseCache.clear()
    seenEventIds.clear()
  }

  async function shutdown(): Promise<void> {
    retireAll()
  }

  return { init, check, shutdown }
}

// Re-export for downstream type consumers
export type { EvaluateScheduleResult }
