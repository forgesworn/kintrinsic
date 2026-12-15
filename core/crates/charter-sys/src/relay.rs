//! The relay transport port — finalized by Phase 2. Multi-relay publish +
//! EOSE-bounded query over websockets in the real impl; an in-memory store in
//! the mock. Delivery-only: the relay never verifies (a hostile relay can
//! delay/drop but never forge — forgery is caught by `charter-verify`).

use async_trait::async_trait;

use charter_primitives::{NostrEvent, PubKey};

use crate::error::SysResult;

/// A relay websocket URL (e.g. `wss://relay.example`).
pub type RelayUrl = String;

/// Per-relay publish outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    Ok,
    Failed(String),
}

/// A subscription filter (the subset Charter uses).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub kinds: Vec<u16>,
    pub authors: Vec<PubKey>,
    /// `#p` tag values (gift-wrap recipient).
    pub p_tags: Vec<PubKey>,
    pub since: Option<u64>,
    /// Upper `created_at` bound, inclusive. A wrap from the future is never
    /// one the transport would open, so asking for one only lets future-dated
    /// junk crowd a relay's newest-first page for good.
    pub until: Option<u64>,
    pub limit: Option<usize>,
}

impl Filter {
    /// Does `ev` match this filter?
    pub fn matches(&self, ev: &NostrEvent) -> bool {
        if !self.kinds.is_empty() && !self.kinds.contains(&ev.kind) {
            return false;
        }
        if !self.authors.is_empty() && !self.authors.contains(&ev.pubkey) {
            return false;
        }
        if !self.p_tags.is_empty() {
            let has = ev.tags.iter().any(|t| {
                t.len() >= 2 && t[0] == "p" && self.p_tags.iter().any(|p| p.to_hex() == t[1])
            });
            if !has {
                return false;
            }
        }
        if let Some(since) = self.since {
            if ev.created_at < since {
                return false;
            }
        }
        if let Some(until) = self.until {
            if ev.created_at > until {
                return false;
            }
        }
        true
    }
}

/// Relay IO failure (the whole query failed, distinct from a per-relay publish
/// failure).
///
/// [`RelayIoError::Unreachable`] is returned when **every** relay in the set
/// failed before it could serve anything — a connect timeout, a DNS/TLS
/// failure, a refused (non-`wss://`) URL, or a `REQ` that could not be sent.
/// It is deliberately distinct from `Ok(vec![])`, which means the relays were
/// reached and had nothing matching: "the network is down" and "the guardian
/// has published nothing" must never look the same to the caller, or a device
/// whose relay set has gone bad reports itself perfectly healthy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayIoError {
    Unreachable(String),
}

/// One [`RelayTransport::query_window`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowRead {
    /// Every event read, deduplicated by id across relays.
    pub events: Vec<NostrEvent>,
    /// At least one relay was read across the whole window. When false the
    /// caller must not treat the window as seen: ask for it again.
    pub complete: bool,
    /// Seconds a relay could not serve in full this read, by relay: a page
    /// of that second alone was full, so events in it may be unread. The
    /// relay keeps each in its gaps and asks for it again on later reads;
    /// while one lies inside the window, that relay's read is not complete.
    pub flooded: Vec<(RelayUrl, u64)>,
}

/// The relay transport port. Multi-relay: publish fans out (per-relay outcome),
/// query dedups by event id across relays.
#[async_trait]
pub trait RelayTransport: Send + Sync {
    async fn publish(&self, relays: &[RelayUrl], ev: NostrEvent)
        -> Vec<(RelayUrl, PublishOutcome)>;
    async fn query(
        &self,
        relays: &[RelayUrl],
        filter: Filter,
    ) -> Result<Vec<NostrEvent>, RelayIoError>;
    /// Read the window `filter` asks for (`since` to `until`), resuming, on
    /// each relay, wherever an earlier call stopped short of it: a relay that
    /// caps its pages, a ceiling, an error or a missing `EOSE` can end a read
    /// early, and what it left unread is fetched on later calls alongside the
    /// newest events. A second too full to page through stays owed (see
    /// [`WindowRead::flooded`]). [`WindowRead::complete`] is true only when
    /// at least one relay was read from `until` all the way down to `since`
    /// with nothing in it left owed.
    ///
    /// Default: [`Self::query`], taken as complete (a store with no paging,
    /// such as the mock relay).
    async fn query_window(
        &self,
        relays: &[RelayUrl],
        filter: Filter,
    ) -> Result<WindowRead, RelayIoError> {
        Ok(WindowRead {
            events: self.query(relays, filter).await?,
            complete: true,
            flooded: Vec::new(),
        })
    }
    /// The oldest second a relay still owes from earlier
    /// [`Self::query_window`] reads, or `None` when none is owed. What is
    /// owed lives in memory only, so a warden keeps its poll stamp no later
    /// than this: a restart then looks back far enough to ask for it again.
    ///
    /// Default: `None` (a store with no paging owes nothing).
    fn owed_floor(&self) -> Option<u64> {
        None
    }
    /// Optional: persist nothing — relays are stateless to us.
    fn noop(&self) -> SysResult<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Mock: a functional in-memory relay. Cloning shares the store so a published
// event is queryable (store-and-forward).
// ---------------------------------------------------------------------------

#[cfg(feature = "mock")]
mod mock {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// In-memory relay. `fail_relays` publish-fail; otherwise events land in a
    /// shared store and are returned (deduped by id) by `query`.
    #[derive(Clone, Default)]
    pub struct MockRelayTransport {
        events: Arc<Mutex<Vec<NostrEvent>>>,
        fail_relays: Arc<Mutex<Vec<RelayUrl>>>,
    }

    impl MockRelayTransport {
        pub fn new() -> Self {
            Self::default()
        }

        /// Mark a relay url as always failing to publish (partial-relay tests).
        pub fn with_failing_relay(self, url: &str) -> Self {
            self.fail_relays.lock().expect("lock").push(url.to_string());
            self
        }

        /// Directly inject an event (simulates an event a hostile relay serves).
        pub fn inject(&self, ev: NostrEvent) {
            self.events.lock().expect("lock").push(ev);
        }

        /// Count of stored events.
        pub fn len(&self) -> usize {
            self.events.lock().expect("lock").len()
        }

        pub fn is_empty(&self) -> bool {
            self.len() == 0
        }
    }

    #[async_trait]
    impl RelayTransport for MockRelayTransport {
        async fn publish(
            &self,
            relays: &[RelayUrl],
            ev: NostrEvent,
        ) -> Vec<(RelayUrl, PublishOutcome)> {
            let failing = self.fail_relays.lock().expect("lock").clone();
            let mut accepted = false;
            let mut out = Vec::with_capacity(relays.len());
            for r in relays {
                if failing.contains(r) {
                    out.push((r.clone(), PublishOutcome::Failed("relay down".into())));
                } else {
                    accepted = true;
                    out.push((r.clone(), PublishOutcome::Ok));
                }
            }
            if accepted {
                self.events.lock().expect("lock").push(ev);
            }
            out
        }

        async fn query(
            &self,
            _relays: &[RelayUrl],
            filter: Filter,
        ) -> Result<Vec<NostrEvent>, RelayIoError> {
            let events = self.events.lock().expect("lock");
            let mut seen = Vec::new();
            let mut out = Vec::new();
            for ev in events.iter() {
                if filter.matches(ev) && !seen.contains(&ev.id) {
                    seen.push(ev.id);
                    out.push(ev.clone());
                }
            }
            if let Some(limit) = filter.limit {
                out.truncate(limit);
            }
            Ok(out)
        }
    }
}

#[cfg(feature = "mock")]
pub use mock::MockRelayTransport;

// ---------------------------------------------------------------------------
// Real: a multi-relay nostr websocket client (rustls-backed wss). The wire
// framing + parsing is a pure core, verified headlessly; the live socket IO is
// network/VM-verified. Delivery-only — the relay is never trusted.
// ---------------------------------------------------------------------------

#[cfg(feature = "real-relay")]
mod real {
    use std::time::Duration;

