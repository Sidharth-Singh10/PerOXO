use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};

use prometheus::{
    Counter, CounterVec, Encoder, Gauge, GaugeVec, HistogramVec, Registry, TextEncoder,
    histogram_opts, opts, register_counter, register_counter_vec, register_gauge,
    register_histogram_vec,
};

use std::sync::LazyLock;
use std::time::Instant;

static HTTP_REQUESTS_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        opts!("http_requests_total", "Total number of HTTP requests"),
        &["method", "path", "status"]
    )
    .unwrap()
});

static HTTP_REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        histogram_opts!(
            "http_request_duration_seconds",
            "HTTP request duration in seconds"
        )
        .buckets(vec![
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0
        ]),
        &["method", "path"]
    )
    .unwrap()
});

static WEBSOCKET_CONNECTIONS_ACTIVE: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(opts!(
        "websocket_connections_active",
        "Active WS connections"
    ))
    .unwrap()
});

static ROUTER_PANICS_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(opts!(
        "router_panics_total",
        "Number of MessageRouter task panics"
    ))
    .unwrap()
});

static ROUTER_MAILBOX_DEPTH: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(opts!(
        "router_mailbox_depth",
        "Current number of pending messages in the router mailbox"
    ))
    .unwrap()
});

static WEBSOCKET_MESSAGES_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        opts!("websocket_messages_total", "Total WebSocket messages"),
        &["direction"]
    )
    .unwrap()
});

static WEBSOCKET_MESSAGES_DROPPED_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        opts!(
            "websocket_messages_dropped_total",
            "Messages dropped during delivery to a recipient"
        ),
        &["reason"]
    )
    .unwrap()
});

/// Sync responses that stopped before the backlog was fully drained, by the
/// bounded reason the paging loop gave (`page_limit`, `deadline`, `page_failed`,
/// `no_progress`). Any non-zero value means clients were told `has_more` and
/// must sync again; it is not a delivery failure on its own.
static SYNC_PAGE_BUDGET_EXHAUSTED_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        opts!(
            "sync_page_budget_exhausted_total",
            "Sync jobs that returned a partial catch-up before the backlog was drained"
        ),
        &["reason"]
    )
    .unwrap()
});

static CHAT_MESSAGES_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        opts!("chat_messages_total", "Total chat messages processed"),
        &["message_type"]
    )
    .unwrap()
});

static CHAT_MESSAGE_PROCESSING_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        histogram_opts!(
            "chat_message_processing_duration_seconds",
            "Chat message processing duration"
        )
        .buckets(vec![0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0]),
        &["message_type"]
    )
    .unwrap()
});

static GRPC_REQUESTS_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        opts!("grpc_requests_total", "Total gRPC requests"),
        &["service", "method", "status"]
    )
    .unwrap()
});

static GRPC_REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        histogram_opts!("grpc_request_duration_seconds", "gRPC request duration")
            .buckets(vec![0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0]),
        &["service", "method"]
    )
    .unwrap()
});

static DB_QUERY_DURATION_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        histogram_opts!(
            "db_query_duration_seconds",
            "Duration of database queries in seconds"
        ),
        &["operation"]
    )
    .unwrap()
});

/// Storage lane for persistence work. The fixed set keeps metric cardinality
/// bounded; add a variant here instead of passing ad-hoc label strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceKind {
    DirectMessage,
    RoomMessage,
    ReadReceipt,
}

impl PersistenceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectMessage => "direct_message",
            Self::RoomMessage => "room_message",
            Self::ReadReceipt => "read_receipt",
        }
    }
}

/// Terminal or transitional result of a persistence attempt. These map to the
/// bounded `outcome` label on `persistence_operations_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceOutcome {
    Success,
    Retry,
    Permanent,
    Exhausted,
    Rejected,
}

impl PersistenceOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Retry => "retry",
            Self::Permanent => "permanent",
            Self::Exhausted => "exhausted",
            Self::Rejected => "rejected",
        }
    }
}

/// Routing lane for local enqueue and mailbox-wait telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingKind {
    Direct,
    Room,
}

impl RoutingKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Room => "room",
        }
    }
}

/// Result of one attempt to hand a routed message to a local recipient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Queued,
    Full,
    Closed,
    Offline,
}

impl EnqueueOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Full => "full",
            Self::Closed => "closed",
            Self::Offline => "offline",
        }
    }
}

/// Bounded result of an identity claim attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityOutcome {
    Created,
    Existing,
    Conflict,
    Overloaded,
    Retryable,
    Permanent,
}

