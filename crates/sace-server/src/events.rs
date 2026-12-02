//! Per-repo SSE event stream (`GET /v1/repos/{repo}/events?since_seq=...`) for commit & contract invalidations.

use crate::AppState;
use crate::auth::{AuthAgent, Role};
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::{Stream, StreamExt};

/// One broadcast event emitted when a commit lands or a contract shifts.
///
/// `seq` and `repo_id` are assigned by [`EventBus::publish`]; callers may leave them at their
/// defaults (see [`RepoEvent::commit`] / [`RepoEvent::contract_stale`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEvent {
    pub seq: u64,
    pub repo_id: String,
    pub commit_id: String,
    pub agent_id: String,
    pub kind: RepoEventKind,
    pub changed_symbols: Vec<String>,
    /// Machine the committing agent called from (`X-Sace-Host` or its peer address), when
    /// known. Display only: it is client-declared and never used for identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Mount SSE event stream routes.
pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/repos/{repo}/events", get(events_handler))
}

/// Default number of events retained per repo for `Last-Event-ID` / `since_seq` replay.
pub const RING_CAPACITY: usize = 1024;

/// Default per-repo broadcast depth; a live subscriber further behind than this is told it lagged.
pub const BROADCAST_CAPACITY: usize = 512;

/// Upper clamp for configured capacities (`tokio::sync::broadcast::channel` rejects absurd sizes).
const MAX_CHANNEL_CAPACITY: usize = 1 << 16;

/// Kind of a [`RepoEvent`]; its snake-case name is also the SSE `event:` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoEventKind {
    /// A ref (normally `main`) advanced to `commit_id`; `changed_symbols` lists touched symbols.
    Commit,
    /// The contracts of `changed_symbols` shifted at `commit_id`; dependents must re-validate.
    ContractStale,
}

impl RepoEventKind {
    /// SSE `event:` name (`commit` | `contract_stale`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::ContractStale => "contract_stale",
        }
    }
}

impl RepoEvent {
    /// A `commit` event (`seq` / `repo_id` are filled in by [`EventBus::publish`]).
    pub fn commit(
        commit_id: impl Into<String>,
        agent_id: impl Into<String>,
        changed_symbols: Vec<String>,
    ) -> Self {
        Self {
            seq: 0,
            repo_id: String::new(),
            commit_id: commit_id.into(),
            agent_id: agent_id.into(),
            kind: RepoEventKind::Commit,
            changed_symbols,
            host: None,
        }
    }

    /// Attach the originating machine (see [`RepoEvent::host`]).
    #[must_use]
    pub fn with_host(mut self, host: Option<String>) -> Self {
        self.host = host;
        self
    }

    /// A `contract_stale` event for symbols whose contract changed at `commit_id`.
    pub fn contract_stale(
        commit_id: impl Into<String>,
        agent_id: impl Into<String>,
        changed_symbols: Vec<String>,
    ) -> Self {
        Self {
            kind: RepoEventKind::ContractStale,
            ..Self::commit(commit_id, agent_id, changed_symbols)
        }
    }
}

/// Why contiguous history could not be delivered to a subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowReason {
    /// The requested cursor is older than the oldest event still in the ring buffer.
    RingEvicted,
    /// The requested cursor is newer than anything this bus has published (e.g. server restart).
    CursorAhead,
    /// A live subscriber fell more than the broadcast capacity behind.
    Lagged,
}

/// Payload of an SSE `overflow` event: events in `since_seq + 1 .. resume_seq` are lost to this
/// subscriber, so it must re-sync `head` instead of trusting incremental history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverflowNotice {
    pub repo_id: String,
    pub reason: OverflowReason,
    /// Last seq the subscriber is known to have seen (its cursor).
    pub since_seq: u64,
    /// First seq that will be delivered after this notice.
    pub resume_seq: u64,
    /// Latest seq published on the bus when the overflow was detected.
    pub head_seq: u64,
}