    use futures_util::{future::join_all, SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio_tungstenite::connect_async_with_config;
    use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    use super::*;

    /// The live socket type both `publish_one` and `query_one` work over.
    type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    /// A single, fixed subscription id — each query opens a fresh connection, so
    /// the relay only ever sees one live subscription per socket.
    const SUB_ID: &str = "charter";

    /// Hard ceiling on events one read of one relay (every page of it) will
    /// buffer, however many `EVENT` frames the relay streams. Delivery-only
    /// means the relay is never trusted: a hostile one can stream unbounded
    /// (or a few very large) fake `EVENT`s to exhaust the daemon's memory/CPU
    /// before anything downstream runs. `charter-transport` examines
    /// everything fetched (its `max_inbound` sits above this on purpose: a
    /// lower cap, applied before unwrapping, let junk wraps crowd out the
    /// guardian's), so THIS, with [`MAX_BYTES_PER_QUERY`] and
    /// [`MAX_PAGES_PER_QUERY`], is the bound on per-poll work. Per relay:
    /// reads dedup across relays afterwards.
    const MAX_EVENTS_PER_QUERY: usize = 4096;

    /// The `limit` every page asks for. Relays commonly cap a page lower
    /// (often 500 or fewer) and then send `EOSE`, so a page's size is never
    /// taken to mean the relay has nothing more: see [`read_down`].
    pub const PAGE_LIMIT: usize = 500;

    /// Pages one read of one relay may ask for. A window that needs more is
    /// left unfinished, and [`RealRelayTransport::query_window`] resumes it
    /// on the next poll.
    pub const MAX_PAGES_PER_QUERY: usize = 8;

    /// Pages the newest read gets while a relay has an outstanding gap; the
    /// backfill gets the rest, so it always moves.
    const NEWEST_PAGES_WITH_GAP: usize = 2;

    /// Cumulative **byte** budget for one read of one relay, every page of
    /// it, alongside (not instead of) [`MAX_EVENTS_PER_QUERY`]. The event count alone bounds
    /// nothing useful: `NostrEvent.content` is an unbounded `String`, so 1024
    /// events of tens of MB each fit comfortably under the count ceiling and
    /// are limited only by the link. A Charter gift-wrap is kilobytes, so 8 MiB
    /// of accepted payload per relay per poll is orders of magnitude above any
    /// honest traffic and still bounded memory against a hostile relay.
    const MAX_BYTES_PER_QUERY: usize = 8 * 1024 * 1024;

    /// Websocket message/frame ceiling. tungstenite's defaults are 64 MiB per
    /// message and 16 MiB per frame — i.e. a single frame can cost the daemon
    /// 16 MiB before any of *our* accounting runs, because the library has
    /// already buffered it by the time we see a `Message`. A gift-wrap is
    /// kilobytes; 256 KiB leaves generous headroom and caps the per-frame cost.
    const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;

    /// The ceiling handed to tungstenite, above [`MAX_WS_MESSAGE_BYTES`] on
    /// purpose. The library's own over-cap error is fatal to the socket
    /// (tokio-tungstenite fuses the stream on any error), so at 256 KiB one
    /// relay-served frame over the cap ended the whole query. Between the two
    /// ceilings a message is read and then discarded by `read_events`, so the
    /// query carries on to `EOSE`; above this one it still ends, which bounds
    /// what one frame can cost.
    const MAX_WS_FRAME_BYTES: usize = 2 * 1024 * 1024;

    /// Set to `1` to allow plaintext `ws://` relay URLs (a local test relay).
    /// Absent — i.e. in production — a non-`wss://` relay is refused at connect.
    const ALLOW_INSECURE_RELAY_ENV: &str = "CHARTER_ALLOW_INSECURE_RELAY";

    /// The websocket config every Charter socket is opened with.
    fn ws_config() -> WebSocketConfig {
        WebSocketConfig {
            max_message_size: Some(MAX_WS_FRAME_BYTES),
            max_frame_size: Some(MAX_WS_FRAME_BYTES),
            ..Default::default()
        }
    }

    /// The memory an accepted event costs us: the two unbounded fields. The
    /// fixed-width id/pubkey/sig/kind/created_at are noise beside them.
    fn event_weight(ev: &NostrEvent) -> usize {
        ev.content.len()
            + ev.tags
                .iter()
                .flat_map(|t| t.iter())
                .map(|s| s.len())
                .sum::<usize>()
    }

    /// Is `url` one we are willing to open a socket to? Only `wss://` unless
    /// insecure relays are explicitly opted into.
    ///
    /// Pairing already refuses a `bunker://…?relay=ws://…` URI in
    /// `charter-transport::pairing` and `charter-cli::pairing`, but that is the
    /// *entry* check: a relay list edited on disk, restored from a backup, or
    /// written by an older build never passes through it. The check belongs
    /// here too, at the one place every relay URL actually becomes a socket, so
    /// it holds regardless of how the URL arrived.
    fn relay_url_allowed(url: &str, allow_insecure: bool) -> bool {
        let u = url.trim();
        if u.len() >= 6 && u[..6].eq_ignore_ascii_case("wss://") {
            return true;
        }
        allow_insecure && u.len() >= 5 && u[..5].eq_ignore_ascii_case("ws://")
    }

    /// Read the insecure-relay opt-in from the environment (per call: a daemon
    /// that is restarted with the flag must not need a rebuild to pick it up).
    fn insecure_relays_allowed() -> bool {
        std::env::var(ALLOW_INSECURE_RELAY_ENV).map(|v| v == "1") == Ok(true)
    }

    /// The pure "should [`RealRelayTransport::query_one`] buffer this
    /// relay-served event?" decision, factored out so it is unit-testable without
    /// a live socket. Three independent guards, all required:
    ///   1. Re-apply the subscription [`Filter`] locally — a relay may serve
    ///      events that do not match the `REQ` (wrong kind/author/since), by bug
    ///      or malice; the mock transport already filters on query, so this brings
    ///      the real transport in line and drops junk before it is buffered.
    ///   2. Enforce the hard [`MAX_EVENTS_PER_QUERY`] ceiling (`accepted` = events
    ///      already buffered this call) so a flood cannot grow the buffer without
    ///      bound.
    ///   3. Enforce the cumulative [`MAX_BYTES_PER_QUERY`] budget (`bytes` =
    ///      [`event_weight`] already buffered this call), because (2) counts
    ///      events and an event has no intrinsic size.
    fn accept_event(filter: &Filter, ev: &NostrEvent, accepted: usize, bytes: usize) -> bool {
        accepted < MAX_EVENTS_PER_QUERY
            && bytes.saturating_add(event_weight(ev)) <= MAX_BYTES_PER_QUERY
            && filter.matches(ev)
    }

    /// Read one subscription's `EVENT`s into `out` until `EOSE`, a ceiling, or
    /// the end of the stream. Generic over the stream so it is testable
    /// without a socket; the caller bounds it with the query timeout (and
    /// keeps whatever landed in `out` if that fires).
    ///
    /// A message we cannot use is SKIPPED, not the end of the query (M1): one
    /// oversize or undecodable frame used to end the read at that point, so a
    /// single junk wrap served ahead of the guardian's hid every clause, grant
    /// and RELEASE behind it. Oversize text is dropped here without being
    /// charged to the byte budget — see [`MAX_WS_FRAME_BYTES`] for why the
    /// library lets it through. A stream ERROR still ends the read, because
    /// tokio-tungstenite fuses the stream on any error: nothing more can be
    /// read from it.
    #[cfg(test)]
    async fn read_events<S, E>(
        ws: &mut S,
        filter: &Filter,
        out: &mut Vec<NostrEvent>,
        signer: Option<&dyn crate::signer::MachineSigner>,
        url: &str,
    ) -> Result<(), String>
    where
        S: futures_util::Stream<Item = Result<Message, E>>
            + futures_util::Sink<Message, Error = E>
            + Unpin,
    {
        read_page(ws, SUB_ID, filter, out, &mut Spent::default(), signer, url)
            .await
            .map(|_| ())
    }

    /// The ceilings one relay read spends from, shared by every page of it.
    #[derive(Debug, Default)]
    struct Spent {
        events: usize,
        bytes: usize,
        pages: usize,
        /// The largest page this relay is shown, in this read, to have cut
        /// short: a page below it brought events the page had room for.
        cut: usize,
    }

    impl Spent {
        fn exhausted(&self) -> bool {
            self.events >= MAX_EVENTS_PER_QUERY || self.bytes >= MAX_BYTES_PER_QUERY
        }
    }

    /// How one page ended.
    #[derive(Debug)]
    struct PageEnd {
        /// The relay sent `EOSE`.
        eose: bool,
        /// A ceiling stopped the page.
        full: bool,
        /// `EVENT`s for this subscription, matching our filter or not.
        served: usize,
    }

    /// [`read_events`] for subscription `sub`, charging `spent`.
    async fn read_page<S, E>(
        ws: &mut S,
        sub_id: &str,
        filter: &Filter,
        out: &mut Vec<NostrEvent>,
        spent: &mut Spent,
        signer: Option<&dyn crate::signer::MachineSigner>,
        url: &str,
    ) -> Result<PageEnd, String>
    where
        S: futures_util::Stream<Item = Result<Message, E>>
            + futures_util::Sink<Message, Error = E>
            + Unpin,
    {
        let mut full = false;
        let mut served = 0usize;
        let mut auth_id = None;
        let mut authenticated = false;
        let mut completed = false;
        while let Some(item) = ws.next().await {
            let t = match item {
                Ok(Message::Text(t)) => t,
                Ok(_) => continue,
                Err(_) => break,
            };
            if t.len() > MAX_WS_MESSAGE_BYTES {
                continue;
            }
            match parse_relay_message(t.as_str()) {
                Some(RelayMsg::Event(sub, ev)) if sub == sub_id => {
                    served += 1;
                    // Hard caps: stop reading once either ceiling is hit
                    // rather than keep buffering a hostile relay's flood (a
                    // well-behaved relay never reaches either).
                    if spent.exhausted() {
                        full = true;
                        break;
                    }
                    // Re-validate against our own REQ filter; drop any event
                    // the relay served that does not match.
                    if accept_event(filter, &ev, spent.events, spent.bytes) {
                        spent.events += 1;
                        spent.bytes = spent.bytes.saturating_add(event_weight(&ev));
                        out.push(*ev);
                    }
                }
                Some(RelayMsg::Eose(sub)) if sub == sub_id => {
                    completed = true;
                    break;
                }
                Some(RelayMsg::Auth(challenge)) if auth_id.is_none() && signer.is_some() => {
                    let proof =
                        crate::relay_auth::auth_event(signer.unwrap(), url, &challenge, unix_now())
                            .map_err(|e| format!("relay authentication: {e:?}"))?;
                    auth_id = Some(proof.id.to_hex());
                    ws.send(Message::text(json!(["AUTH", proof]).to_string()))
                        .await
                        .map_err(|_| "could not send relay authentication")?;
                }
                Some(RelayMsg::Ok(id, accepted, reason))
                    if !authenticated && auth_id.as_deref() == Some(&id) =>
                {
                    if !accepted {
                        return Err(format!("relay authentication rejected: {reason}"));
                    }
                    authenticated = true;
                    ws.send(Message::text(req_message(sub_id, filter)))
                        .await
                        .map_err(|_| "could not retry authenticated subscription")?;
                }
                Some(RelayMsg::Closed(sub, reason)) if sub == sub_id => {
                    if reason.starts_with("auth-required:") && signer.is_some() && !authenticated {
                        continue;
                    }
                    return Err(format!("subscription refused: {reason}"));
                }
                // Undecodable, another subscription, NOTICE…: skipped.
                _ => {}
            }
        }
        if auth_id.is_some() && !authenticated && !completed && out.is_empty() {
            return Err("relay authentication did not complete".into());
        }
        if !completed && out.is_empty() {
            return Err("relay closed before completing the subscription".into());
        }
        Ok(PageEnd {
            eose: completed,
            full,
            served,
        })
    }

    /// Where a read of one relay stopped: done, or with everything at and
    /// below this `until` still unread.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ReadEnd {
        Done,
        At(u64),
    }

    /// A stretch `[floor, until]` (inclusive) a relay still owes us.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Gap {
        floor: u64,
        until: u64,
    }