impl IdentityOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Existing => "existing",
            Self::Conflict => "conflict",
            Self::Overloaded => "overloaded",
            Self::Retryable => "retryable",
            Self::Permanent => "permanent",
        }
    }
}

/// Collectors for the persistence scheduler family.
///
/// Production uses one instance registered with the default registry; tests
/// build private instances with the same constructor so metric definitions and
/// label paths are identical without sharing mutable series.
struct PersistenceMetricFamilies {
    attempts_total: CounterVec,
    operations_total: CounterVec,
    inflight: GaugeVec,
    pending: GaugeVec,
}

impl PersistenceMetricFamilies {
    fn new(registry: &Registry) -> Result<Self, prometheus::Error> {
        let attempts_total = CounterVec::new(
            opts!(
                "persistence_attempts_total",
                "Number of persistence storage attempts, including retries"
            ),
            &["kind"],
        )?;
        registry.register(Box::new(attempts_total.clone()))?;

        let operations_total = CounterVec::new(
            opts!(
                "persistence_operations_total",
                "Persistence logical outcomes: terminal results plus scheduled retries, not an attempt denominator; rejections occur before attempts"
            ),
            &["kind", "outcome"],
        )?;
        registry.register(Box::new(operations_total.clone()))?;

        let inflight = GaugeVec::new(
            opts!(
                "persistence_inflight",
                "Persistence attempts currently in flight"
            ),
            &["kind"],
        )?;
        registry.register(Box::new(inflight.clone()))?;

        let pending = GaugeVec::new(
            opts!(
                "persistence_pending",
                "Persistence work queued but not yet started"
            ),
            &["kind"],
        )?;
        registry.register(Box::new(pending.clone()))?;

        Ok(Self {
            attempts_total,
            operations_total,
            inflight,
            pending,
        })
    }

    fn attempt(&self, kind: PersistenceKind) {
        self.attempts_total
            .with_label_values(&[kind.as_str()])
            .inc();
    }

    fn outcome(&self, kind: PersistenceKind, outcome: PersistenceOutcome) {
        self.operations_total
            .with_label_values(&[kind.as_str(), outcome.as_str()])
            .inc();
    }

    fn succeeded(&self, kind: PersistenceKind) {
        self.outcome(kind, PersistenceOutcome::Success);
    }

    fn retry(&self, kind: PersistenceKind) {
        self.outcome(kind, PersistenceOutcome::Retry);
    }

    fn permanent(&self, kind: PersistenceKind) {
        self.outcome(kind, PersistenceOutcome::Permanent);
    }

    fn exhausted(&self, kind: PersistenceKind) {
        self.outcome(kind, PersistenceOutcome::Exhausted);
    }

    fn rejected(&self, kind: PersistenceKind) {
        self.outcome(kind, PersistenceOutcome::Rejected);
    }

    fn inflight_inc(&self, kind: PersistenceKind) {
        self.inflight.with_label_values(&[kind.as_str()]).inc();
    }

    fn inflight_dec(&self, kind: PersistenceKind) {
        self.inflight.with_label_values(&[kind.as_str()]).dec();
    }

    fn begin_inflight(&self, kind: PersistenceKind) -> PersistenceInflightGuard {
        self.inflight_inc(kind);
        PersistenceInflightGuard {
            inflight: self.inflight.clone(),
            kind,
        }
    }

    fn set_pending(&self, kind: PersistenceKind, pending: usize) {
        self.pending
            .with_label_values(&[kind.as_str()])
            .set(pending as f64);
    }
}

/// Keeps the in-flight gauge balanced for the lifetime of one persistence
/// attempt. Dropping the guard always decrements, including on cancellation or
/// panic, so the scheduler cannot leak a positive gauge.
#[must_use = "dropping immediately marks the attempt as finished"]
pub struct PersistenceInflightGuard {
    inflight: GaugeVec,
    kind: PersistenceKind,
}

impl Drop for PersistenceInflightGuard {
    fn drop(&mut self) {
        self.inflight.with_label_values(&[self.kind.as_str()]).dec();
    }
}

static PERSISTENCE_METRICS: LazyLock<PersistenceMetricFamilies> = LazyLock::new(|| {
    PersistenceMetricFamilies::new(prometheus::default_registry())
        .expect("persistence metrics must register once")
});

struct RoutingMetricFamilies {
    local_enqueue: CounterVec,
    router_wait: HistogramVec,
}