/// One item of a typed subscription: a repo event or an explicit overflow marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusMessage {
    Event(RepoEvent),
    Overflow(OverflowNotice),
}

impl BusMessage {
    /// Encode as one SSE frame: `id: <seq>` + `event: commit|contract_stale` + JSON data, or an
    /// `event: overflow` frame **without** an `id`, so the client's `Last-Event-ID` keeps pointing
    /// at the last event it really received and a reconnect re-reports the gap.
    pub fn to_sse(&self) -> Event {
        match self {
            Self::Event(event) => Event::default()
                .id(event.seq.to_string())
                .event(event.kind.as_str())
                .data(serde_json::to_string(event).unwrap_or_default()),
            Self::Overflow(notice) => Event::default()
                .event("overflow")
                .data(serde_json::to_string(notice).unwrap_or_default()),
        }
    }
}

/// Mutable bus state guarded by one mutex so seq assignment, buffering and broadcast are atomic.
#[derive(Debug)]
struct BusState {
    head_seq: u64,
    ring: VecDeque<RepoEvent>,
}

/// Per-repo event bus: a bounded replay ring buffer plus a `tokio` broadcast fan-out.
///
/// `seq` starts at 1 and increases by exactly 1 per published event, so `since_seq = 0` means
/// "everything still buffered".
#[derive(Debug)]
pub struct EventBus {
    repo_id: String,
    ring_capacity: usize,
    state: Mutex<BusState>,
    sender: broadcast::Sender<RepoEvent>,
}

impl EventBus {
    /// Bus with the default [`RING_CAPACITY`] and [`BROADCAST_CAPACITY`].
    pub fn new(repo_id: impl Into<String>) -> Self {
        Self::with_capacity(repo_id, RING_CAPACITY, BROADCAST_CAPACITY)
    }

    /// Bus with explicit capacities (each clamped to `1..=65536`).
    pub fn with_capacity(
        repo_id: impl Into<String>,
        ring_capacity: usize,
        broadcast_capacity: usize,
    ) -> Self {
        let ring_capacity = ring_capacity.clamp(1, MAX_CHANNEL_CAPACITY);
        let (sender, _initial_receiver) =
            broadcast::channel(broadcast_capacity.clamp(1, MAX_CHANNEL_CAPACITY));
        Self {
            repo_id: repo_id.into(),
            ring_capacity,
            state: Mutex::new(BusState {
                head_seq: 0,
                ring: VecDeque::with_capacity(ring_capacity),
            }),
            sender,
        }
    }

    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// Seq of the most recently published event (0 when nothing was published yet).
    pub fn head_seq(&self) -> u64 {
        self.lock().head_seq
    }

    /// Number of currently connected live subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }

    fn lock(&self) -> MutexGuard<'_, BusState> {
        // Every critical section leaves `BusState` consistent, so a poisoned lock is still usable.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Assign the next `seq`, record the event in the ring buffer (evicting the oldest past
    /// capacity) and broadcast it to every live subscriber. Returns the assigned `seq`.
    pub fn publish(&self, mut event: RepoEvent) -> u64 {
        let mut state = self.lock();
        state.head_seq = state.head_seq.saturating_add(1);
        let seq = state.head_seq;
        event.seq = seq;
        event.repo_id.clone_from(&self.repo_id);
        while state.ring.len() >= self.ring_capacity {
            state.ring.pop_front();
        }
        state.ring.push_back(event.clone());
        // Broadcasting under the lock keeps channel order == seq order and makes
        // `subscribe_messages`' (replay snapshot, subscribe) pair atomic. `send` only fails when
        // nobody is listening, which is not an error for a fan-out bus.
        let _no_listeners = self.sender.send(event);
        seq
    }

    /// All buffered events with `seq > since_seq`, plus `true` when history between `since_seq`
    /// and the oldest buffered event was evicted (or `since_seq` is ahead of the bus), meaning the
    /// caller must re-sync `head`.
    pub fn replay_since(&self, since_seq: u64) -> (Vec<RepoEvent>, bool) {
        let state = self.lock();
        let (events, overflow) = self.replay_locked(&state, since_seq);
        (events, overflow.is_some())
    }