    /// What one relay owes for one window shape: `known` spans every window
    /// asked of it so far, and inside it everything is read except `gaps`.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct Owed {
        known: Option<Gap>,
        gaps: Vec<Gap>,
    }

    impl Owed {
        /// Everything owed for a window `[since, until]`: the gaps, and any
        /// part of the window never asked for before.
        fn for_window(&self, since: u64, until: u64) -> Vec<Gap> {
            let mut owed = self.gaps.clone();
            let window = vec![Gap {
                floor: since,
                until,
            }];
            owed.extend(match self.known {
                Some(k) => subtract(window, k.floor, k.until),
                None => window,
            });
            normalise(owed)
        }
    }

    /// A page holding only one second, with at least this many events in
    /// it, is taken as a second the relay could not serve in full. A
    /// guardian's wraps to one machine never come close to sharing one
    /// second this densely, so such a page is a flood (or a relay stopping
    /// at its cap) and the events it left out cannot be paged to: `until`
    /// cannot split a second. A relay capping its pages lower is caught by
    /// the size of the pages it cuts short (see [`read_down`]).
    const FLOODED_SECOND_EVENTS: usize = 100;

    /// Gaps one relay keeps per window shape. Past this the two nearest are
    /// merged into one wider gap: a gap is never dropped to make room.
    const MAX_GAPS_PER_RELAY: usize = 16;

    /// A gap older than this is forgotten: the deepest look-back any poll
    /// makes (`charter-transport`'s `CLAUSE_WRAP_MAX_AGE_SECS`, 30 days).
    const GAP_MAX_AGE_SECS: u64 = 30 * 24 * 60 * 60;

    /// Read `filter` from `top` down to `floor`, newest first, a page at a
    /// time, using at most `pages` pages, into `out` (new ids only, by
    /// `seen`). `end` is kept current after every page, so a read cut off by
    /// the caller's timeout still says how far it got.
    ///
    /// Every page asks for [`PAGE_LIMIT`] events, but a relay may send fewer
    /// and then `EOSE`, so the size of a page proves nothing: after any page
    /// that brought a new id the next asks `until` the oldest `created_at`
    /// seen (inclusive: a second the relay split is read again, deduplicated).
    /// The read is done when a page brings nothing new. A page of one second
    /// that brings nothing new steps below that second first, and a page
    /// whose events all fall outside our filter means the relay ignored a
    /// bound: that read is not done.
    ///
    /// A one-second page (or a page asked for one second only) bringing
    /// nothing new puts that second in `floods` when the relay may have cut
    /// it short: it holds [`FLOODED_SECOND_EVENTS`] or more events, or as
    /// many as the largest page this relay was shown to cut short in this
    /// read ([`Spent::cut`]), or the page below it still brings events (it
    /// had room for them). The read still steps below it, but the second
    /// stays owed. A short last page, with nothing below it, never counts:
    /// a lone event in its own second is not a flood.
    ///
    /// Only the call's first page may fail the read (`Err`); a later failure,
    /// a missing `EOSE` or a ceiling leaves it unfinished at `end`.
    #[allow(clippy::too_many_arguments)]
    async fn read_down<S, E>(
        ws: &mut S,
        filter: &Filter,
        floor: Option<u64>,
        top: Option<u64>,
        pages: usize,
        spent: &mut Spent,
        seen: &mut std::collections::HashSet<charter_primitives::EventId>,
        out: &mut Vec<NostrEvent>,
        end: &mut ReadEnd,
        floods: &mut Vec<u64>,
        signer: Option<&dyn crate::signer::MachineSigner>,
        url: &str,
    ) -> Result<(), String>
    where
        S: futures_util::Stream<Item = Result<Message, E>>
            + futures_util::Sink<Message, Error = E>
            + Unpin,
    {
        let mut until = top;
        let mut stepped = false;
        // The page just read, by its size, when this page goes on below it:
        // and, after a step, the one-second page stepped below.
        let mut above: Option<usize> = None;
        let mut stepped_from: Option<u64> = None;
        *end = ReadEnd::At(until.unwrap_or(u64::MAX));
        for _ in 0..pages {
            if spent.exhausted() {
                return Ok(());
            }
            let first = spent.pages == 0;
            let sub = if first {
                SUB_ID.to_string()
            } else {
                format!("{SUB_ID}-{}", spent.pages)
            };
            let page_filter = Filter {
                since: floor,
                until,
                limit: Some(PAGE_LIMIT),
                ..filter.clone()
            };
            if ws
                .send(Message::text(req_message(&sub, &page_filter)))
                .await
                .is_err()
            {
                return if first {
                    Err("send REQ failed".into())
                } else {
                    Ok(())
                };
            }
            spent.pages += 1;
            let mut got = Vec::new();
            let result = read_page(ws, &sub, &page_filter, &mut got, spent, signer, url).await;
            let _ = ws.send(Message::text(close_message(&sub))).await;
            let single = floor.is_some() && floor == until;
            let oldest = got.iter().map(|e| e.created_at).min();
            let one_second =
                single || (oldest.is_some() && got.iter().all(|e| Some(e.created_at) == oldest));
            let matched = got.len();
            let mut new = 0usize;
            for ev in got {
                if seen.insert(ev.id) {
                    out.push(ev);
                    new += 1;
                }
            }
            if let Some(o) = oldest {
                *end = ReadEnd::At(o);
                // Below a page that had room for these: it was cut short.
                if new > 0 || stepped_from.is_some() {
                    if let Some(size) = above {
                        spent.cut = spent.cut.max(size);
                    }
                }
                if let Some(s) = stepped_from {
                    if !floods.contains(&s) {
                        floods.push(s);
                    }
                }
            }
            stepped_from = None;
            let page = match result {
                Ok(page) => page,
                Err(e) if first => return Err(e),
                Err(_) => return Ok(()),
            };
            if page.full || !page.eose {
                return Ok(());
            }
            if page.served == 0 {
                *end = ReadEnd::Done;
                return Ok(());
            }
            if new == 0 || single {
                if page.served > matched {
                    // Served, but outside what we asked for: not a read we
                    // can call finished.
                    return Ok(());
                }
                match oldest {
                    Some(o) if one_second => {
                        let full = matched >= FLOODED_SECOND_EVENTS
                            || (spent.cut > 0 && matched >= spent.cut);
                        if full && !floods.contains(&o) {
                            floods.push(o);
                        }
                        if !stepped && floor.is_none_or(|f| o > f) {
                            stepped = true;
                            until = Some(o - 1);
                            // Owed until the page below says whether it
                            // was cut short.
                            above = Some(matched);
                            stepped_from = (!full).then_some(o);
                            continue;
                        }
                        *end = ReadEnd::Done;
                        return Ok(());
                    }
                    _ => {
                        *end = ReadEnd::Done;
                        return Ok(());
                    }
                }
            }
            stepped = false;
            until = oldest;
            above = Some(matched);
        }
        Ok(())
    }

    /// One relay's read of a window: the newest events first, then, while
    /// that falls short, whatever the relay still owes, newest first: its
    /// [`Gap`]s from earlier reads and the rest of this window. The newest
    /// read gets every page when the relay owes nothing and
    /// [`NEWEST_PAGES_WITH_GAP`] when it does; the backfill gets the rest.
    #[derive(Debug)]
    struct WindowProgress {
        newest: ReadEnd,
        /// Each stretch backfilled, and where its read stopped.
        backfill: Vec<(Gap, ReadEnd)>,
        /// Seconds found flooded this read (see [`FLOODED_SECOND_EVENTS`]).
        floods: Vec<u64>,
    }

    impl WindowProgress {
        fn new(filter: &Filter) -> Self {
            Self {
                newest: ReadEnd::At(filter.until.unwrap_or(u64::MAX)),
                backfill: Vec::new(),
                floods: Vec::new(),
            }
        }
    }

    /// A window's `[since, until]` as plain bounds.
    fn bounds(filter: &Filter) -> (u64, u64) {
        (filter.since.unwrap_or(0), filter.until.unwrap_or(u64::MAX))
    }

    /// `gaps` less `[lo, hi]`.
    fn subtract(gaps: Vec<Gap>, lo: u64, hi: u64) -> Vec<Gap> {
        let mut out = Vec::with_capacity(gaps.len() + 1);
        for g in gaps {
            if g.until < lo || g.floor > hi {
                out.push(g);
                continue;
            }
            if g.floor < lo {
                out.push(Gap {
                    floor: g.floor,
                    until: lo - 1,
                });
            }
            if g.until > hi {
                out.push(Gap {
                    floor: hi + 1,
                    until: g.until,
                });
            }
        }
        out
    }

    /// What a read covered, taken off `gaps`: everything above where it
    /// stopped, or all of `[lo, hi]` when it finished.
    fn take_read(gaps: Vec<Gap>, lo: u64, hi: u64, end: ReadEnd) -> Vec<Gap> {
        match end {
            ReadEnd::Done => subtract(gaps, lo, hi),
            ReadEnd::At(x) if x < hi => subtract(gaps, x.saturating_add(1).max(lo), hi),
            ReadEnd::At(_) => gaps,
        }
    }

    /// Sort `gaps` and join any that overlap or touch.
    fn normalise(mut gaps: Vec<Gap>) -> Vec<Gap> {
        gaps.sort_by_key(|g| (g.floor, g.until));
        let mut out: Vec<Gap> = Vec::with_capacity(gaps.len());
        for g in gaps {
            match out.last_mut() {
                Some(last) if g.floor <= last.until.saturating_add(1) => {
                    last.until = last.until.max(g.until);
                }
                _ => out.push(g),
            }
        }
        out
    }

    /// Forget what is older than [`GAP_MAX_AGE_SECS`], then, while there are
    /// more than [`MAX_GAPS_PER_RELAY`], merge the two nearest neighbours.
    /// `gaps` must be normalised.
    fn bound_gaps(gaps: Vec<Gap>, now: u64) -> Vec<Gap> {
        let oldest = now.saturating_sub(GAP_MAX_AGE_SECS);
        let mut gaps: Vec<Gap> = gaps
            .into_iter()
            .filter(|g| g.until >= oldest)
            .map(|g| Gap {
                floor: g.floor.max(oldest),
                until: g.until,
            })
            .collect();
        while gaps.len() > MAX_GAPS_PER_RELAY {
            let i = (0..gaps.len() - 1)
                .min_by_key(|&i| gaps[i + 1].floor - gaps[i].until)
                .expect("at least two gaps");
            gaps[i].until = gaps[i + 1].until;
            gaps.remove(i + 1);
        }
        gaps
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_window<S, E>(
        ws: &mut S,
        filter: &Filter,
        owed: &Owed,
        out: &mut Vec<NostrEvent>,
        progress: &mut WindowProgress,
        signer: Option<&dyn crate::signer::MachineSigner>,
        url: &str,
    ) -> Result<(), String>
    where
        S: futures_util::Stream<Item = Result<Message, E>>
            + futures_util::Sink<Message, Error = E>
            + Unpin,
    {
        let mut spent = Spent::default();
        let mut seen = std::collections::HashSet::new();
        let newest_pages = if owed.gaps.is_empty() {
            MAX_PAGES_PER_QUERY
        } else {
            NEWEST_PAGES_WITH_GAP
        };
        read_down(
            ws,
            filter,
            filter.since,
            filter.until,
            newest_pages,
            &mut spent,
            &mut seen,
            out,
            &mut progress.newest,
            &mut progress.floods,
            signer,
            url,
        )
        .await?;
        // Still owed, less what the newest read covered. Newest first, but
        // stretches before single seconds: a flooded second mostly stays
        // flooded, and must not take every page from the stretches below.
        let (since, until) = bounds(filter);
        let owed = owed.for_window(since, until);
        let mut owed = normalise(take_read(owed, since, until, progress.newest));
        owed.sort_by_key(|g| (g.floor == g.until, std::cmp::Reverse(g.until)));
        for g in owed {
            let left = MAX_PAGES_PER_QUERY.saturating_sub(spent.pages);
            if left == 0 || spent.exhausted() {
                break;
            }
            progress.backfill.push((g, ReadEnd::At(g.until)));
            let (_, end) = progress.backfill.last_mut().expect("just pushed");
            // The newest read already reached this relay: a backfill
            // failure only leaves the stretch owed.
            let _ = read_down(
                ws,
                filter,
                Some(g.floor),
                Some(g.until),
                left,
                &mut spent,
                &mut seen,
                out,
                end,
                &mut progress.floods,
                signer,
                url,
            )
            .await;
        }
        Ok(())
    }

    /// What a relay owes after a read, and whether that read covered the
    /// window in full. What it owed for the window (see
    /// [`Owed::for_window`]) less every stretch a read covered, plus each
    /// flooded second; the window is complete for this relay only when none
    /// of that lies inside it. A read that never happened (an unreachable
    /// relay) covers nothing, so the whole window stays owed. The gaps are
    /// bounded (see [`bound_gaps`]).
    fn settle(before: &Owed, filter: &Filter, progress: &WindowProgress, now: u64) -> (Owed, bool) {
        let (since, until) = bounds(filter);
        let mut owed = take_read(
            before.for_window(since, until),
            since,
            until,
            progress.newest,
        );
        for (g, end) in &progress.backfill {
            owed = take_read(owed, g.floor, g.until, *end);
        }
        owed.extend(progress.floods.iter().map(|&t| Gap { floor: t, until: t }));
        let owed = normalise(owed);
        let complete = !owed.iter().any(|g| g.floor <= until && g.until >= since);
        let oldest = now.saturating_sub(GAP_MAX_AGE_SECS);
        let known = match before.known {
            Some(k) => Gap {
                floor: k.floor.min(since),
                until: k.until.max(until),
            },
            None => Gap {
                floor: since,
                until,
            },
        };
        let known = (known.until >= oldest).then_some(Gap {
            floor: known.floor.max(oldest),
            until: known.until,
        });
        let after = Owed {
            known,
            gaps: bound_gaps(owed, now),
        };
        (after, complete)
    }

    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|t| t.as_secs())
            .unwrap_or(0)
    }

    /// The pure publish verdict, factored out of `publish_one` so the one
    /// decision that matters is testable without a live socket. `waited` is the
    /// OK wait: `None` = the deadline passed, `Some(None)` = the stream ended
    /// with no matching OK, `Some(Some(accepted))` = the relay answered.
    ///
    /// A **timeout** stays `Ok`: the frame was written to a socket the relay is
    /// still holding open, and plenty of relays simply do not send OKs
    /// promptly. A **closed stream** is `Failed`: the relay accepted the TCP/TLS
    /// connection and then dropped it, or the buffered write failed after
    /// `send` returned — "the bytes were sent" is not true there, and reporting
    /// it as delivered is how a STATUS the guardian never received, an
    /// `exec.allow` that never reached the inbox and a never-published audit
    /// event all become indistinguishable from success.
    fn publish_outcome(waited: Option<Option<bool>>) -> PublishOutcome {
        match waited {
            Some(Some(true)) | None => PublishOutcome::Ok,
            Some(Some(false)) => PublishOutcome::Failed("rejected by relay".into()),
            Some(None) => PublishOutcome::Failed("relay closed the socket before the OK".into()),
        }
    }

    /// Render a [`Filter`] as a NIP-01 filter object (omitting empty fields).
    fn filter_to_json(f: &Filter) -> Value {
        let mut m = serde_json::Map::new();
        if !f.kinds.is_empty() {
            m.insert("kinds".into(), json!(f.kinds));
        }
        if !f.authors.is_empty() {
            let hex: Vec<String> = f.authors.iter().map(|a| a.to_hex()).collect();
            m.insert("authors".into(), json!(hex));
        }
        if !f.p_tags.is_empty() {
            let hex: Vec<String> = f.p_tags.iter().map(|p| p.to_hex()).collect();
            m.insert("#p".into(), json!(hex));
        }
        if let Some(since) = f.since {
            m.insert("since".into(), json!(since));
        }
        if let Some(until) = f.until {
            m.insert("until".into(), json!(until));
        }
        if let Some(limit) = f.limit {
            m.insert("limit".into(), json!(limit));
        }
        Value::Object(m)
    }

    /// `["REQ", subid, filter]` client message.
    fn req_message(sub_id: &str, f: &Filter) -> String {
        json!(["REQ", sub_id, filter_to_json(f)]).to_string()
    }

    /// `["EVENT", event]` client publish message.
    fn event_message(ev: &NostrEvent) -> String {
        json!(["EVENT", ev]).to_string()
    }

    /// `["CLOSE", subid]` client message.
    fn close_message(sub_id: &str) -> String {
        json!(["CLOSE", sub_id]).to_string()
    }

    /// The relay->client messages Charter acts on.
    #[derive(Debug, PartialEq, Eq)]
    enum RelayMsg {
        Event(String, Box<NostrEvent>),
        Eose(String),
        /// `["OK", id, accepted, msg]`
        Ok(String, bool, String),
        Auth(String),
        Closed(String, String),
        /// NOTICE / CLOSED / anything else.
        Other,
    }

    /// Parse a relay text frame into a [`RelayMsg`] (None if not valid JSON / not
    /// an array / unknown shape that we can't act on).
    fn parse_relay_message(text: &str) -> Option<RelayMsg> {
        let v: Value = serde_json::from_str(text).ok()?;
        let arr = v.as_array()?;
        match arr.first()?.as_str()? {
            "EVENT" => {
                let sub = arr.get(1)?.as_str()?.to_string();
                let ev: NostrEvent = serde_json::from_value(arr.get(2)?.clone()).ok()?;
                Some(RelayMsg::Event(sub, Box::new(ev)))
            }
            "EOSE" => Some(RelayMsg::Eose(arr.get(1)?.as_str()?.to_string())),
            "OK" => {
                let id = arr.get(1)?.as_str()?.to_string();
                let accepted = arr.get(2)?.as_bool()?;
                Some(RelayMsg::Ok(
                    id,
                    accepted,
                    arr.get(3).and_then(Value::as_str).unwrap_or("").into(),
                ))
            }
            "AUTH" => Some(RelayMsg::Auth(arr.get(1)?.as_str()?.into())),
            "CLOSED" => Some(RelayMsg::Closed(
                arr.get(1)?.as_str()?.into(),
                arr.get(2)?.as_str()?.into(),
            )),
            _ => Some(RelayMsg::Other),
        }
    }

    /// Real multi-relay websocket transport. `timeout` bounds each connect +
    /// each EOSE/OK wait so a slow or hostile relay can never hang the broker.
    #[derive(Clone)]
    pub struct RealRelayTransport {
        timeout: Duration,
        auth_signer: Option<std::sync::Arc<dyn crate::signer::MachineSigner>>,
        /// Each relay's outstanding [`Gap`]s per window shape, in memory: a
        /// restart begins again from the caller's `since`, which the caller
        /// keeps no later than [`RelayTransport::owed_floor`].
        gaps: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Owed>>>,
    }
    impl Default for RealRelayTransport {
        fn default() -> Self {
            Self::with_timeout(Duration::from_secs(8))
        }
    }

    /// The key a relay's gap is kept under: the relay and what is asked of it.
    fn gap_key(url: &str, f: &Filter) -> String {
        let authors: Vec<String> = f.authors.iter().map(|a| a.to_hex()).collect();
        let p: Vec<String> = f.p_tags.iter().map(|a| a.to_hex()).collect();
        format!("{url}|{:?}|{authors:?}|{p:?}", f.kinds)
    }

    impl RealRelayTransport {
        /// Override the per-relay IO timeout.
        pub fn with_timeout(timeout: Duration) -> Self {
            Self {
                timeout,
                auth_signer: None,
                gaps: Default::default(),
            }
        }

        pub fn with_auth_signer(
            mut self,
            signer: std::sync::Arc<dyn crate::signer::MachineSigner>,
        ) -> Self {
            self.auth_signer = Some(signer);
            self
        }

        /// Open one socket: refuse the URL outright unless it is `wss://` (or
        /// the insecure opt-in is set), then connect under the message/frame
        /// ceiling of [`ws_config`]. `Err` carries a reason for the caller to
        /// report — it is never swallowed.
        async fn connect_one(&self, url: &RelayUrl) -> Result<Ws, String> {
            if !relay_url_allowed(url, insecure_relays_allowed()) {
                return Err(format!(
                    "refusing a non-wss relay url (set {ALLOW_INSECURE_RELAY_ENV}=1 to allow it)"
                ));
            }
            match tokio::time::timeout(
                self.timeout,
                connect_async_with_config(url, Some(ws_config()), false),
            )
            .await
            {
                Ok(Ok((ws, _))) => Ok(ws),
                Ok(Err(e)) => Err(format!("connect: {e}")),
                Err(_) => Err("connect timeout".into()),
            }
        }

        async fn publish_one(&self, url: &RelayUrl, ev: &NostrEvent) -> PublishOutcome {
            let mut ws = match self.connect_one(url).await {
                Ok(ws) => ws,
                Err(e) => return PublishOutcome::Failed(e),
            };
            let outcome = self.publish_socket(&mut ws, url, ev).await;
            let _ = ws.close(None).await;
            outcome
        }

        async fn publish_socket<S, E>(
            &self,
            ws: &mut S,
            url: &str,
            ev: &NostrEvent,
        ) -> PublishOutcome
        where
            S: futures_util::Stream<Item = Result<Message, E>>
                + futures_util::Sink<Message, Error = E>
                + Unpin,
        {
            if ws.send(Message::text(event_message(ev))).await.is_err() {
                return PublishOutcome::Failed("could not send event".into());
            }
            // Wait for the matching OK. See `publish_outcome` for why a timeout
            // is delivered and a closed socket is not.
            let id_hex = ev.id.to_hex();
            let mut auth_id = None;
            let mut auth_required = false;
            let mut auth_accepted = false;
            let waited = tokio::time::timeout(self.timeout, async {
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(t) = msg {
                        match parse_relay_message(t.as_str()) {
                            Some(RelayMsg::Auth(challenge)) if auth_id.is_none() => {
                                if let Some(signer) = self.auth_signer.as_deref() {
                                    let proof = match crate::relay_auth::auth_event(
                                        signer,
                                        url,
                                        &challenge,
                                        unix_now(),
                                    ) {
                                        Ok(proof) => proof,
                                        Err(_) => return Some(false),
                                    };
                                    auth_id = Some(proof.id.to_hex());
                                    if ws
                                        .send(Message::text(json!(["AUTH", proof]).to_string()))
                                        .await
                                        .is_err()
                                    {
                                        return Some(false);
                                    }
                                }
                            }
                            Some(RelayMsg::Ok(id, accepted, _))
                                if !auth_accepted && auth_id.as_deref() == Some(&id) =>
                            {
                                auth_accepted = accepted;
                                if !accepted
                                    || ws.send(Message::text(event_message(ev))).await.is_err()
                                {
                                    return Some(false);
                                }
                            }
                            Some(RelayMsg::Ok(id, accepted, reason)) if id == id_hex => {
                                if !accepted
                                    && reason.starts_with("auth-required:")
                                    && self.auth_signer.is_some()
                                    && !auth_accepted
                                {
                                    auth_required = true;
                                    continue;
                                }
                                return Some(accepted);
                            }
                            _ => {}
                        }
                    }
                }
                None
            })
            .await;
            if waited.is_err() && (auth_required || auth_id.is_some()) {
                PublishOutcome::Failed("relay authentication/publish did not complete".into())
            } else {
                publish_outcome(waited.ok())
            }
        }

        /// Query one relay. `Err(Unreachable)` means we never got as far as a
        /// subscription (refused url / connect failure / the `REQ` would not
        /// send); `Ok(vec![])` means the relay was reached and served nothing.
        /// Collapsing the two — as this used to — is what made a dead relay set
        /// indistinguishable from a quiet guardian.
        async fn query_one(
            &self,
            url: &RelayUrl,
            filter: &Filter,
        ) -> Result<Vec<NostrEvent>, RelayIoError> {
            let mut ws = self
                .connect_one(url)
                .await
                .map_err(|e| RelayIoError::Unreachable(format!("{url}: {e}")))?;
            let mut out = Vec::new();
            let mut end = ReadEnd::Done;
            let result = tokio::time::timeout(
                self.timeout,
                read_down(
                    &mut ws,
                    filter,
                    filter.since,
                    filter.until,
                    MAX_PAGES_PER_QUERY,
                    &mut Spent::default(),
                    &mut Default::default(),
                    &mut out,
                    &mut end,
                    &mut Vec::new(),
                    self.auth_signer.as_deref(),
                    url,
                ),
            )
            .await;
            let _ = ws.close(None).await;
            match result {
                Ok(Ok(())) => Ok(out),
                Ok(Err(e)) => Err(RelayIoError::Unreachable(format!("{url}: {e}"))),
                Err(_) if !out.is_empty() => Ok(out),
                Err(_) => Err(RelayIoError::Unreachable(format!("{url}: query timed out"))),
            }
        }
    }

    /// One relay's part of a [`RelayTransport::query_window`] read.
    #[derive(Debug, Default)]
    struct RelayWindow {
        events: Vec<NostrEvent>,
        complete: bool,
        floods: Vec<u64>,
    }

    impl RealRelayTransport {
        /// [`Self::query_one`] for a window: resumes this relay's gaps, and
        /// says whether this read covered the whole window.
        async fn window_one(
            &self,
            url: &RelayUrl,
            filter: &Filter,
        ) -> Result<RelayWindow, RelayIoError> {
            let key = gap_key(url, filter);
            let owed = self
                .gaps
                .lock()
                .expect("gaps lock")
                .get(&key)
                .cloned()
                .unwrap_or_default();
            let mut progress = WindowProgress::new(filter);
            // Whatever happens below, what this relay did not read of the
            // window stays owed: an unreachable relay is asked for this
            // stretch when it is back, whatever another relay said.
            let owe = |progress: &WindowProgress| {
                let (next, complete) = settle(&owed, filter, progress, unix_now());
                self.gaps
                    .lock()
                    .expect("gaps lock")
                    .insert(key.clone(), next);
                complete
            };
            let mut ws = match self.connect_one(url).await {
                Ok(ws) => ws,
                Err(e) => {
                    owe(&progress);
                    return Err(RelayIoError::Unreachable(format!("{url}: {e}")));
                }
            };
            let mut out = Vec::new();
            let result = tokio::time::timeout(
                self.timeout,
                read_window(
                    &mut ws,
                    filter,
                    &owed,
                    &mut out,
                    &mut progress,
                    self.auth_signer.as_deref(),
                    url,
                ),
            )
            .await;
            let _ = ws.close(None).await;
            let complete = owe(&progress);
            match result {
                Ok(Err(e)) => return Err(RelayIoError::Unreachable(format!("{url}: {e}"))),
                Err(_) if out.is_empty() => {
                    return Err(RelayIoError::Unreachable(format!("{url}: query timed out")))
                }
                _ => {}
            }
            Ok(RelayWindow {
                events: out,
                complete,
                floods: progress.floods,
            })
        }
    }

    /// Fold per-relay window reads: events deduplicated by id, the window
    /// covered when ANY relay read all of it, and every flooded second by
    /// relay. One good relay is enough; a dead, flooded or lying one only
    /// keeps its own gaps.
    fn fold_window(
        relays: &[RelayUrl],
        results: Vec<Result<RelayWindow, RelayIoError>>,
    ) -> Result<WindowRead, RelayIoError> {
        let mut seen = std::collections::HashSet::new();
        let mut read = WindowRead {
            complete: relays.is_empty(),
            ..WindowRead::default()
        };
        let mut why = Vec::new();
        for (url, r) in relays.iter().zip(results) {
            match r {
                Ok(w) => {
                    read.complete |= w.complete;
                    read.events
                        .extend(w.events.into_iter().filter(|e| seen.insert(e.id)));
                    read.flooded
                        .extend(w.floods.into_iter().map(|t| (url.clone(), t)));
                }
                Err(RelayIoError::Unreachable(e)) => why.push(e),
            }
        }
        if !relays.is_empty() && why.len() == relays.len() {
            return Err(RelayIoError::Unreachable(format!(
                "no relay reachable ({} tried): {}",
                relays.len(),
                why.join("; ")
            )));
        }
        Ok(read)
    }

    #[async_trait]
    impl RelayTransport for RealRelayTransport {
        async fn publish(
            &self,
            relays: &[RelayUrl],
            ev: NostrEvent,
        ) -> Vec<(RelayUrl, PublishOutcome)> {
            // Start every relay together: a dead first endpoint must not hold
            // back delivery to healthy ones for its entire timeout.
            join_all(
                relays
                    .iter()
                    .map(|r| async { (r.clone(), self.publish_one(r, &ev).await) }),
            )
            .await
        }

        async fn query(
            &self,
            relays: &[RelayUrl],
            filter: Filter,
        ) -> Result<Vec<NostrEvent>, RelayIoError> {
            let mut seen = Vec::new();
            let mut out = Vec::new();
            let mut reached = 0usize;
            let mut why: Vec<String> = Vec::new();
            let results = join_all(relays.iter().map(|r| self.query_one(r, &filter))).await;
            for result in results {
                match result {
                    Ok(events) => {
                        reached += 1;
                        for ev in events {
                            if !seen.contains(&ev.id) {
                                seen.push(ev.id);
                                out.push(ev);
                            }
                        }
                    }
                    Err(RelayIoError::Unreachable(e)) => why.push(e),
                }
            }
            // EVERY relay failed before serving anything: that is a broken relay
            // set, not a quiet guardian, and the caller must be able to tell.
            // An EMPTY relay list keeps the old `Ok(vec![])` — there is nothing
            // to be unreachable, and callers pass one on purpose.
            if reached == 0 && !relays.is_empty() {
                return Err(RelayIoError::Unreachable(format!(
                    "no relay reachable ({} tried): {}",
                    relays.len(),
                    why.join("; ")
                )));
            }
            if let Some(limit) = filter.limit {
                out.truncate(limit);
            }
            Ok(out)
        }

        async fn query_window(
            &self,
            relays: &[RelayUrl],
            filter: Filter,
        ) -> Result<WindowRead, RelayIoError> {
            let results = join_all(relays.iter().map(|r| self.window_one(r, &filter))).await;
            fold_window(relays, results)
        }

        fn owed_floor(&self) -> Option<u64> {
            self.gaps
                .lock()
                .expect("gaps lock")
                .values()
                .flat_map(|owed| owed.gaps.iter().map(|g| g.floor))
                .min()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use charter_primitives::{EventId, PubKey, Sig};

        struct TestSocket {
            frames: std::collections::VecDeque<Result<Message, ()>>,
            sent: Vec<Message>,
            allow_auth: bool,
        }
        impl TestSocket {
            fn new(frames: Vec<Result<Message, ()>>) -> Self {
                Self {
                    frames: frames.into(),
                    sent: Vec::new(),
                    allow_auth: true,
                }
            }
        }
        impl futures_util::Stream for TestSocket {
            type Item = Result<Message, ()>;
            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                std::task::Poll::Ready(self.frames.pop_front())
            }
        }
        impl futures_util::Sink<Message> for TestSocket {
            type Error = ();
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn start_send(mut self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), ()> {
                // Emulate the relay's OK only after receiving the proof.
                if let Message::Text(text) = &item {
                    let frame: Value = serde_json::from_str(text).unwrap();
                    if frame[0] == "AUTH" {
                        let allowed = self.allow_auth;
                        self.frames.push_back(Ok(Message::text(
                            json!([
                                "OK",
                                frame[1]["id"],
                                allowed,
                                if allowed {
                                    ""
                                } else {
                                    "restricted: key is not allowlisted"
                                }
                            ])
                            .to_string(),
                        )));
                        self.frames
                            .push_back(Ok(Message::text(format!(r#"["EOSE","{SUB_ID}"]"#))));
                    } else if frame[0] == "EVENT" {
                        let authenticated = self
                            .sent
                            .iter()
                            .any(|m| m.to_text().is_ok_and(|s| s.starts_with("[\"AUTH\"")));
                        self.frames.push_back(Ok(Message::text(
                            json!([
                                "OK",
                                frame[1]["id"],
                                authenticated,
                                if authenticated {
                                    ""
                                } else {
                                    "auth-required: private"
                                }
                            ])
                            .to_string(),
                        )));
                    }
                }
                self.sent.push(item);
                Ok(())
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        #[tokio::test]
        async fn a_private_relay_authenticates_the_machine_and_retries_the_read() {
            use crate::signer::{MachineSigner, SeedSigner};
            let signer = SeedSigner::from_seed(9);
            let mut ws = TestSocket::new(vec![
                Ok(Message::text(r#"["AUTH","private-challenge"]"#)),
                Ok(Message::text(format!(
                    r#"["CLOSED","{SUB_ID}","auth-required: private"]"#
                ))),
            ]);
            read_events(
                &mut ws,
                &Filter::default(),
                &mut Vec::new(),
                Some(&signer),
                "wss://private.example",
            )
            .await
            .unwrap();
            let auth: Value = serde_json::from_str(ws.sent[0].to_text().unwrap()).unwrap();
            assert_eq!(auth[0], "AUTH");
            assert_eq!(auth[1]["pubkey"], signer.pubkey().to_hex());
            assert_eq!(auth[1]["kind"], 22242);
            let retried: Value = serde_json::from_str(ws.sent[1].to_text().unwrap()).unwrap();
            assert_eq!(retried[0], "REQ");
        }

        #[tokio::test]
        async fn an_optional_auth_challenge_does_not_make_a_public_empty_read_fail() {
            let signer = crate::signer::SeedSigner::from_seed(9);
            let mut ws = TestSocket::new(vec![
                Ok(Message::text(r#"["AUTH","optional-challenge"]"#)),
                Ok(Message::text(format!(r#"["EOSE","{SUB_ID}"]"#))),
            ]);
            read_events(
                &mut ws,
                &Filter::default(),
                &mut Vec::new(),
                Some(&signer),
                "wss://public.example",
            )
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn authenticated_publish_keeps_the_ephemeral_wrap_author() {
            use crate::signer::{MachineSigner, SeedSigner};
            let signer = std::sync::Arc::new(SeedSigner::from_seed(9));
            let transport = RealRelayTransport::default().with_auth_signer(signer.clone());
            let mut ws =
                TestSocket::new(vec![Ok(Message::text(r#"["AUTH","private-challenge"]"#))]);
            let event = sample_event();
            assert_eq!(
                transport
                    .publish_socket(&mut ws, "wss://private.example", &event)
                    .await,
                PublishOutcome::Ok
            );
            let sent: Vec<Value> = ws
                .sent
                .iter()
                .map(|m| serde_json::from_str(m.to_text().unwrap()).unwrap())
                .collect();
            let auth = sent.iter().find(|m| m[0] == "AUTH").unwrap();
            assert_eq!(auth[1]["pubkey"], signer.pubkey().to_hex());
            let wraps: Vec<_> = sent.iter().filter(|m| m[0] == "EVENT").collect();
            assert_eq!(wraps.len(), 2, "publish is retried after authentication");
            assert!(wraps
                .iter()
                .all(|m| m[1]["pubkey"] == event.pubkey.to_hex()));
        }

        #[tokio::test]
        async fn a_closed_subscription_without_eose_is_not_an_empty_success() {
            let mut ws = TestSocket::new(Vec::new());
            let error = read_events(
                &mut ws,
                &Filter::default(),
                &mut Vec::new(),
                None,
                "wss://relay.example",
            )
            .await
            .unwrap_err();
            assert!(error.contains("closed before completing"));
        }

        #[tokio::test]
        async fn a_rejected_authentication_cannot_look_like_delivery_or_a_quiet_read() {
            let signer = std::sync::Arc::new(crate::signer::SeedSigner::from_seed(9));
            let frames = || vec![Ok(Message::text(r#"["AUTH","private-challenge"]"#))];
            let mut ws = TestSocket::new(frames());
            ws.allow_auth = false;
            let error = read_events(
                &mut ws,
                &Filter::default(),
                &mut Vec::new(),
                Some(signer.as_ref()),
                "wss://private.example",
            )
            .await
            .unwrap_err();
            assert!(error.contains("restricted:"));

            let mut ws = TestSocket::new(frames());
            ws.allow_auth = false;
            let transport = RealRelayTransport::default().with_auth_signer(signer);
            assert!(matches!(
                transport
                    .publish_socket(&mut ws, "wss://private.example", &sample_event())
                    .await,
                PublishOutcome::Failed(_)
            ));
        }

        #[tokio::test]
        async fn an_auth_refusal_is_unreachable_not_a_quiet_guardian() {
            let mut ws = TestSocket::new(vec![Ok(Message::text(format!(
                r#"["CLOSED","{SUB_ID}","auth-required: private"]"#
            )))]);
            let error = read_events(
                &mut ws,
                &Filter::default(),
                &mut Vec::new(),
                None,
                "wss://private.example",
            )
            .await
            .unwrap_err();
            assert!(error.contains("auth-required"));
        }

        fn sample_event() -> NostrEvent {
            NostrEvent {
                id: EventId::from_hex(&"ab".repeat(32)).unwrap(),
                pubkey: PubKey::from_hex(&"cd".repeat(32)).unwrap(),
                created_at: 1_700_000_000,
                kind: 31112,
                tags: vec![vec!["p".into(), "ef".repeat(32)]],
                content: "ciphertext".into(),
                sig: Sig::from_hex(&"12".repeat(64)).unwrap(),
            }
        }

        #[test]
        fn req_message_carries_filter_fields() {
            let f = Filter {
                kinds: vec![1059, 31112],
                authors: vec![PubKey::from_hex(&"cd".repeat(32)).unwrap()],
                p_tags: vec![PubKey::from_hex(&"ef".repeat(32)).unwrap()],
                since: Some(42),
                until: Some(99),
                limit: Some(10),
            };
            let v: Value = serde_json::from_str(&req_message("charter", &f)).unwrap();
            assert_eq!(v[2]["until"], 99);
            assert_eq!(v[0], "REQ");
            assert_eq!(v[1], "charter");
            assert_eq!(v[2]["kinds"], json!([1059, 31112]));
            assert_eq!(v[2]["authors"][0], "cd".repeat(32));
            assert_eq!(v[2]["#p"][0], "ef".repeat(32));
            assert_eq!(v[2]["since"], 42);
            assert_eq!(v[2]["limit"], 10);
        }

        #[test]
        fn empty_filter_omits_fields() {
            let v: Value =
                serde_json::from_str(&req_message("charter", &Filter::default())).unwrap();
            assert!(v[2].as_object().unwrap().is_empty());
        }

        #[test]
        fn event_message_roundtrips_through_parse() {
            let ev = sample_event();
            let wire = event_message(&ev);
            let v: Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(v[0], "EVENT");
            // A relay echoing this back as ["EVENT", sub, ev] parses to our event.
            let echoed = json!(["EVENT", "charter", v[1]]).to_string();
            match parse_relay_message(&echoed).unwrap() {
                RelayMsg::Event(sub, got) => {
                    assert_eq!(sub, "charter");
                    assert_eq!(*got, ev);
                }
                other => panic!("expected Event, got {other:?}"),
            }
        }

        #[test]
        fn parse_eose_ok_and_notice() {
            assert_eq!(
                parse_relay_message(r#"["EOSE","charter"]"#),
                Some(RelayMsg::Eose("charter".into()))
            );
            assert_eq!(
                parse_relay_message(r#"["OK","abcd",true,""]"#),
                Some(RelayMsg::Ok("abcd".into(), true, "".into()))
            );
            assert_eq!(
                parse_relay_message(r#"["OK","abcd",false,"invalid: bad sig"]"#),
                Some(RelayMsg::Ok(
                    "abcd".into(),
                    false,
                    "invalid: bad sig".into()
                ))
            );
            assert_eq!(
                parse_relay_message(r#"["NOTICE","hi"]"#),
                Some(RelayMsg::Other)
            );
            assert_eq!(parse_relay_message("not json"), None);
            assert_eq!(parse_relay_message(r#"{"not":"array"}"#), None);
        }

        #[test]
        fn close_message_shape() {
            let v: Value = serde_json::from_str(&close_message("charter")).unwrap();
            assert_eq!(v, json!(["CLOSE", "charter"]));
        }

        #[test]
        fn accept_event_drops_events_not_matching_the_filter() {
            // The query REQ pins one kind. An event of that kind is accepted; an
            // event of another kind (a hostile relay ignoring our REQ) is dropped
            // BEFORE it is buffered/deserialized-further — Fix 1(a).
            let filter = Filter {
                kinds: vec![31112],
                ..Default::default()
            };
            let mut matching = sample_event();
            matching.kind = 31112;
            let mut wrong_kind = sample_event();
            wrong_kind.kind = 1; // not in the filter
            assert!(
                accept_event(&filter, &matching, 0, 0),
                "an event matching the REQ filter is accepted"
            );
            assert!(
                !accept_event(&filter, &wrong_kind, 0, 0),
                "an event the relay served that does not match the REQ is dropped"
            );
        }

        #[test]
        fn accept_event_enforces_the_hard_cap() {
            // An empty filter matches everything, so only the cap can bound it —
            // Fix 1(b). Events are accepted while fewer than the ceiling are
            // already buffered, then refused, so a flood cannot grow the buffer
            // without bound.
            let filter = Filter::default();
            let ev = sample_event();
            assert!(accept_event(&filter, &ev, 0, 0));
            assert!(
                accept_event(&filter, &ev, MAX_EVENTS_PER_QUERY - 1, 0),
                "the last slot under the ceiling is accepted"
            );
            assert!(
                !accept_event(&filter, &ev, MAX_EVENTS_PER_QUERY, 0),
                "at the ceiling, further events are refused"
            );
            assert!(
                !accept_event(&filter, &ev, MAX_EVENTS_PER_QUERY + 1, 0),
                "past the ceiling, further events are refused"
            );
        }

        // ---- G2: the byte budget -----------------------------------------

        #[test]
        fn accept_event_enforces_the_cumulative_byte_budget() {
            // The event COUNT is nowhere near its ceiling here; only the byte
            // budget can refuse these. A hostile relay streaming a handful of
            // multi-MB events is the case the count ceiling never saw.
            let filter = Filter::default();
            let mut fat = sample_event();
            fat.content = "x".repeat(MAX_BYTES_PER_QUERY / 4);
            let weight = event_weight(&fat);
            assert!(accept_event(&filter, &fat, 0, 0));
            assert!(
                accept_event(&filter, &fat, 3, MAX_BYTES_PER_QUERY - weight),
                "the last event that exactly fills the budget is accepted"
            );
            assert!(
                !accept_event(&filter, &fat, 3, MAX_BYTES_PER_QUERY - weight + 1),
                "one byte over the budget and the event is refused"
            );
            assert!(
                !accept_event(&filter, &fat, 4, MAX_BYTES_PER_QUERY),
                "at the budget, further events are refused however few were counted"
            );
        }

        #[test]
        fn event_weight_counts_content_and_tags() {
            let mut ev = sample_event();
            ev.content = "abcd".into();
            ev.tags = vec![vec!["p".into(), "xy".into()]];
            assert_eq!(event_weight(&ev), 4 + 1 + 2);
        }

        #[test]
        fn ws_config_caps_message_and_frame_size() {
            // Left at tungstenite's defaults this is 64 MiB / 16 MiB — buffered
            // by the library before any of our accounting can run.
            let cfg = ws_config();
            assert_eq!(cfg.max_message_size, Some(MAX_WS_FRAME_BYTES));
            assert_eq!(cfg.max_frame_size, Some(MAX_WS_FRAME_BYTES));
            // ...and tighter than what the library would have used.
            let library_default = WebSocketConfig::default();
            assert!(
                cfg.max_message_size < library_default.max_message_size,
                "the ceiling must be tighter than tungstenite's 64 MiB default"
            );
        }

        #[test]
        fn only_wss_urls_are_connected_to_unless_opted_in() {
            assert!(relay_url_allowed("wss://relay.example", false));
            assert!(relay_url_allowed("WSS://relay.example", false));
            assert!(
                relay_url_allowed("  wss://relay.example  ", false),
                "surrounding whitespace is not a downgrade"
            );
            assert!(
                !relay_url_allowed("ws://relay.example", false),
                "a plaintext relay is refused in production"
            );
            assert!(
                !relay_url_allowed("http://relay.example", false),
                "a non-websocket scheme is refused"
            );
            assert!(!relay_url_allowed("wss:/relay.example", false));
            assert!(!relay_url_allowed("", false));
            assert!(
                relay_url_allowed("ws://127.0.0.1:7777", true),
                "the explicit opt-in allows a local test relay"
            );
            assert!(
                !relay_url_allowed("http://relay.example", true),
                "the opt-in is for ws://, not for anything at all"
            );
        }

        // ---- B5: the publish verdict -------------------------------------

        #[test]
        fn a_closed_socket_is_not_a_delivered_publish() {
            // `Some(None)`: the relay took the connection and then dropped it
            // without an OK. Reported as delivered, this is a STATUS the
            // guardian never receives that nothing anywhere records as lost.
            assert_eq!(
                publish_outcome(Some(None)),
                PublishOutcome::Failed("relay closed the socket before the OK".into())
            );
        }

        #[test]
        fn a_timeout_is_still_a_delivered_publish() {
            // The frame was written to a socket the relay is still holding
            // open; many relays simply do not OK promptly.
            assert_eq!(publish_outcome(None), PublishOutcome::Ok);
        }

        #[test]
        fn an_explicit_ok_and_an_explicit_rejection_are_unchanged() {
            assert_eq!(publish_outcome(Some(Some(true))), PublishOutcome::Ok);
            assert_eq!(
                publish_outcome(Some(Some(false))),
                PublishOutcome::Failed("rejected by relay".into())
            );
        }

        // ---- M1: one bad frame does not end the query ----------------------

        fn event_frame(ev: &NostrEvent) -> Message {
            let v = serde_json::json!(["EVENT", SUB_ID, serde_json::to_value(ev).unwrap()]);
            Message::text(v.to_string())
        }

        #[tokio::test]
        async fn an_oversize_or_undecodable_frame_is_skipped_and_the_read_goes_on() {
            let ev = sample_event();
            let filter = Filter {
                kinds: vec![ev.kind],
                ..Filter::default()
            };
            assert!(filter.matches(&ev));
            // A well-formed, filter-matching event — only too big to use.
            let mut big = sample_event();
            big.content = "x".repeat(MAX_WS_MESSAGE_BYTES + 1);
            let oversize = event_frame(&big);
            let frames: Vec<Result<Message, ()>> = vec![
                Ok(oversize),
                Ok(Message::text("not json at all")),
                Ok(Message::binary(vec![0u8; 16])),
                Ok(event_frame(&ev)),
                Ok(Message::text(format!(r#"["EOSE","{SUB_ID}"]"#))),
                Ok(event_frame(&ev)),
            ];
            let mut stream = TestSocket::new(frames);
            let mut out = Vec::new();
            read_events(&mut stream, &filter, &mut out, None, "wss://relay.example")
                .await
                .unwrap();
            assert_eq!(
                out,
                vec![ev],
                "the good event after the junk arrives; EOSE ends it"
            );
        }

        #[tokio::test]
        async fn a_stream_error_still_ends_the_read() {
            let ev = sample_event();
            let filter = Filter {
                kinds: vec![ev.kind],
                ..Filter::default()
            };
            let frames: Vec<Result<Message, ()>> =
                vec![Ok(event_frame(&ev)), Err(()), Ok(event_frame(&ev))];
            let mut stream = TestSocket::new(frames);
            let mut out = Vec::new();
            read_events(&mut stream, &filter, &mut out, None, "wss://relay.example")
                .await
                .unwrap();
            assert_eq!(out.len(), 1);
        }

        fn wrap_at(n: u32, created_at: u64, sub: &str) -> (NostrEvent, Message) {
            let mut ev = sample_event();
            let mut id = [0u8; 32];
            id[..4].copy_from_slice(&n.to_be_bytes());
            ev.id = EventId::from_bytes(id);
            ev.created_at = created_at;
            let frame = Message::text(
                serde_json::json!(["EVENT", sub, serde_json::to_value(&ev).unwrap()]).to_string(),
            );
            (ev, frame)
        }

        /// A relay that answers each REQ from its store, newest first, with
        /// at most `cap` events (and never more than the REQ's `limit`),
        /// then `EOSE`. `honours_until: false` serves the newest regardless.
        struct FakeRelay {
            store: Vec<NostrEvent>,
            cap: usize,
            honours_until: bool,
            frames: std::collections::VecDeque<Result<Message, ()>>,
            reqs: Vec<Value>,
        }
        impl FakeRelay {
            fn new(mut store: Vec<NostrEvent>, cap: usize, honours_until: bool) -> Self {
                store.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
                Self {
                    store,
                    cap,
                    honours_until,
                    frames: Default::default(),
                    reqs: Vec::new(),
                }
            }
        }
        impl futures_util::Stream for FakeRelay {
            type Item = Result<Message, ()>;
            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                std::task::Poll::Ready(self.frames.pop_front())
            }
        }
        impl futures_util::Sink<Message> for FakeRelay {
            type Error = ();
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn start_send(mut self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), ()> {
                let v: Value = serde_json::from_str(item.to_text().unwrap()).unwrap();
                if v[0] != "REQ" {
                    return Ok(());
                }
                let sub = v[1].as_str().unwrap().to_string();
                let f = v[2].clone();
                let since = f["since"].as_u64().unwrap_or(0);
                let until = f["until"].as_u64().filter(|_| self.honours_until);
                let n = f["limit"]
                    .as_u64()
                    .map_or(self.cap, |l| (l as usize).min(self.cap));
                let page: Vec<Message> = self
                    .store
                    .iter()
                    .filter(|e| e.created_at >= since && until.is_none_or(|u| e.created_at <= u))
                    .take(n)
                    .map(|e| Message::text(json!(["EVENT", sub, e]).to_string()))
                    .collect();
                self.frames.extend(page.into_iter().map(Ok));
                self.frames
                    .push_back(Ok(Message::text(json!(["EOSE", sub]).to_string())));
                self.reqs.push(f);
                Ok(())
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), ()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        const SINCE: u64 = 1_000;
        const UNTIL: u64 = 1_000_000;

        fn window() -> Filter {
            Filter {
                since: Some(SINCE),
                until: Some(UNTIL),
                ..Filter::default()
            }
        }

        /// `n` events one second apart, newest at `UNTIL - 1`, ids from `id0`.
        fn events(id0: u32, n: u32, newest: u64) -> Vec<NostrEvent> {
            (0..n)
                .map(|i| wrap_at(id0 + i, newest - u64::from(i), SUB_ID).0)
                .collect()
        }

        /// One poll of one relay through `read_window` + `settle`.
        async fn poll(relay: &mut FakeRelay, owed: &mut Owed) -> (Vec<NostrEvent>, bool) {
            let mut out = Vec::new();
            let mut progress = WindowProgress::new(&window());
            read_window(
                relay,
                &window(),
                owed,
                &mut out,
                &mut progress,
                None,
                "wss://r",
            )
            .await
            .unwrap();
            let (next, complete) = settle(owed, &window(), &progress, UNTIL);
            *owed = next;
            (out, complete)
        }

        #[tokio::test]
        async fn a_relay_capping_pages_at_500_is_read_to_the_end() {
            let all = events(1, 1_200, UNTIL - 1);
            let mut relay = FakeRelay::new(all.clone(), 500, true);
            let mut gap = Owed::default();
            let (got, complete) = poll(&mut relay, &mut gap).await;
            assert!(complete, "the whole window was read");
            assert_eq!(gap.gaps, Vec::new());
            assert_eq!(got.len(), all.len());
            assert!(relay.reqs.iter().all(|f| f["limit"] == PAGE_LIMIT));
            assert!(relay.reqs.len() <= MAX_PAGES_PER_QUERY);
        }

        #[tokio::test]
        async fn a_relay_capping_pages_at_100_is_finished_on_the_next_poll() {
            let all = events(1, 1_200, UNTIL - 1);
            let mut relay = FakeRelay::new(all.clone(), 100, true);
            let mut gap = Owed::default();
            let (first, complete) = poll(&mut relay, &mut gap).await;
            assert!(!complete, "eight pages of 100 cannot cover 1,200");
            assert!(!gap.gaps.is_empty(), "where it stopped is kept");
            let (second, _) = poll(&mut relay, &mut gap).await;
            let mut ids: std::collections::HashSet<EventId> = first.iter().map(|e| e.id).collect();
            ids.extend(second.iter().map(|e| e.id));
            assert_eq!(ids.len(), all.len(), "every event is read across two polls");
        }

        #[tokio::test]
        async fn a_relay_that_ignores_until_is_never_taken_as_read_in_full() {
            let all = events(1, 1_200, UNTIL - 1);
            let mut relay = FakeRelay::new(all, 500, false);
            let mut gap = Owed::default();
            for _ in 0..3 {
                let (_, complete) = poll(&mut relay, &mut gap).await;
                assert!(!complete);
            }
            assert!(relay.reqs.len() <= 3 * MAX_PAGES_PER_QUERY);
            // It does not hold the window open when another relay read it all.
            let relays = ["wss://a".to_string(), "wss://b".to_string()];
            let part = |complete| {
                Ok(RelayWindow {
                    complete,
                    ..RelayWindow::default()
                })
            };
            let read = fold_window(&relays, vec![part(false), part(true)]);
            assert!(read.unwrap().complete);
            let none = fold_window(&relays, vec![part(false), part(false)]);
            assert!(!none.unwrap().complete);
        }

        #[tokio::test]
        async fn five_thousand_junk_wraps_do_not_hide_the_guardians_for_long() {
            let mut store = events(1, 5_000, UNTIL - 1);
            let (clause, _) = wrap_at(9_999_999, UNTIL - 6_000, SUB_ID);
            store.push(clause.clone());
            let mut relay = FakeRelay::new(store, 500, true);
            let mut gap = Owed::default();
            let (first, complete) = poll(&mut relay, &mut gap).await;
            assert!(!complete);
            assert!(!first.contains(&clause));
            let (second, _) = poll(&mut relay, &mut gap).await;
            assert!(second.contains(&clause), "read on the second poll");
        }

        /// 600 junk wraps in the second 5,000, newest first, and an older
        /// wrap at 4,000, on a relay capping pages at 500.
        fn flooded_store(
            guardian_in_the_second: bool,
        ) -> (Vec<NostrEvent>, NostrEvent, NostrEvent) {
            let mut store: Vec<NostrEvent> = (0..600)
                .map(|i| wrap_at(1_000 + i, 5_000, SUB_ID).0)
                .collect();
            // Its id sorts after every junk id: a relay ordering ties by id
            // never serves it in a page of 500.
            let (hidden, _) = wrap_at(9_000, 5_000, SUB_ID);
            if guardian_in_the_second {
                store.push(hidden.clone());
            }
            let (older, _) = wrap_at(9_999, 4_000, SUB_ID);
            store.push(older.clone());
            (store, hidden, older)
        }

        #[tokio::test]
        async fn a_flooded_second_is_stepped_below_but_stays_owed() {
            let (store, hidden, older) = flooded_store(true);
            let mut relay = FakeRelay::new(store, 500, true);
            let mut gaps = Owed::default();
            let (got, complete) = poll(&mut relay, &mut gaps).await;
            assert!(got.contains(&older), "older events are still read");
            assert!(relay.reqs.iter().any(|f| f["until"] == 4_999));
            assert!(!got.contains(&hidden));
            assert!(
                !complete,
                "a second the relay could not serve in full is not read"
            );
            assert_eq!(
                gaps.gaps,
                vec![Gap {
                    floor: 5_000,
                    until: 5_000
                }]
            );
            // Later polls keep it owed.
            for _ in 0..3 {
                relay.reqs.clear();
                let (_, complete) = poll(&mut relay, &mut gaps).await;
                assert!(!complete);
                assert!(gaps.gaps.contains(&Gap {
                    floor: 5_000,
                    until: 5_000
                }));
                assert!(relay.reqs.len() <= MAX_PAGES_PER_QUERY);
            }
        }

        #[tokio::test]
        async fn a_flooded_second_is_read_once_the_relay_serves_it_whole() {
            let (store, hidden, _) = flooded_store(true);
            let mut relay = FakeRelay::new(store, 500, true);
            let mut gaps = Owed::default();
            poll(&mut relay, &mut gaps).await;
            // The relay drops the junk.
            relay
                .store
                .retain(|e| e.created_at != 5_000 || e.id == hidden.id);
            let (got, complete) = poll(&mut relay, &mut gaps).await;
            assert!(got.contains(&hidden));
            assert!(complete);
            assert_eq!(gaps.gaps, Vec::new());
        }

        #[tokio::test]
        async fn a_flooded_relay_keeps_its_gap_when_since_moves_on() {
            let (store, _, _) = flooded_store(false);
            let mut relay = FakeRelay::new(store, 500, true);
            let mut gaps = Owed::default();
            poll(&mut relay, &mut gaps).await;
            // Another relay read everything: the next window starts above
            // the flooded second, which this relay still asks for.
            let later = Filter {
                since: Some(10_000),
                until: Some(UNTIL),
                ..Filter::default()
            };
            relay.reqs.clear();
            let mut out = Vec::new();
            let mut progress = WindowProgress::new(&later);
            read_window(
                &mut relay,
                &later,
                &gaps,
                &mut out,
                &mut progress,
                None,
                "wss://r",
            )
            .await
            .unwrap();
            assert!(relay
                .reqs
                .iter()
                .any(|f| f["since"] == 5_000 && f["until"] == 5_000));
            let (next, complete) = settle(&gaps, &later, &progress, UNTIL);
            assert!(complete, "the new window itself was read");
            assert!(next.gaps.contains(&Gap {
                floor: 5_000,
                until: 5_000
            }));
        }

        #[tokio::test]
        async fn flooded_seconds_do_not_starve_an_older_gap() {
            // Fourteen flooded seconds, each owed, above an older stretch
            // holding the guardian's wrap.
            let mut store = Vec::new();
            let mut gaps = Vec::new();
            for s in 0..14u32 {
                let t = 50_000 + u64::from(s) * 10;
                store.extend((0..150).map(|i| wrap_at(s * 1_000 + i, t, SUB_ID).0));
                gaps.push(Gap { floor: t, until: t });
            }
            let (clause, _) = wrap_at(99_999, 20_000, SUB_ID);
            store.push(clause.clone());
            gaps.push(Gap {
                floor: 10_000,
                until: 30_000,
            });
            let owed = Owed {
                known: Some(Gap {
                    floor: SINCE,
                    until: UNTIL,
                }),
                gaps: normalise(gaps),
            };
            let mut relay = FakeRelay::new(store, 500, true);
            let mut out = Vec::new();
            let mut progress = WindowProgress::new(&window());
            read_window(
                &mut relay,
                &window(),
                &owed,
                &mut out,
                &mut progress,
                None,
                "wss://r",
            )
            .await
            .unwrap();
            assert!(out.contains(&clause));
        }

        #[tokio::test]
        async fn a_page_of_one_second_that_brings_nothing_new_steps_below_it() {
            let mut store: Vec<NostrEvent> = (0..3).map(|i| wrap_at(i, 5_000, SUB_ID).0).collect();
            let (older, _) = wrap_at(9_999, 4_000, SUB_ID);
            store.push(older.clone());
            // A relay capping at 2 cannot hold all three of 5,000: the
            // step below still reads 4,000.
            let mut relay = FakeRelay::new(store, 2, true);
            let mut gaps = Owed::default();
            let (got, _) = poll(&mut relay, &mut gaps).await;
            assert!(got.contains(&older));
            assert!(relay.reqs.iter().any(|f| f["until"] == 4_999));
        }

        /// A relay capping its pages at 50, below the 100 of a flood: 600
        /// junk wraps share the second of the guardian's, with `newer` wraps
        /// above it and, with `below`, an older one under it.
        fn flooded_below_the_cap(newer: u32, below: bool) -> (FakeRelay, NostrEvent) {
            let (mut store, hidden, older) = flooded_store(true);
            if !below {
                store.retain(|e| e.id != older.id);
            }
            store.extend(events(50_000, newer, 9_000));
            (FakeRelay::new(store, 50, true), hidden)
        }

        /// Shown cut short by the page below it, or by a page above it as
        /// large: either way the second stays owed.
        #[tokio::test]
        async fn a_relay_capping_pages_below_a_flood_still_owes_the_second() {
            for (newer, below) in [(0, true), (70, false), (70, true)] {
                let (mut relay, hidden) = flooded_below_the_cap(newer, below);
                let mut gaps = Owed::default();
                let (got, complete) = poll(&mut relay, &mut gaps).await;
                assert!(!got.contains(&hidden));
                assert!(!complete, "{newer}/{below}: the second is not read in full");
                assert!(gaps.gaps.contains(&Gap {
                    floor: 5_000,
                    until: 5_000
                }));
                assert_eq!(
                    got.iter().any(|e| e.created_at == 4_000),
                    below,
                    "older events are still read"
                );
            }
        }

        #[tokio::test]
        async fn an_honest_short_last_page_is_not_a_flood() {
            // A lone wrap; three in one second; a few spread out.
            for store in [
                vec![wrap_at(1, 5_000, SUB_ID).0],
                (0..3).map(|i| wrap_at(i, 5_000, SUB_ID).0).collect(),
                events(1, 7, 6_000),
            ] {
                let mut relay = FakeRelay::new(store.clone(), 500, true);
                let mut gaps = Owed::default();
                let (got, complete) = poll(&mut relay, &mut gaps).await;
                assert_eq!(got.len(), store.len());
                assert!(complete);
                assert_eq!(gaps.gaps, Vec::new());
            }
            // A relay capping at 50 whose last page, of one second, is short.
            let mut store = events(1, 120, 9_000);
            store.extend((0..3).map(|i| wrap_at(500 + i, 5_000, SUB_ID).0));
            let mut relay = FakeRelay::new(store.clone(), 50, true);
            let mut gaps = Owed::default();
            let (got, complete) = poll(&mut relay, &mut gaps).await;
            assert_eq!(got.len(), store.len());
            assert!(complete);
        }

        #[test]
        fn gaps_stay_bounded_by_merging_and_age_out_after_thirty_days() {
            let now = 100 * 86_400;
            let gaps: Vec<Gap> = (0..40)
                .map(|i| Gap {
                    floor: now - 1_000 * i - (i % 3),
                    until: now - 1_000 * i,
                })
                .collect();
            let all = normalise(gaps.clone());
            let bounded = bound_gaps(all.clone(), now);
            assert!(bounded.len() <= MAX_GAPS_PER_RELAY);
            // Nothing was dropped: every second owed before is owed still.
            for g in &gaps {
                assert!(bounded
                    .iter()
                    .any(|b| b.floor <= g.floor && g.until <= b.until));
            }
            // A gap older than the look-back is forgotten, one straddling it
            // is clipped.
            let old = vec![
                Gap { floor: 1, until: 2 },
                Gap {
                    floor: now - GAP_MAX_AGE_SECS - 10,
                    until: now - GAP_MAX_AGE_SECS + 10,
                },
            ];
            assert_eq!(
                bound_gaps(old, now),
                vec![Gap {
                    floor: now - GAP_MAX_AGE_SECS,
                    until: now - GAP_MAX_AGE_SECS + 10
                }]
            );
        }

        #[tokio::test]
        async fn an_unreachable_relay_owes_the_window_and_is_asked_for_it_when_back() {
            let now = unix_now();
            let first = Filter {
                since: Some(now - 3_600),
                until: Some(now + 60),
                ..Filter::default()
            };
            // Refused before any socket opens: no network involved.
            let url = "ws://insecure.example".to_string();
            let t = RealRelayTransport::with_timeout(Duration::from_millis(50));
            assert!(t
                .query_window(std::slice::from_ref(&url), first.clone())
                .await
                .is_err());
            let owed = t.gaps.lock().unwrap().get(&gap_key(&url, &first)).cloned();
            let owed = owed.expect("the unreachable relay keeps a gap");
            assert_eq!(t.owed_floor(), Some(now - 3_600), "and says how far back");
            assert_eq!(
                owed.gaps,
                vec![Gap {
                    floor: now - 3_600,
                    until: now + 60
                }]
            );
            // Another relay read that window in full, so `since` moved on;
            // back, this relay is still asked for the stretch it missed.
            let (missed, _) = wrap_at(7, now - 1_800, SUB_ID);
            let mut relay = FakeRelay::new(vec![missed.clone()], 500, true);
            let later = Filter {
                since: Some(now + 61),
                until: Some(now + 120),
                ..Filter::default()
            };
            let mut out = Vec::new();
            let mut progress = WindowProgress::new(&later);
            read_window(
                &mut relay,
                &later,
                &owed,
                &mut out,
                &mut progress,
                None,
                "wss://r",
            )
            .await
            .unwrap();
            assert!(out.contains(&missed));
            let (next, complete) = settle(&owed, &later, &progress, now);
            assert!(complete);
            assert_eq!(next.gaps, Vec::new());
        }

        #[test]
        fn flooded_seconds_are_reported_by_relay() {
            let relays = ["wss://a".to_string(), "wss://b".to_string()];
            let read = fold_window(
                &relays,
                vec![
                    Ok(RelayWindow {
                        complete: true,
                        ..RelayWindow::default()
                    }),
                    Ok(RelayWindow {
                        floods: vec![5_000],
                        ..RelayWindow::default()
                    }),
                ],
            )
            .unwrap();
            assert!(read.complete);
            assert_eq!(read.flooded, vec![("wss://b".to_string(), 5_000)]);
        }

        #[tokio::test]
        async fn a_page_that_ends_at_eose_with_nothing_new_is_the_last() {
            let (ev, _) = wrap_at(1, 2_000, SUB_ID);
            let mut relay = FakeRelay::new(vec![ev.clone()], 500, true);
            let mut gap = Owed::default();
            let (got, complete) = poll(&mut relay, &mut gap).await;
            assert_eq!(got, vec![ev]);
            assert!(complete);
            // The page that brought it, the same second again (nothing new),
            // then one step below it, which is empty.
            assert_eq!(relay.reqs.len(), 3);
        }

        #[tokio::test]
        async fn the_byte_and_event_ceilings_cover_every_page_of_a_read() {
            let all = events(1, 5_000, UNTIL - 1);
            let mut relay = FakeRelay::new(all, 5_000, true);
            let mut out = Vec::new();
            let mut spent = Spent::default();
            let mut end = ReadEnd::Done;
            read_down(
                &mut relay,
                &window(),
                Some(SINCE),
                Some(UNTIL),
                20,
                &mut spent,
                &mut Default::default(),
                &mut out,
                &mut end,
                &mut Vec::new(),
                None,
                "wss://r",
            )
            .await
            .unwrap();
            // No page reaches a ceiling alone; together they stop at one.
            assert!(spent.exhausted(), "one ceiling for the whole read");
            assert!(spent.pages < 20);
            assert!(matches!(end, ReadEnd::At(_)));
        }

        // ---- G1: unreachable ---------------------------------------------

        #[tokio::test]
        async fn unreachable_relays_are_attempted_together_for_reads_and_writes() {
            // Accept TCP but never finish TLS. Each endpoint stalls until its
            // own timeout; three sequential attempts would exceed the bound.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let mut sockets = Vec::new();
                while let Ok((socket, _)) = listener.accept().await {
                    sockets.push(socket);
                }
            });
            let relays: Vec<String> = (0..3).map(|i| format!("wss://{addr}/{i}")).collect();
            let transport = RealRelayTransport::with_timeout(Duration::from_millis(200));
            let query = tokio::time::timeout(
                Duration::from_millis(450),
                transport.query(&relays, Filter::default()),
            )
            .await
            .expect("reads must not wait for each previous endpoint");
            assert!(matches!(query, Err(RelayIoError::Unreachable(_))));
            let published = tokio::time::timeout(
                Duration::from_millis(450),
                transport.publish(&relays, sample_event()),
            )
            .await
            .expect("writes must not wait for each previous endpoint");
            assert_eq!(published.len(), 3);
            assert!(published
                .iter()
                .all(|(_, outcome)| matches!(outcome, PublishOutcome::Failed(_))));
            server.abort();
        }

        #[tokio::test]
        async fn a_relay_set_that_cannot_be_reached_is_an_error_not_an_empty_result() {
            // Every url is refused before a socket is even opened (the non-wss
            // guard), which is the cheapest deterministic "no relay reached"
            // there is — no network, no listener, no timeout to wait out.
            let t = RealRelayTransport::with_timeout(Duration::from_millis(50));
            let relays = vec!["ws://insecure.example".to_string()];
            match t.query(&relays, Filter::default()).await {
                Err(RelayIoError::Unreachable(why)) => {
                    assert!(why.contains("no relay reachable"), "got {why}");
                    assert!(why.contains("insecure.example"), "names the relay: {why}");
                }
                other => panic!("expected Unreachable, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn an_empty_relay_list_is_still_simply_empty() {
            // Nothing to be unreachable — callers pass an empty set on purpose.
            let t = RealRelayTransport::with_timeout(Duration::from_millis(50));
            assert_eq!(t.query(&[], Filter::default()).await.unwrap(), vec![]);
        }

        #[tokio::test]
        async fn a_refused_url_is_a_publish_failure_not_a_silent_success() {
            let t = RealRelayTransport::with_timeout(Duration::from_millis(50));
            let relays = vec!["ws://insecure.example".to_string()];
            let out = t.publish(&relays, sample_event()).await;
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].0, "ws://insecure.example");
            match &out[0].1 {
                PublishOutcome::Failed(why) => assert!(why.contains("non-wss"), "got {why}"),
                other => panic!("expected Failed, got {other:?}"),
            }
        }
    }
}

#[cfg(feature = "real-relay")]
pub use real::RealRelayTransport;

#[cfg(test)]
mod filter_tests {
    use super::*;
    use charter_primitives::{EventId, Sig};

    #[test]
    fn until_bounds_created_at_inclusively() {
        let ev = NostrEvent {
            id: EventId::from_bytes([1; 32]),
            pubkey: PubKey::from_bytes([2; 32]),
            created_at: 100,
            kind: 1059,
            tags: vec![],
            content: String::new(),
            sig: Sig::from_bytes([3; 64]),
        };
        let f = |until| Filter {
            until,
            ..Filter::default()
        };
        assert!(f(None).matches(&ev));
        assert!(f(Some(100)).matches(&ev));
        assert!(!f(Some(99)).matches(&ev));
    }
}