impl RoutingMetricFamilies {
    fn new(registry: &Registry) -> Result<Self, prometheus::Error> {
        let local_enqueue = CounterVec::new(
            opts!(
                "local_enqueue_total",
                "Local enqueue attempts per routed recipient, by routing kind and outcome"
            ),
            &["kind", "outcome"],
        )?;
        registry.register(Box::new(local_enqueue.clone()))?;

        let router_wait = HistogramVec::new(
            histogram_opts!(
                "router_mailbox_wait_seconds",
                "Time from routing mailbox enqueue to dequeue in seconds"
            )
            .buckets(vec![
                0.00001, 0.00005, 0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0,
            ]),
            &["kind"],
        )?;
        registry.register(Box::new(router_wait.clone()))?;

        Ok(Self {
            local_enqueue,
            router_wait,
        })
    }

    fn local_enqueue(&self, kind: RoutingKind, outcome: EnqueueOutcome) {
        self.local_enqueue
            .with_label_values(&[kind.as_str(), outcome.as_str()])
            .inc();
    }

    fn observe_router_wait(&self, kind: RoutingKind, duration: std::time::Duration) {
        self.router_wait
            .with_label_values(&[kind.as_str()])
            .observe(duration.as_secs_f64());
    }
}

static ROUTING_METRICS: LazyLock<RoutingMetricFamilies> = LazyLock::new(|| {
    RoutingMetricFamilies::new(prometheus::default_registry())
        .expect("routing metrics must register once")
});

struct IdentityMetricFamilies {
    claims: CounterVec,
    claim_duration: HistogramVec,
}

impl IdentityMetricFamilies {
    fn new(registry: &Registry) -> Result<Self, prometheus::Error> {
        let claims = CounterVec::new(
            opts!(
                "identity_claims_total",
                "Identity claim attempts by routing kind and bounded outcome"
            ),
            &["kind", "outcome"],
        )?;
        registry.register(Box::new(claims.clone()))?;

        let claim_duration = HistogramVec::new(
            histogram_opts!(
                "identity_claim_duration_seconds",
                "Identity claim RPC attempt duration in seconds"
            )
            .buckets(vec![
                0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
                10.0,
            ]),
            &["kind"],
        )?;
        registry.register(Box::new(claim_duration.clone()))?;

        Ok(Self {
            claims,
            claim_duration,
        })
    }

    fn identity_claim(
        &self,
        kind: RoutingKind,
        outcome: IdentityOutcome,
        latency: Option<std::time::Duration>,
    ) {
        self.claims
            .with_label_values(&[kind.as_str(), outcome.as_str()])
            .inc();

        // A duration exists only when an identity-service RPC was actually
        // attempted. Local admission rejections must not enter the histogram.
        if let Some(latency) = latency {
            self.claim_duration
                .with_label_values(&[kind.as_str()])
                .observe(latency.as_secs_f64());
        }
    }
}

static IDENTITY_METRICS: LazyLock<IdentityMetricFamilies> = LazyLock::new(|| {
    IdentityMetricFamilies::new(prometheus::default_registry())
        .expect("identity metrics must register once")
});

/// Bounded row outcome for the local persistence worker.
///
/// These variants are the only values that reach the `outcome` label on
/// `local_persistence_rows_total`. Tenant ids, message content, peer ids, and
/// credentials never enter a metric label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalPersistenceOutcome {
    Scanned,
    Persisted,
    Published,
    Unresolved,
    PublicationRetained,
    SkippedNotAdmitted,
    SkippedRoomPublication,
    ForeignProject,
    Invalid,
    MissingEnvelope,
}

impl LocalPersistenceOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scanned => "scanned",
            Self::Persisted => "persisted",
            Self::Published => "published",
            Self::Unresolved => "unresolved",
            Self::PublicationRetained => "publication_retained",
            Self::SkippedNotAdmitted => "skipped_not_admitted",
            Self::SkippedRoomPublication => "skipped_room_publication",
            Self::ForeignProject => "foreign_project",
            Self::Invalid => "invalid",
            Self::MissingEnvelope => "missing_envelope",
        }
    }
}

/// Bounded external or journal operation attempted by the local persistence
/// worker. Fixed at compile time so `operation` stays low-cardinality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalPersistenceOperation {
    Mirror,
    Write,
    Mark,
    Publish,
    PublishRoom,
    PublicationConfirm,
}

impl LocalPersistenceOperation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mirror => "mirror",
            Self::Write => "write",
            Self::Mark => "mark",
            Self::Publish => "publish",
            Self::PublishRoom => "publish_room",
            Self::PublicationConfirm => "publication_confirm",
        }
    }
}

/// Collectors for the local persistence worker.
///
/// Each worker counter increments exactly one series here at the same point the
/// atomic worker snapshot is incremented, so the exported value is live rather
/// than a copied snapshot and no event is counted twice.
struct LocalPersistenceMetricFamilies {
    rows_total: CounterVec,
    rpc_attempts_total: CounterVec,
    passes_total: Counter,
    pages_total: Counter,
    journal_page_failures_total: Counter,
    publication_head_below_target_total: Counter,
}