    fn replay_locked(
        &self,
        state: &BusState,
        since_seq: u64,
    ) -> (Vec<RepoEvent>, Option<OverflowNotice>) {
        let start = state.ring.partition_point(|event| event.seq <= since_seq);
        let events: Vec<RepoEvent> = state.ring.range(start..).cloned().collect();
        let oldest_seq = state
            .ring
            .front()
            .map_or(state.head_seq.saturating_add(1), |event| event.seq);
        let reason = if since_seq > state.head_seq {
            Some(OverflowReason::CursorAhead)
        } else if since_seq.saturating_add(1) < oldest_seq {
            Some(OverflowReason::RingEvicted)
        } else {
            None
        };
        let notice = reason.map(|reason| OverflowNotice {
            repo_id: self.repo_id.clone(),
            reason,
            since_seq,
            resume_seq: events
                .first()
                .map_or(state.head_seq.saturating_add(1), |event| event.seq),
            head_seq: state.head_seq,
        });
        (events, notice)
    }

    /// Typed subscription: an `Overflow` marker if `since_seq` cannot be replayed contiguously,
    /// then every buffered event with `seq > since_seq`, then live events. Each seq is delivered
    /// at most once and in increasing order; a live subscriber that lags past the broadcast
    /// capacity receives an `Overflow` marker (`Lagged`) instead of a silent gap.
    /// `since_seq = None` streams live events only.
    pub fn subscribe_messages(
        &self,
        since_seq: Option<u64>,
    ) -> impl Stream<Item = BusMessage> + Send + use<> {
        let (backlog, cursor, receiver) = {
            let state = self.lock();
            let receiver = self.sender.subscribe();
            let mut backlog = Vec::new();
            if let Some(since) = since_seq {
                let (events, notice) = self.replay_locked(&state, since);
                backlog.extend(notice.map(BusMessage::Overflow));
                backlog.extend(events.into_iter().map(BusMessage::Event));
            }
            (backlog, state.head_seq, receiver)
        };
        let repo_id = self.repo_id.clone();
        let mut last_seq = cursor;
        let live = BroadcastStream::new(receiver).filter_map(move |item| match item {
            Ok(event) if event.seq > last_seq => {
                last_seq = event.seq;
                Some(BusMessage::Event(event))
            }
            Ok(_) => None,
            Err(BroadcastStreamRecvError::Lagged(missed)) => {
                let resume_seq = last_seq.saturating_add(missed).saturating_add(1);
                Some(BusMessage::Overflow(OverflowNotice {
                    repo_id: repo_id.clone(),
                    reason: OverflowReason::Lagged,
                    since_seq: last_seq,
                    resume_seq,
                    head_seq: resume_seq.saturating_sub(1),
                }))
            }
        });
        tokio_stream::iter(backlog).chain(live)
    }

    /// SSE subscription (see [`EventBus::subscribe_messages`]) encoded with [`BusMessage::to_sse`].
    /// Keep-alive comments are added by the HTTP handler via `Sse::keep_alive`.
    pub fn subscribe_from(
        &self,
        since_seq: Option<u64>,
    ) -> impl Stream<Item = Result<Event, Infallible>> + Send + use<> {
        self.subscribe_messages(since_seq)
            .map(|message| Ok(message.to_sse()))
    }
}

/// All per-repo [`EventBus`]es hosted by this server.
#[derive(Debug)]
pub struct EventHub {
    ring_capacity: usize,
    broadcast_capacity: usize,
    buses: RwLock<BTreeMap<String, Arc<EventBus>>>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::with_capacity(RING_CAPACITY, BROADCAST_CAPACITY)
    }
}

impl EventHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hub whose buses use explicit ring / broadcast capacities.
    pub fn with_capacity(ring_capacity: usize, broadcast_capacity: usize) -> Self {
        Self {
            ring_capacity,
            broadcast_capacity,
            buses: RwLock::new(BTreeMap::new()),
        }
    }

    /// Existing bus for `repo_id`, if one was created.
    pub fn get(&self, repo_id: &str) -> Option<Arc<EventBus>> {
        self.buses
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo_id)
            .cloned()
    }

    /// Bus for `repo_id`, creating it on first use.
    pub fn bus(&self, repo_id: &str) -> Arc<EventBus> {
        if let Some(bus) = self.get(repo_id) {
            return bus;
        }
        let mut buses = self.buses.write().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(buses.entry(repo_id.to_string()).or_insert_with(|| {
            Arc::new(EventBus::with_capacity(
                repo_id,
                self.ring_capacity,
                self.broadcast_capacity,
            ))
        }))
    }

    /// Publish on `repo_id`'s bus (created on demand); returns the assigned `seq`.
    pub fn publish(&self, repo_id: &str, event: RepoEvent) -> u64 {
        self.bus(repo_id).publish(event)
    }

    /// Drop `repo_id`'s bus (e.g. when the repo is unregistered); live subscribers end.
    pub fn remove(&self, repo_id: &str) -> Option<Arc<EventBus>> {
        self.buses
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(repo_id)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BusMessage, EventBus, EventHub, EventsQuery, OverflowNotice, OverflowReason, RepoEvent,
        RepoEventKind, resolve_since_seq,
    };
    use crate::auth::{Role, TokenStore};
    use crate::{AppState, ServerConfig, build_router, metrics, registry};
    use axum::body::Body;
    use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::response::sse::Sse;
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_stream::{Stream, StreamExt};
    use tower::ServiceExt;

    const WAIT: Duration = Duration::from_secs(5);

    fn commit(n: u64) -> RepoEvent {
        RepoEvent::commit(format!("c{n}"), "agent-test", vec![format!("sym_{n}")])
    }

    fn publish_n(bus: &EventBus, n: u64) {
        for i in 1..=n {
            assert_eq!(bus.publish(commit(i)), i);
        }
    }

    async fn take_n<S: Stream<Item = BusMessage> + Unpin>(stream: S, n: usize) -> Vec<BusMessage> {
        tokio::time::timeout(WAIT, stream.take(n).collect::<Vec<_>>())
            .await
            .expect("subscription stalled")
    }

    fn event_seqs(messages: &[BusMessage]) -> Vec<u64> {
        messages
            .iter()
            .filter_map(|m| match m {
                BusMessage::Event(e) => Some(e.seq),
                BusMessage::Overflow(_) => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn live_broadcast_reaches_multiple_concurrent_subscribers_in_order() {
        let bus = EventBus::new("repo-a");
        let subscribers: Vec<_> = (0..3)
            .map(|_| {
                let stream = Box::pin(bus.subscribe_messages(None));
                tokio::spawn(take_n(stream, 5))
            })
            .collect();
        assert_eq!(bus.subscriber_count(), 3);
        publish_n(&bus, 5);
        for handle in subscribers {
            let messages = handle.await.expect("subscriber task");
            assert_eq!(event_seqs(&messages), vec![1, 2, 3, 4, 5]);
            for message in &messages {
                let BusMessage::Event(event) = message else {
                    panic!("unexpected overflow on a live subscriber: {message:?}");
                };
                assert_eq!(event.repo_id, "repo-a");
                assert_eq!(event.commit_id, format!("c{}", event.seq));
                assert_eq!(event.kind, RepoEventKind::Commit);
            }
        }
    }

    #[tokio::test]
    async fn since_seq_replays_missed_events_then_live_without_duplicates() {
        let bus = EventBus::new("repo-a");
        publish_n(&bus, 5);
        let stream = Box::pin(bus.subscribe_messages(Some(2)));
        bus.publish(commit(6));
        bus.publish(RepoEvent::contract_stale(
            "c7",
            "agent-test",
            vec!["sym_api".to_string()],
        ));
        let messages = take_n(stream, 5).await;
        assert!(messages.iter().all(|m| matches!(m, BusMessage::Event(_))));
        assert_eq!(event_seqs(&messages), vec![3, 4, 5, 6, 7]);
        let BusMessage::Event(last) = &messages[4] else {
            panic!("expected event");
        };
        assert_eq!(last.kind, RepoEventKind::ContractStale);

        // A fully caught-up cursor replays nothing and reports no overflow.
        assert_eq!(bus.replay_since(7), (Vec::new(), false));
        let (events, overflow) = bus.replay_since(5);
        assert!(!overflow);
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![6, 7]);
    }

    #[tokio::test]
    async fn ring_overflow_emits_explicit_overflow_instead_of_silent_gap() {
        let bus = EventBus::with_capacity("repo-a", 4, 16);
        publish_n(&bus, 10);

        let (events, overflow) = bus.replay_since(2);
        assert!(overflow, "events 3..=6 were evicted");
        assert_eq!(
            events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![7, 8, 9, 10]
        );
        // Exactly at the eviction boundary nothing is lost.
        assert!(!bus.replay_since(6).1);
        assert!(bus.replay_since(5).1);

        let messages = take_n(Box::pin(bus.subscribe_messages(Some(2))), 5).await;
        assert_eq!(
            messages[0],
            BusMessage::Overflow(OverflowNotice {
                repo_id: "repo-a".to_string(),
                reason: OverflowReason::RingEvicted,
                since_seq: 2,
                resume_seq: 7,
                head_seq: 10,
            })
        );
        assert_eq!(event_seqs(&messages[1..]), vec![7, 8, 9, 10]);
    }

    #[tokio::test]
    async fn cursor_ahead_of_bus_reports_overflow() {
        let bus = EventBus::new("repo-a");
        publish_n(&bus, 3);
        assert_eq!(bus.replay_since(9), (Vec::new(), true));
        let messages = take_n(Box::pin(bus.subscribe_messages(Some(9))), 1).await;
        let BusMessage::Overflow(notice) = &messages[0] else {
            panic!("expected overflow, got {messages:?}");
        };
        assert_eq!(notice.reason, OverflowReason::CursorAhead);
        assert_eq!(
            (notice.since_seq, notice.resume_seq, notice.head_seq),
            (9, 4, 3)
        );
    }

    #[tokio::test]
    async fn lagging_live_subscriber_gets_overflow_then_resumes_in_order() {
        let bus = EventBus::with_capacity("repo-a", 64, 2);
        let stream = Box::pin(bus.subscribe_messages(None));
        publish_n(&bus, 5);
        let messages = take_n(stream, 3).await;
        assert_eq!(
            messages[0],
            BusMessage::Overflow(OverflowNotice {
                repo_id: "repo-a".to_string(),
                reason: OverflowReason::Lagged,
                since_seq: 0,
                resume_seq: 4,
                head_seq: 3,
            })
        );
        assert_eq!(event_seqs(&messages[1..]), vec![4, 5]);
        // The ring still holds the lost range, so the client can recover it via `since_seq`.
        let (events, overflow) = bus.replay_since(0);
        assert!(!overflow);
        assert_eq!(events.len(), 5);
    }

    #[tokio::test]
    async fn sse_frames_carry_seq_ids_and_event_names() {
        let bus = EventBus::with_capacity("repo-a", 2, 16);
        publish_n(&bus, 3);
        bus.publish(RepoEvent::contract_stale(
            "c4",
            "agent-test",
            vec!["sym_api".to_string()],
        ));
        let stream = bus.subscribe_from(Some(1)).take(3);
        let body = Sse::new(stream).into_response().into_body();
        let bytes = tokio::time::timeout(WAIT, axum::body::to_bytes(body, 1 << 20))
            .await
            .expect("sse body stalled")
            .expect("sse body");
        let text = String::from_utf8(bytes.to_vec()).expect("utf8");
        let frames: Vec<&str> = text.split("\n\n").filter(|f| !f.is_empty()).collect();
        assert_eq!(frames.len(), 3, "{text}");
        assert!(frames[0].contains("event: overflow"), "{text}");
        assert!(
            !frames[0].contains("id:"),
            "overflow must not advance Last-Event-ID: {text}"
        );
        assert!(frames[0].contains("\"reason\":\"ring_evicted\""), "{text}");
        assert!(
            frames[1].contains("event: commit") && frames[1].contains("id: 3"),
            "{text}"
        );
        assert!(
            frames[2].contains("event: contract_stale") && frames[2].contains("id: 4"),
            "{text}"
        );
        assert!(
            frames[2].contains("\"changed_symbols\":[\"sym_api\"]"),
            "{text}"
        );
    }

    #[test]
    fn hub_isolates_repos_and_reuses_buses() {
        let hub = EventHub::with_capacity(8, 8);
        assert!(hub.get("repo-a").is_none());
        assert_eq!(hub.publish("repo-a", commit(1)), 1);
        assert_eq!(hub.publish("repo-a", commit(2)), 2);
        assert_eq!(hub.publish("repo-b", commit(1)), 1);
        let bus_a = hub.get("repo-a").expect("repo-a bus");
        assert!(Arc::ptr_eq(&bus_a, &hub.bus("repo-a")));
        assert_eq!(bus_a.head_seq(), 2);
        let (events, _) = hub.bus("repo-b").replay_since(0);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].repo_id, "repo-b");
        assert!(hub.remove("repo-a").is_some());
        assert!(hub.get("repo-a").is_none());
    }

    #[test]
    fn last_event_id_header_wins_over_since_seq_and_garbage_is_rejected() {
        let query = EventsQuery { since_seq: Some(2) };
        assert_eq!(resolve_since_seq(query, &HeaderMap::new()), Ok(Some(2)));
        assert_eq!(
            resolve_since_seq(EventsQuery::default(), &HeaderMap::new()),
            Ok(None)
        );
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", HeaderValue::from_static(" 7 "));
        assert_eq!(resolve_since_seq(query, &headers), Ok(Some(7)));
        headers.insert("last-event-id", HeaderValue::from_static("seven"));
        assert_eq!(
            resolve_since_seq(query, &headers),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    fn test_state() -> AppState {
        AppState::new(
            ServerConfig::default(),
            Arc::new(TokenStore::new()),
            Arc::new(registry::RepoRegistry::new()),
            Arc::new(metrics::ServerMetrics::new()),
        )
    }

    async fn get_events(
        state: &AppState,
        uri: &str,
        token: Option<&str>,
        last_event_id: Option<&str>,
    ) -> axum::response::Response {
        let mut request = Request::get(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(id) = last_event_id {
            request = request.header("last-event-id", id);
        }
        build_router(state.clone())
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("router")
    }

    /// Read SSE frames (split on blank lines) until `want` frames with a `data:` field arrive.
    async fn read_frames(response: axum::response::Response, want: usize) -> Vec<String> {
        let mut body = response.into_body();
        let mut buf = String::new();
        let mut frames = Vec::new();
        tokio::time::timeout(WAIT, async {
            while frames.len() < want {
                let Some(frame) = body.frame().await else {
                    break;
                };
                let Ok(data) = frame.expect("body frame").into_data() else {
                    continue;
                };
                buf.push_str(&String::from_utf8_lossy(&data));
                while let Some(idx) = buf.find("\n\n") {
                    let block: String = buf.drain(..idx + 2).collect();
                    if block.contains("data:") {
                        frames.push(block);
                    }
                }
            }
        })
        .await
        .expect("sse stream stalled");
        frames
    }

    #[tokio::test]
    async fn http_endpoint_enforces_read_role_and_repo_acl() {
        let state = test_state();
        state.events.publish("repo-a", commit(1));
        let other = state
            .auth
            .mint_token("vm-other", Role::Admin, vec!["repo-b".to_string()])
            .expect("mint");
        let wildcard = state
            .auth
            .mint_token("vm-any", Role::Read, vec!["*".to_string()])
            .expect("mint");

        let response = get_events(&state, "/v1/repos/repo-a/events", None, None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = get_events(
            &state,
            "/v1/repos/repo-a/events",
            Some("sace_tok_bogus"),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response =
            get_events(&state, "/v1/repos/repo-a/events", Some(&other.token), None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        // Authorized but unknown repo: no bus is allocated for arbitrary names.
        let response = get_events(
            &state,
            "/v1/repos/repo-x/events",
            Some(&wildcard.token),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(state.events.get("repo-x").is_none());
        let response = get_events(
            &state,
            "/v1/repos/repo-a/events",
            Some(&wildcard.token),
            Some("nope"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn http_endpoint_replays_from_last_event_id_then_streams_live() {
        let state = test_state();
        for i in 1..=3 {
            state.events.publish("repo-a", commit(i));
        }
        let reader = state
            .auth
            .mint_token("vm-1", Role::Read, vec!["repo-a".to_string()])
            .expect("mint");
        // `Last-Event-ID: 1` (reconnect) wins over the stale `?since_seq=0` in the URL.
        let response = get_events(
            &state,
            "/v1/repos/repo-a/events?since_seq=0",
            Some(&reader.token),
            Some("1"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        assert_eq!(content_type.as_deref(), Some("text/event-stream"));
        let live_state = state.clone();
        // The handler subscribed before returning, so this live event follows the replay.
        let publisher = tokio::spawn(async move { live_state.events.publish("repo-a", commit(4)) });
        let frames = read_frames(response, 3).await;
        assert_eq!(publisher.await.expect("publisher"), 4);
        let ids: Vec<&str> = frames
            .iter()
            .filter_map(|f| f.lines().find_map(|l| l.strip_prefix("id: ")))
            .collect();
        assert_eq!(ids, vec!["2", "3", "4"], "{frames:?}");
        assert!(
            frames.iter().all(|f| f.contains("event: commit")),
            "{frames:?}"
        );
    }
}

/// Interval between SSE keep-alive comments so proxies / load balancers keep idle streams open.
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Query string of `GET /v1/repos/{repo}/events`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct EventsQuery {
    /// Resume after this seq (replay every buffered event with a greater seq).
    pub since_seq: Option<u64>,
}

/// Resume cursor for a subscription. A `Last-Event-ID` header (sent automatically by
/// `EventSource` on reconnect, so it is always at least as recent as the URL's `?since_seq=`)
/// wins; an unparseable one is rejected with `400` rather than silently streaming live-only.
pub fn resolve_since_seq(
    query: EventsQuery,
    headers: &HeaderMap,
) -> Result<Option<u64>, StatusCode> {
    match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .map(Some)
            .ok_or(StatusCode::BAD_REQUEST),
        None => Ok(query.since_seq),
    }
}

/// `GET /v1/repos/{repo}/events?since_seq=N` — authenticated (`Role::Read` + repo ACL) SSE stream.
async fn events_handler(
    agent: AuthAgent,
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(rejection) = agent.require(&repo, Role::Read) {
        return rejection.into_response();
    }
    let since_seq = match resolve_since_seq(query, &headers) {
        Ok(since_seq) => since_seq,
        Err(status) => return status.into_response(),
    };
    let Some(bus) = repo_bus(&state, &repo) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Sse::new(bus.subscribe_from(since_seq))
        .keep_alive(
            KeepAlive::new()
                .interval(KEEP_ALIVE_INTERVAL)
                .text("keep-alive"),
        )
        .into_response()
}

/// Bus for `repo_id` when it already carries events or is a registered repository; `None` (404)
/// otherwise, so wildcard tokens cannot allocate buses for arbitrary names.
fn repo_bus(state: &AppState, repo_id: &str) -> Option<Arc<EventBus>> {
    state.events.get(repo_id).or_else(|| {
        state
            .registry
            .list()
            .iter()
            .any(|entry| entry.repo_id == repo_id)
            .then(|| state.events.bus(repo_id))
    })
}