impl LocalPersistenceMetricFamilies {
    fn new(registry: &Registry) -> Result<Self, prometheus::Error> {
        let rows_total = CounterVec::new(
            opts!(
                "local_persistence_rows_total",
                "Rows observed by the local persistence worker, by bounded outcome"
            ),
            &["outcome"],
        )?;
        registry.register(Box::new(rows_total.clone()))?;

        let rpc_attempts_total = CounterVec::new(
            opts!(
                "local_persistence_rpc_attempts_total",
                "External RPC and journal operations attempted by the local persistence worker"
            ),
            &["operation"],
        )?;
        registry.register(Box::new(rpc_attempts_total.clone()))?;

        let passes_total = Counter::new(
            "local_persistence_passes_total",
            "Bounded local persistence worker passes started",
        )?;
        registry.register(Box::new(passes_total.clone()))?;

        let pages_total = Counter::new(
            "local_persistence_pages_total",
            "Local journal pages fetched successfully",
        )?;
        registry.register(Box::new(pages_total.clone()))?;

        let journal_page_failures_total = Counter::new(
            "local_persistence_journal_page_failures_total",
            "Local journal page reads that failed retryably",
        )?;
        registry.register(Box::new(journal_page_failures_total.clone()))?;

        let publication_head_below_target_total = Counter::new(
            "local_persistence_publication_head_below_target_total",
            "Publication responses whose remote head was below the target stream sequence",
        )?;
        registry.register(Box::new(publication_head_below_target_total.clone()))?;

        Ok(Self {
            rows_total,
            rpc_attempts_total,
            passes_total,
            pages_total,
            journal_page_failures_total,
            publication_head_below_target_total,
        })
    }

    fn row(&self, outcome: LocalPersistenceOutcome) {
        self.rows_total
            .with_label_values(&[outcome.as_str()])
            .inc();
    }

    fn rpc_attempt(&self, operation: LocalPersistenceOperation) {
        self.rpc_attempts_total
            .with_label_values(&[operation.as_str()])
            .inc();
    }
}

static LOCAL_PERSISTENCE_METRICS: LazyLock<LocalPersistenceMetricFamilies> = LazyLock::new(|| {
    LocalPersistenceMetricFamilies::new(prometheus::default_registry())
        .expect("local persistence metrics must register once")
});

pub async fn metrics_middleware(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();

    let response = next.run(req).await;
    let duration = start.elapsed();
    let status = response.status().as_u16().to_string();

    HTTP_REQUESTS_TOTAL
        .with_label_values(&[&method, &path, &status])
        .inc();

    HTTP_REQUEST_DURATION
        .with_label_values(&[&method, &path])
        .observe(duration.as_secs_f64());

    response
}

// ------------------------------------------------------------
// METRICS ENDPOINT HANDLER
// ------------------------------------------------------------
pub async fn metrics_handler() -> Result<String, StatusCode> {
    let encoder = TextEncoder::new();
    let metrics = prometheus::gather();
    let mut buffer = Vec::new();

    encoder
        .encode(&metrics, &mut buffer)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    String::from_utf8(buffer).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

// ------------------------------------------------------------
// METRIC HELPERS
// ------------------------------------------------------------
pub struct Metrics;

impl Metrics {
    // --- WebSocket ---
    pub fn websocket_connected() {
        WEBSOCKET_CONNECTIONS_ACTIVE.inc();
    }

    pub fn router_panicked() {
        ROUTER_PANICS_TOTAL.inc();
    }

    pub fn set_router_mailbox_depth(depth: usize) {
        ROUTER_MAILBOX_DEPTH.set(depth as f64);
    }

    pub fn websocket_disconnected() {
        WEBSOCKET_CONNECTIONS_ACTIVE.dec();
    }

    pub fn websocket_message_sent() {
        WEBSOCKET_MESSAGES_TOTAL.with_label_values(&["sent"]).inc();
    }

    pub fn websocket_message_received() {
        WEBSOCKET_MESSAGES_TOTAL
            .with_label_values(&["received"])
            .inc();
    }

    pub fn websocket_message_persisted() {
        WEBSOCKET_MESSAGES_TOTAL
            .with_label_values(&["persisted"])
            .inc();
    }

    pub fn websocket_message_dropped(reason: &str) {
        WEBSOCKET_MESSAGES_DROPPED_TOTAL
            .with_label_values(&[reason])
            .inc();
    }

    // --- Chat ---
    pub fn chat_message_processed(msg_type: &str, duration: std::time::Duration) {
        CHAT_MESSAGES_TOTAL.with_label_values(&[msg_type]).inc();

        CHAT_MESSAGE_PROCESSING_DURATION
            .with_label_values(&[msg_type])
            .observe(duration.as_secs_f64());
    }

    pub fn grpc_request_completed(
        service: &str,
        method: &str,
        status: &str,
        duration: std::time::Duration,
    ) {
        GRPC_REQUESTS_TOTAL
            .with_label_values(&[service, method, status])
            .inc();

        GRPC_REQUEST_DURATION
            .with_label_values(&[service, method])
            .observe(duration.as_secs_f64());
    }

    pub fn observe_db_query(operation: &str, duration: std::time::Duration) {
        DB_QUERY_DURATION_SECONDS
            .with_label_values(&[operation])
            .observe(duration.as_secs_f64());
    }

    /// Records a sync response that stopped early. `reason` is a small closed
    /// set owned by the sync paging loop, never caller input.
    pub fn sync_page_budget_exhausted(reason: &str) {
        SYNC_PAGE_BUDGET_EXHAUSTED_TOTAL
            .with_label_values(&[reason])
            .inc();
    }

    // --- Persistence scheduler ---

    /// Records one storage attempt, including retries. Call once per attempt,
    /// immediately before the write is issued.
    pub fn persistence_attempt(kind: PersistenceKind) {
        PERSISTENCE_METRICS.attempt(kind);
    }

    /// Records one logical persistence outcome with its bounded `outcome` label.
    ///
    /// This is not an attempt denominator: it counts terminal logical results
    /// (success, permanent failure, exhausted retries, rejection) plus retries
    /// that the scheduler chose to schedule. A rejection happens before any
    /// attempt. Use `persistence_attempts_total` for attempt counts.
    pub fn persistence_outcome(kind: PersistenceKind, outcome: PersistenceOutcome) {
        PERSISTENCE_METRICS.outcome(kind, outcome);
    }

    pub fn persistence_succeeded(kind: PersistenceKind) {
        PERSISTENCE_METRICS.succeeded(kind);
    }

    /// A retryable failure; the scheduler intends to try again.
    pub fn persistence_retry(kind: PersistenceKind) {
        PERSISTENCE_METRICS.retry(kind);
    }

    /// A non-retryable failure; retrying cannot succeed.
    pub fn persistence_permanent(kind: PersistenceKind) {
        PERSISTENCE_METRICS.permanent(kind);
    }

    /// The retry budget is spent without a successful write.
    pub fn persistence_exhausted(kind: PersistenceKind) {
        PERSISTENCE_METRICS.exhausted(kind);
    }

    /// Work rejected before a storage attempt (invalid or disallowed input).
    pub fn persistence_rejected(kind: PersistenceKind) {
        PERSISTENCE_METRICS.rejected(kind);
    }

    /// Marks an attempt as in flight. Prefer [`Self::persistence_inflight`],
    /// which decrements automatically when the attempt ends or is cancelled.
    /// Pair every call with [`Self::persistence_inflight_dec`].
    pub fn persistence_inflight_inc(kind: PersistenceKind) {
        PERSISTENCE_METRICS.inflight_inc(kind);
    }

    pub fn persistence_inflight_dec(kind: PersistenceKind) {
        PERSISTENCE_METRICS.inflight_dec(kind);
    }

    /// Marks an attempt as in flight and returns a guard that decrements the
    /// gauge on drop. Use this in scheduler code so cancellation cannot leak.
    pub fn persistence_inflight(kind: PersistenceKind) -> PersistenceInflightGuard {
        PERSISTENCE_METRICS.begin_inflight(kind)
    }

    /// Sets the queued-but-not-started depth for a storage lane.
    pub fn persistence_pending(kind: PersistenceKind, pending: usize) {
        PERSISTENCE_METRICS.set_pending(kind, pending);
    }

    // --- Routing ---

    /// Records one local enqueue attempt per recipient. Room fanout must call
    /// this once per recipient, not once per room message.
    pub fn local_enqueue(kind: RoutingKind, outcome: EnqueueOutcome) {
        ROUTING_METRICS.local_enqueue(kind, outcome);
    }

    /// Observes time spent from routing mailbox enqueue to dequeue.
    pub fn observe_router_wait(kind: RoutingKind, duration: std::time::Duration) {
        ROUTING_METRICS.observe_router_wait(kind, duration);
    }

    // --- Identity ---

    /// Records one identity claim attempt and its bounded outcome.
    ///
    /// `latency` must be `Some` only when an identity-service RPC was actually
    /// attempted; that duration is observed in
    /// `identity_claim_duration_seconds{kind}`. `None` means local admission
    /// rejected the claim before any RPC, so only
    /// `identity_claims_total{kind,outcome}` is incremented.
    pub fn identity_claim(
        kind: RoutingKind,
        outcome: IdentityOutcome,
        latency: Option<std::time::Duration>,
    ) {
        IDENTITY_METRICS.identity_claim(kind, outcome, latency);
    }

    // --- Local persistence worker ---

    /// Records one row outcome. Also exposed as `local_persistence_rows_total`.
    pub fn local_persistence_row(outcome: LocalPersistenceOutcome) {
        LOCAL_PERSISTENCE_METRICS.row(outcome);
    }

    /// Records one mirror, write, mark, publish, or confirmation attempt.
    pub fn local_persistence_rpc_attempt(operation: LocalPersistenceOperation) {
        LOCAL_PERSISTENCE_METRICS.rpc_attempt(operation);
    }

    pub fn local_persistence_pass() {
        LOCAL_PERSISTENCE_METRICS.passes_total.inc();
    }

    pub fn local_persistence_page() {
        LOCAL_PERSISTENCE_METRICS.pages_total.inc();
    }

    pub fn local_persistence_journal_page_failure() {
        LOCAL_PERSISTENCE_METRICS
            .journal_page_failures_total
            .inc();
    }

    pub fn local_persistence_publication_head_below_target() {
        LOCAL_PERSISTENCE_METRICS
            .publication_head_below_target_total
            .inc();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::Registry;

    const WEBSOCKET_MESSAGES_METRIC: &str = "websocket_messages_total";

    /// Reads one counter or gauge series from a registry. Returns `0.0` when
    /// the family or series has not been created yet, which is the normal state
    /// before the first labelled increment.
    fn family_metric_value(registry: &Registry, name: &str, labels: &[(&str, &str)]) -> f64 {
        registry
            .gather()
            .iter()
            .find(|family| family.name() == name)
            .and_then(|family| {
                family.get_metric().iter().find(|metric| {
                    labels.iter().all(|(key, value)| {
                        metric
                            .get_label()
                            .iter()
                            .any(|pair| pair.name() == *key && pair.value() == *value)
                    })
                })
            })
            .map(|metric| {
                if metric.get_counter().is_some() {
                    metric.get_counter().value()
                } else if metric.get_gauge().is_some() {
                    metric.get_gauge().value()
                } else {
                    panic!("metric {name} is not a counter or gauge");
                }
            })
            .unwrap_or(0.0)
    }

    fn global_metric_value(name: &str, labels: &[(&str, &str)]) -> f64 {
        family_metric_value(prometheus::default_registry(), name, labels)
    }

    fn family_histogram_stats(
        registry: &Registry,
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<(u64, f64)> {
        registry
            .gather()
            .iter()
            .find(|family| family.name() == name)
            .and_then(|family| {
                family.get_metric().iter().find(|metric| {
                    labels.iter().all(|(key, value)| {
                        metric
                            .get_label()
                            .iter()
                            .any(|pair| pair.name() == *key && pair.value() == *value)
                    })
                })
            })
            .and_then(|metric| {
                let histogram = metric.get_histogram();
                histogram
                    .is_some()
                    .then(|| (histogram.sample_count(), histogram.sample_sum()))
            })
    }

    /// Builds the same persistence collector family production uses, but on a
    /// private registry so exact assertions cannot collide with other tests or
    /// with scheduler code sharing the default registry.
    fn isolated_families() -> (Registry, PersistenceMetricFamilies) {
        let registry = Registry::new();
        let families = PersistenceMetricFamilies::new(&registry)
            .expect("test persistence metrics should register");

        (registry, families)
    }

    fn isolated_routing_families() -> (Registry, RoutingMetricFamilies) {
        let registry = Registry::new();
        let families =
            RoutingMetricFamilies::new(&registry).expect("test routing metrics should register");

        (registry, families)
    }

    fn isolated_identity_families() -> (Registry, IdentityMetricFamilies) {
        let registry = Registry::new();
        let families =
            IdentityMetricFamilies::new(&registry).expect("test identity metrics should register");

        (registry, families)
    }

    #[test]
    fn websocket_persisted_uses_corrected_direction_label() {
        let before = global_metric_value(WEBSOCKET_MESSAGES_METRIC, &[("direction", "persisted")]);

        Metrics::websocket_message_persisted();

        let after = global_metric_value(WEBSOCKET_MESSAGES_METRIC, &[("direction", "persisted")]);
        assert!(
            after >= before + 1.0,
            "persisted counter must increase monotonically: before={before}, after={after}"
        );

        assert_eq!(
            global_metric_value(WEBSOCKET_MESSAGES_METRIC, &[("direction", "peristed")]),
            0.0,
            "the misspelled direction label must not be emitted"
        );
    }

    #[test]
    fn persistence_attempt_and_success_are_counted() {
        let (registry, metrics) = isolated_families();
        let kind = PersistenceKind::DirectMessage;

        metrics.attempt(kind);
        assert_eq!(
            family_metric_value(
                &registry,
                "persistence_attempts_total",
                &[("kind", kind.as_str())]
            ),
            1.0
        );

        metrics.succeeded(kind);
        assert_eq!(
            family_metric_value(
                &registry,
                "persistence_operations_total",
                &[("kind", kind.as_str()), ("outcome", "success")]
            ),
            1.0
        );
    }

    #[test]
    fn persistence_retry_is_counted_with_retry_outcome() {
        let (registry, metrics) = isolated_families();
        let kind = PersistenceKind::RoomMessage;

        metrics.retry(kind);

        assert_eq!(
            family_metric_value(
                &registry,
                "persistence_operations_total",
                &[("kind", kind.as_str()), ("outcome", "retry")]
            ),
            1.0
        );
    }

    #[test]
    fn persistence_terminal_outcomes_are_labelled() {
        let (registry, metrics) = isolated_families();
        let kind = PersistenceKind::ReadReceipt;

        metrics.permanent(kind);
        metrics.exhausted(kind);
        metrics.rejected(kind);

        for (outcome, expected) in [("permanent", 1.0), ("exhausted", 1.0), ("rejected", 1.0)] {
            assert_eq!(
                family_metric_value(
                    &registry,
                    "persistence_operations_total",
                    &[("kind", kind.as_str()), ("outcome", outcome)]
                ),
                expected,
                "unexpected value for outcome {outcome}"
            );
        }
    }

    #[test]
    fn persistence_inflight_and_pending_gauges_track_depth() {
        let (registry, metrics) = isolated_families();
        let kind = PersistenceKind::DirectMessage;
        let labels = [("kind", kind.as_str())];

        metrics.inflight_inc(kind);
        assert_eq!(
            family_metric_value(&registry, "persistence_inflight", &labels),
            1.0
        );

        metrics.inflight_dec(kind);
        assert_eq!(
            family_metric_value(&registry, "persistence_inflight", &labels),
            0.0
        );

        metrics.set_pending(kind, 7);
        assert_eq!(
            family_metric_value(&registry, "persistence_pending", &labels),
            7.0
        );

        metrics.set_pending(kind, 0);
        assert_eq!(
            family_metric_value(&registry, "persistence_pending", &labels),
            0.0
        );
    }

    #[test]
    fn persistence_inflight_guard_decrements_on_drop() {
        let (registry, metrics) = isolated_families();
        let kind = PersistenceKind::RoomMessage;
        let labels = [("kind", kind.as_str())];

        {
            let _guard = metrics.begin_inflight(kind);
            assert_eq!(
                family_metric_value(&registry, "persistence_inflight", &labels),
                1.0
            );
        }

        assert_eq!(
            family_metric_value(&registry, "persistence_inflight", &labels),
            0.0
        );
    }

    #[test]
    fn local_enqueue_counts_each_recipient_attempt() {
        let (registry, metrics) = isolated_routing_families();
        let cases = [
            (RoutingKind::Direct, EnqueueOutcome::Queued),
            (RoutingKind::Direct, EnqueueOutcome::Full),
            (RoutingKind::Direct, EnqueueOutcome::Closed),
            (RoutingKind::Direct, EnqueueOutcome::Offline),
            (RoutingKind::Room, EnqueueOutcome::Queued),
            (RoutingKind::Room, EnqueueOutcome::Full),
            (RoutingKind::Room, EnqueueOutcome::Closed),
            (RoutingKind::Room, EnqueueOutcome::Offline),
        ];

        for (kind, outcome) in cases {
            // Twice per case: the counter must accumulate per recipient
            // attempt, including each room fanout recipient.
            metrics.local_enqueue(kind, outcome);
            metrics.local_enqueue(kind, outcome);

            assert_eq!(
                family_metric_value(
                    &registry,
                    "local_enqueue_total",
                    &[("kind", kind.as_str()), ("outcome", outcome.as_str())]
                ),
                2.0,
                "unexpected count for {kind:?}/{outcome:?}"
            );
        }
    }

    #[test]
    fn router_wait_is_observed_by_routing_kind() {
        let (registry, metrics) = isolated_routing_families();

        metrics.observe_router_wait(RoutingKind::Direct, std::time::Duration::from_micros(250));
        metrics.observe_router_wait(RoutingKind::Direct, std::time::Duration::from_millis(5));
        metrics.observe_router_wait(RoutingKind::Room, std::time::Duration::from_millis(2));

        let (direct_count, direct_sum) = family_histogram_stats(
            &registry,
            "router_mailbox_wait_seconds",
            &[("kind", RoutingKind::Direct.as_str())],
        )
        .expect("direct routing wait histogram should exist");
        assert_eq!(direct_count, 2);
        assert!(
            (direct_sum - 0.00525).abs() < 1e-9,
            "unexpected direct wait sum: {direct_sum}"
        );

        let (room_count, room_sum) = family_histogram_stats(
            &registry,
            "router_mailbox_wait_seconds",
            &[("kind", RoutingKind::Room.as_str())],
        )
        .expect("room routing wait histogram should exist");
        assert_eq!(room_count, 1);
        assert!(
            (room_sum - 0.002).abs() < 1e-9,
            "unexpected room wait sum: {room_sum}"
        );
    }

    #[test]
    fn identity_claim_counts_and_observes_only_rpc_attempts() {
        let (registry, metrics) = isolated_identity_families();

        metrics.identity_claim(
            RoutingKind::Direct,
            IdentityOutcome::Created,
            Some(std::time::Duration::from_millis(5)),
        );
        metrics.identity_claim(RoutingKind::Direct, IdentityOutcome::Overloaded, None);
        metrics.identity_claim(
            RoutingKind::Room,
            IdentityOutcome::Existing,
            Some(std::time::Duration::from_millis(2)),
        );

        assert_eq!(
            family_metric_value(
                &registry,
                "identity_claims_total",
                &[("kind", "direct"), ("outcome", "created")]
            ),
            1.0
        );
        assert_eq!(
            family_metric_value(
                &registry,
                "identity_claims_total",
                &[("kind", "direct"), ("outcome", "overloaded")]
            ),
            1.0
        );
        assert_eq!(
            family_metric_value(
                &registry,
                "identity_claims_total",
                &[("kind", "room"), ("outcome", "existing")]
            ),
            1.0
        );

        let (direct_count, direct_sum) = family_histogram_stats(
            &registry,
            "identity_claim_duration_seconds",
            &[("kind", "direct")],
        )
        .expect("direct identity claim histogram should exist");
        assert_eq!(direct_count, 1, "local rejection must not be observed");
        assert!((direct_sum - 0.005).abs() < 1e-9);

        let (room_count, room_sum) = family_histogram_stats(
            &registry,
            "identity_claim_duration_seconds",
            &[("kind", "room")],
        )
        .expect("room identity claim histogram should exist");
        assert_eq!(room_count, 1);
        assert!((room_sum - 0.002).abs() < 1e-9);

        assert_eq!(IdentityOutcome::Created.as_str(), "created");
        assert_eq!(IdentityOutcome::Existing.as_str(), "existing");
        assert_eq!(IdentityOutcome::Conflict.as_str(), "conflict");
        assert_eq!(IdentityOutcome::Overloaded.as_str(), "overloaded");
        assert_eq!(IdentityOutcome::Retryable.as_str(), "retryable");
        assert_eq!(IdentityOutcome::Permanent.as_str(), "permanent");
    }

    #[test]
    fn routing_labels_are_stable() {
        assert_eq!(RoutingKind::Direct.as_str(), "direct");
        assert_eq!(RoutingKind::Room.as_str(), "room");

        assert_eq!(EnqueueOutcome::Queued.as_str(), "queued");
        assert_eq!(EnqueueOutcome::Full.as_str(), "full");
        assert_eq!(EnqueueOutcome::Closed.as_str(), "closed");
        assert_eq!(EnqueueOutcome::Offline.as_str(), "offline");
    }

    #[test]
    fn persistence_labels_are_stable() {
        assert_eq!(PersistenceKind::DirectMessage.as_str(), "direct_message");
        assert_eq!(PersistenceKind::RoomMessage.as_str(), "room_message");
        assert_eq!(PersistenceKind::ReadReceipt.as_str(), "read_receipt");

        assert_eq!(PersistenceOutcome::Success.as_str(), "success");
        assert_eq!(PersistenceOutcome::Retry.as_str(), "retry");
        assert_eq!(PersistenceOutcome::Permanent.as_str(), "permanent");
        assert_eq!(PersistenceOutcome::Exhausted.as_str(), "exhausted");
        assert_eq!(PersistenceOutcome::Rejected.as_str(), "rejected");
    }
}
