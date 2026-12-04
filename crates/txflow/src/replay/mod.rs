//! `fund` and `replay` over node-to-client (N2C) LocalTxSubmission
//! (`specs/replay-n2c.md`; FR-016, FR-017, FR-019 to FR-022).
//!
//! A replay keeps a small, fixed set of long-lived connections to one node:
//! up to seven that submit, one transaction at a time each, and one that
//! observes (tip, the outputs of submitted transactions, the mempool). All
//! connections are opened one at a time through a [`Gate`].

pub mod events;
pub mod mempool;
pub mod n2c;
pub mod state;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::context::{ChainContext, ProtocolParams};
use events::EventLog;
use n2c::{classify, Conn, Reason, TxIn, Verdict};
use state::{Graph, ManifestView, Status, TxState};

/// The most connections replay opens to one node, observation included.
pub const MAX_NODE_CONNECTIONS: usize = 8;

/// Spacing between connection attempts, and the backoff after a failure.
const CONNECT_SPACING: Duration = Duration::from_millis(250);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Inputs per `GetUTxOByTxIn` query.
const QUERY_CHUNK: usize = 5_000;

/// Polls that must find an unknown transaction in neither the mempool nor
/// the chain before it is sent again.
const ABSENT_POLLS_BEFORE_RESEND: u32 = 2;

pub type Error = String;

/// Settings for `replay` (and, where they apply, `fund`).
#[derive(Debug, Clone)]
pub struct Options {
    pub socket: PathBuf,
    /// Submitting connections, 1 to `MAX_NODE_CONNECTIONS - 1`.
    pub connections: usize,
    pub reply_timeout: Duration,
    /// Retry rejections for missing inputs for this long (opt-in).
    pub retry_missing_inputs: Option<Duration>,
    pub retry_every: Duration,
    pub poll: Duration,
    /// Watch for inclusion this long after the last submission.
    pub observe_for: Duration,
    /// Give up when connecting to the node has failed this long.
    pub give_up_after: Duration,
    pub max_mempool_fill: f64,
    pub allow_full_mempool: bool,
    /// Schedule option `skip_descendants_of_rejected`.
    pub skip_descendants_of_rejected: bool,
}

/// A manifest ready to submit.
pub struct Run {
    pub manifest: ManifestView,
    pub graph: Graph,
    pub era: u16,
}

impl Run {
    pub fn new(manifest: ManifestView) -> Result<Run, Error> {
        let era = n2c::era_index(&manifest.tx_format)?;
        let graph = Graph::new(&manifest)?;
        Ok(Run {
            manifest,
            graph,
            era,
        })
    }
}

/// FR-022: refuse a fresh context whose era, network or protocol parameters
/// differ from the manifest's. The manifest records only the parameters its
/// transactions depend on, so only those are compared.
pub fn check_context(manifest: &ManifestView, context: &ChainContext) -> Result<(), Error> {
    if context.era != manifest.era {
        return Err(format!(
            "the context is for era `{}`, the manifest for `{}`; materialise again",
            context.era, manifest.era
        ));
    }
    if context.magic != manifest.network_magic {
        return Err(format!(
            "the context is for network magic {}, the manifest for {}",
            context.magic, manifest.network_magic
        ));
    }
    let recorded = manifest
        .pparams
        .as_object()
        .ok_or("the manifest's `pparams` is not an object")?;
    let mut fresh = serde_json::to_value(&context.pparams).map_err(|e| e.to_string())?;
    if let Value::Object(fields) = &mut fresh {
        fields.retain(|k, _| recorded.contains_key(k));
    }
    let fresh: ProtocolParams = serde_json::from_value(fresh).map_err(|e| e.to_string())?;
    let hash = crate::materialise::pparams_hash(&fresh);
    if hash != manifest.pparams_hash {
        return Err(format!(
            "the protocol parameters changed since materialise ({} now, {} in the manifest); \
             materialise again",
            hash, manifest.pparams_hash
        ));
    }
    Ok(())
}

/// What replay knows, shared between its tasks. Never held across an await.
struct Shared {
    states: Vec<TxState>,
    /// Jobs waiting in each submitting connection's queue.
    queues: Vec<usize>,
    released: u64,
    log: EventLog,
}

type Sh = Arc<Mutex<Shared>>;

fn lock(sh: &Sh) -> std::sync::MutexGuard<'_, Shared> {
    // A panicking task leaves the data usable for the report.
    sh.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn emit(&mut self, event: &str, fields: Value) {
        if let Err(e) = self.log.emit(event, fields) {
            eprintln!("txflow: cannot write the event log: {e}");
        }
    }
}

fn tx_fields(graph: &Graph, ix: usize) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("tx".into(), Value::from(graph.txs[ix].name.clone()));
    m.insert("tx_id".into(), Value::from(graph.txs[ix].tx_id.clone()));
    m
}

fn with(mut base: serde_json::Map<String, Value>, extra: Value) -> Value {
    if let Value::Object(o) = extra {
        base.extend(o);
    }
    Value::Object(base)
}

/// Opens connections one at a time, at least `CONNECT_SPACING` apart, and
/// retries failures with exponential backoff, for at most `give_up_after`:
/// then the node is taken to be gone and the run ends ([`Gate::gave_up`]).
struct Gate {
    socket: PathBuf,
    magic: u64,
    give_up_after: Duration,
    last: tokio::sync::Mutex<Option<Instant>>,
    /// Why connecting was given up, once it was.
    dead: watch::Sender<Option<String>>,
}

impl Gate {
    fn new(socket: PathBuf, magic: u64, give_up_after: Duration) -> Gate {
        Gate {
            socket,
            magic,
            give_up_after,
            last: tokio::sync::Mutex::new(None),
            dead: watch::Sender::new(None),
        }
    }

    /// Why connecting was given up, if it was.
    fn gave_up(&self) -> Option<String> {
        self.dead.borrow().clone()
    }

    /// A connection; `None` once `stop` is set, or once connecting has failed
    /// for `give_up_after` (then [`Gate::gave_up`] says why).
    async fn open(&self, conn: usize, sh: &Sh, stop: &mut watch::Receiver<bool>) -> Option<Conn> {
        let mut backoff = BACKOFF_FIRST;
        let since = Instant::now();
        loop {
            if self.gave_up().is_some() {
                return None;
            }
            if *stop.borrow() {
                return None;
            }
            let attempt = {
                let mut last = self.last.lock().await;
                if let Some(at) = *last {
                    tokio::time::sleep_until(at + CONNECT_SPACING).await;
                }
                let result = Conn::open(&self.socket, self.magic).await;
                *last = Some(Instant::now());
                result
            };
            match attempt {
                Ok(c) => {
                    lock(sh).emit("connect", json!({ "conn": conn }));
                    return Some(c);
                }
                Err(reason) => {
                    if since.elapsed() >= self.give_up_after {
                        let why = format!(
                            "could not connect to the node for {} s (last: {reason}); giving up",
                            since.elapsed().as_secs()
                        );
                        lock(sh).emit("gave_up", json!({ "conn": conn, "reason": why }));
                        self.dead.send_replace(Some(why));
                        return None;
                    }
                    lock(sh).emit(
                        "connect_failed",
                        json!({ "conn": conn, "reason": reason, "retry_in_ms": backoff.as_millis() as u64 }),
                    );
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = stop.changed() => {}
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }
}

/// A transaction for a submitting connection.
#[derive(Debug, Clone, Copy)]
struct Job {
    ix: usize,
    /// The scheduled offset, for scheduled sends; `None` for a retry or resend.
    at_ms: Option<u64>,
}

struct Ctx {
    graph: Arc<Graph>,
    sh: Sh,
    gate: Arc<Gate>,
    senders: Vec<mpsc::UnboundedSender<Job>>,
    opts: Options,
    era: u16,
}

/// Queue a job on a connection (the caller holds the lock).
fn enqueue(ctx: &Ctx, s: &mut Shared, conn: usize, job: Job) {
    s.queues[conn] += 1;
    // A closed queue means replay is ending; the job is simply not sent.
    let _ = ctx.senders[conn].send(job);
}

/// One submitting connection: takes jobs in order, one in flight at a time.
async fn submitter(
    id: usize,
    ctx: Arc<Ctx>,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    mut stop: watch::Receiver<bool>,
    mut conn: Option<Conn>,
) {
    loop {
        let job = tokio::select! {
            job = jobs.recv() => match job { Some(job) => job, None => break },
            _ = stop.changed() => break,
        };
        let ix = job.ix;
        {
            let mut s = lock(&ctx.sh);
            if job.at_ms.is_none() && s.states[ix].on_chain_slot.is_some() {
                // A retry or resend of something already included.
                if s.states[ix].busy() || matches!(s.states[ix].status, Status::Queued) {
                    s.states[ix].status = Status::Accepted;
                }
                s.queues[id] = s.queues[id].saturating_sub(1);
                continue;
            }
            // A transaction the node already accepted is never skipped: its
            // ancestors were valid then.
            if ctx.opts.skip_descendants_of_rejected && !s.states[ix].accepted {
                if let Some(a) = state::rejected_ancestor(&ctx.graph, &s.states, ix) {
                    s.states[ix].status = Status::Skipped(a);
                    let fields = with(
                        tx_fields(&ctx.graph, ix),
                        json!({ "rejected_ancestor": ctx.graph.txs[a].name }),
                    );
                    s.emit("skipped", fields);
                    s.queues[id] = s.queues[id].saturating_sub(1);
                    continue;
                }
            }
        }
        if conn.is_none() {
            conn = ctx.gate.open(id, &ctx.sh, &mut stop).await;
            if conn.is_none() {
                lock(&ctx.sh).queues[id] = 0;
                break;
            }
        }
        let attempt = {
            let mut s = lock(&ctx.sh);
            let now = s.log.now_ms();
            let st = &mut s.states[ix];
            st.status = Status::InFlight;
            st.attempts += 1;
            st.in_flight += 1;
            st.conn = Some(id);
            st.first_sent_ms = st.first_sent_ms.or(now);
            st.last_sent_ms = now;
            let attempt = st.attempts;
            let fields = with(
                tx_fields(&ctx.graph, ix),
                json!({ "conn": id, "at_ms": job.at_ms, "attempt": attempt }),
            );
            s.emit("sent", fields);
            attempt
        };
        let started = Instant::now();
        let c = conn.as_mut().expect("connected above");
        let reply = tokio::time::timeout(
            ctx.opts.reply_timeout,
            c.submit(ctx.era, &ctx.graph.txs[ix].cbor),
        )
        .await;
        let reply_ms = started.elapsed().as_millis() as u64;
        let mut broken = false;
        {
            let mut s = lock(&ctx.sh);
            // A connection's load counts its submission in flight, so that a
            // connection blocked on a full mempool gets no new work.
            s.queues[id] = s.queues[id].saturating_sub(1);
            s.states[ix].reply_ms = Some(reply_ms);
            s.states[ix].in_flight = s.states[ix].in_flight.saturating_sub(1);
            // Another copy of this transaction (a repeated send) already
            // accepted, or still awaiting its reply, settles it: a duplicate's
            // failure is logged but does not change its status.
            let kept = s.states[ix].kept_after_failure();
            let base = tx_fields(&ctx.graph, ix);
            match reply {
                Ok(Ok(Verdict::Accepted)) => {
                    s.states[ix].status = Status::Accepted;
                    s.states[ix].accepted = true;
                    s.emit(
                        "accepted",
                        with(base, json!({ "conn": id, "reply_ms": reply_ms })),
                    );
                }
                Ok(Ok(Verdict::Rejected(raw))) => {
                    let reason = classify(&raw);
                    let now = s.log.now_ms().unwrap_or(0);
                    let retry = match ctx.opts.retry_missing_inputs {
                        Some(_) if kept.is_some() => false,
                        Some(limit) if reason != Reason::Other => {
                            let since = *s.states[ix].retry_since_ms.get_or_insert(now);
                            now - since <= limit.as_millis() as i64
                                && state::retry_worthwhile(&ctx.graph, &s.states, ix, &reason)
                        }
                        _ => false,
                    };
                    let missing: Vec<String> = match &reason {
                        Reason::BadInputs(m) => m.iter().map(TxIn::to_string).collect(),
                        _ => Vec::new(),
                    };
                    s.emit(
                        "rejected",
                        with(
                            base,
                            json!({
                                "conn": id,
                                "reply_ms": reply_ms,
                                "attempt": attempt,
                                "reason": reason.as_str(),
                                "missing": missing,
                                "retry": retry,
                                "duplicate": kept.is_some(),
                                "reason_cbor": hex::encode(&raw),
                            }),
                        ),
                    );
                    if let Some(status) = kept {
                        s.states[ix].status = status;
                    } else if retry {
                        s.states[ix].status = Status::Retrying;
                        let ctx2 = ctx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(ctx2.opts.retry_every).await;
                            let mut s = lock(&ctx2.sh);
                            if s.states[ix].status == Status::Retrying {
                                s.states[ix].status = Status::Queued;
                                enqueue(&ctx2, &mut s, id, Job { ix, at_ms: None });
                            }
                        });
                    } else {
                        s.states[ix].status = Status::Rejected(reason, raw);
                    }
                }
                Ok(Err(e)) => {
                    s.states[ix].status = kept.unwrap_or(Status::Unknown);
                    s.emit(
                        "disconnect",
                        with(
                            base,
                            json!({ "conn": id, "reason": e, "waited_ms": reply_ms }),
                        ),
                    );
                    broken = true;
                }
                Err(_) => {
                    s.states[ix].status = kept.unwrap_or(Status::Unknown);
                    s.emit(
                        "timeout",
                        with(base, json!({ "conn": id, "waited_ms": reply_ms })),
                    );
                    broken = true;
                }
            }
        }
        if broken {
            // LocalTxSubmission cannot abandon a request: start afresh.
            if let Some(c) = conn.take() {
                c.close().await;
            }
        }
    }
    if let Some(c) = conn {
        c.close().await;
    }
}

/// One observation: the tip, which awaited outputs exist, unknown
/// transactions in the mempool, and the mempool's size.
async fn poll_once(ctx: &Ctx, conn: &mut Conn, observer_id: usize) -> Result<(), Error> {
    let (txins, unknown): (Vec<TxIn>, Vec<usize>) = {
        let s = lock(&ctx.sh);
        let mut txins = Vec::new();
        let mut unknown = Vec::new();
        for (ix, st) in s.states.iter().enumerate() {
            if st.awaiting_chain() {
                txins.extend(ctx.graph.outputs(ix));
                if st.status == Status::Unknown {
                    unknown.push(ix);
                }
            }
        }
        (txins, unknown)
    };
    conn.acquire().await?;
    let slot = conn.tip_slot().await?;
    let mut present = BTreeSet::new();
    for chunk in txins.chunks(QUERY_CHUNK) {
        present.extend(conn.utxos_present(ctx.era, chunk).await?);
    }
    conn.release().await?;
    {
        let mut s = lock(&ctx.sh);
        let mut seen = BTreeSet::new();
        for txin in &present {
            if let Some(p) = ctx.graph.producer(txin) {
                seen.insert(p);
            }
        }
        for p in seen {
            for t in state::mark_on_chain(&ctx.graph, &mut s.states, p, slot) {
                if matches!(s.states[t].status, Status::Unknown | Status::Retrying) {
                    s.states[t].status = Status::Accepted;
                }
                let fields = with(tx_fields(&ctx.graph, t), json!({ "tip_slot": slot }));
                s.emit("on_chain", fields);
            }
        }
    }
    for ix in unknown {
        if lock(&ctx.sh).states[ix].on_chain_slot.is_some() {
            continue;
        }
        let in_mempool = conn.has_tx(ctx.era, &ctx.graph.txs[ix].id).await?;
        let mut s = lock(&ctx.sh);
        if s.states[ix].status != Status::Unknown {
            continue;
        }
        if in_mempool {
            s.states[ix].status = Status::Accepted;
            s.states[ix].accepted = true;
            let fields = with(
                tx_fields(&ctx.graph, ix),
                json!({ "resolved_by": "mempool" }),
            );
            s.emit("accepted", fields);
        } else {
            s.states[ix].absent_polls += 1;
            if s.states[ix].absent_polls >= ABSENT_POLLS_BEFORE_RESEND {
                s.states[ix].absent_polls = 0;
                s.states[ix].status = Status::Queued;
                let c = s.states[ix].conn.unwrap_or(0).min(ctx.senders.len() - 1);
                let fields = with(tx_fields(&ctx.graph, ix), json!({ "conn": c }));
                s.emit("resend", fields);
                enqueue(ctx, &mut s, c, Job { ix, at_ms: None });
            }
        }
    }
    let sizes = conn.mempool_sizes().await?;
    lock(&ctx.sh).emit(
        "mempool",
        json!({
            "conn": observer_id,
            "tip_slot": slot,
            "capacity_bytes": sizes.capacity_bytes,
            "size_bytes": sizes.size_bytes,
            "txs": sizes.txs,
        }),
    );
    Ok(())
}

async fn observer(ctx: Arc<Ctx>, mut conn: Conn, id: usize, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(ctx.opts.poll) => {}
            _ = stop.changed() => break,
        }
        if let Err(e) = poll_once(&ctx, &mut conn, id).await {
            lock(&ctx.sh).emit("disconnect", json!({ "conn": id, "reason": e }));
            conn.close().await;
            match ctx.gate.open(id, &ctx.sh, &mut stop).await {
                Some(c) => conn = c,
                None => return,
            }
        }
    }
    // One last look, so that inclusions since the last poll count.
    let _ = poll_once(&ctx, &mut conn, id).await;
    conn.close().await;
}

/// Which transactions have an output on chain now, as of the tip's slot.
async fn present_now(
    conn: &mut Conn,
    graph: &Graph,
    era: u16,
    txs: &[usize],
) -> Result<(u64, BTreeSet<usize>), Error> {
    let txins: Vec<TxIn> = txs.iter().flat_map(|&ix| graph.outputs(ix)).collect();
    conn.acquire().await?;
    let slot = conn.tip_slot().await?;
    let mut found = BTreeSet::new();
    for chunk in txins.chunks(QUERY_CHUNK) {
        for txin in conn.utxos_present(era, chunk).await? {
            if let Some(p) = graph.producer(&txin) {
                found.insert(p);
            }
        }
    }
    conn.release().await?;
    Ok((slot, found))
}

async fn tip_slot(conn: &mut Conn) -> Result<u64, Error> {
    conn.acquire().await?;
    let slot = conn.tip_slot().await?;
    conn.release().await?;
    Ok(slot)
}

/// Refuse to start on a mempool fuller than allowed; record its size.
async fn check_mempool(conn: &mut Conn, sh: &Sh, opts: &Options, id: usize) -> Result<(), Error> {
    let sizes = conn.mempool_sizes().await?;
    lock(sh).emit(
        "mempool",
        json!({
            "conn": id,
            "capacity_bytes": sizes.capacity_bytes,
            "size_bytes": sizes.size_bytes,
            "txs": sizes.txs,
        }),
    );
    if sizes.fill() > opts.max_mempool_fill && !opts.allow_full_mempool {
        return Err(format!(
            "the node's mempool is {:.0}% full ({} of {} bytes, {} transactions), above \
             --max-mempool-fill {:.0}%; wait for it to drain, or pass --allow-full-mempool",
            sizes.fill() * 100.0,
            sizes.size_bytes,
            sizes.capacity_bytes,
            sizes.txs,
            opts.max_mempool_fill * 100.0
        ));
    }
    Ok(())
}

/// Wait until the tip reaches the manifest's start slot (if any).
async fn wait_for_start(conn: &mut Conn, start: Option<u64>) -> Result<u64, Error> {
    loop {
        let slot = tip_slot(conn).await?;
        match start {
            Some(start) if slot < start => tokio::time::sleep(Duration::from_secs(1)).await,
            _ => return Ok(slot),
        }
    }
}

/// The end of a run: each transaction's outcome, and the counts.
#[derive(Debug, Default)]
pub struct Report {
    pub counts: std::collections::BTreeMap<String, usize>,
    pub results: Vec<Value>,
    /// Set when the run ended early because the node could not be reached.
    pub gave_up: Option<String>,
}

fn report(graph: &Graph, s: &mut Shared, which: impl Fn(usize) -> bool) -> Report {
    let mut rep = Report::default();
    for ix in 0..graph.txs.len() {
        if !which(ix) {
            continue;
        }
        let st = s.states[ix].clone();
        let (outcome, causes) = state::outcome(&st);
        *rep.counts.entry(outcome.to_string()).or_default() += 1;
        let (reason, reason_cbor) = match &st.status {
            Status::Rejected(r, raw) => (Some(r.as_str()), Some(hex::encode(raw))),
            _ => (None, None),
        };
        let fields = with(
            tx_fields(graph, ix),
            json!({
                "outcome": outcome,
                "causes": causes,
                "at_ms": st.at_ms,
                "first_sent_ms": st.first_sent_ms,
                "last_sent_ms": st.last_sent_ms,
                "reply_ms": st.reply_ms,
                "attempts": st.attempts,
                "on_chain_slot": st.on_chain_slot,
                "reason": reason,
                "reason_cbor": reason_cbor,
            }),
        );
        s.emit("outcome", fields.clone());
        rep.results.push(fields);
    }
    s.emit("end", json!({ "outcomes": rep.counts }));
    rep
}

/// `txflow fund`: submit the funding transactions in order on one
/// connection, then wait until every one is observed on chain (FR-016).
/// Funding already on chain is not sent again.
pub async fn fund(
    run: Run,
    opts: Options,
    timeout: Duration,
    log: EventLog,
) -> Result<Report, Error> {
    let graph = Arc::new(run.graph);
    let funding: Vec<usize> = (0..graph.txs.len())
        .filter(|&ix| graph.txs[ix].funding)
        .collect();
    let sh: Sh = Arc::new(Mutex::new(Shared {
        states: vec![TxState::new(); graph.txs.len()],
        queues: Vec::new(),
        released: 0,
        log,
    }));
    let gate = Gate::new(
        opts.socket.clone(),
        run.manifest.network_magic.into(),
        opts.give_up_after,
    );
    let (_stop_tx, mut stop) = watch::channel(false);
    let mut conn = gate
        .open(0, &sh, &mut stop)
        .await
        .ok_or_else(|| gate.gave_up().unwrap_or_else(|| "could not connect".into()))?;
    let result = fund_on(&mut conn, &graph, &sh, &opts, run.era, &funding, timeout).await;
    conn.close().await;
    let mut s = lock(&sh);
    let rep = report(&graph, &mut s, |ix| graph.txs[ix].funding);
    if let Err(e) = s.log.finish() {
        eprintln!("txflow: cannot write the event log: {e}");
    }
    result.map(|()| rep)
}

async fn fund_on(
    conn: &mut Conn,
    graph: &Graph,
    sh: &Sh,
    opts: &Options,
    era: u16,
    funding: &[usize],
    timeout: Duration,
) -> Result<(), Error> {
    let (slot, found) = present_now(conn, graph, era, funding).await?;
    {
        let mut s = lock(sh);
        s.log.start(Instant::now()).map_err(|e| e.to_string())?;
        s.emit(
            "start",
            json!({ "utc": utc_now(), "tip_slot": slot, "connections": 1 }),
        );
        for &ix in found.iter() {
            for t in state::mark_on_chain(graph, &mut s.states, ix, slot) {
                let fields = with(tx_fields(graph, t), json!({ "tip_slot": slot }));
                s.emit("on_chain", fields);
            }
        }
    }
    let todo: Vec<usize> = funding
        .iter()
        .copied()
        .filter(|&ix| lock(sh).states[ix].on_chain_slot.is_none())
        .collect();
    if todo.is_empty() {
        return Ok(());
    }
    check_mempool(conn, sh, opts, 0).await?;
    // A funding transaction the mempool already holds (a rerun after an
    // interrupted `fund`) is not sent again.
    let mut todo_unsent = Vec::new();
    for &ix in &todo {
        if conn.has_tx(era, &graph.txs[ix].id).await? {
            let mut s = lock(sh);
            s.states[ix].status = Status::Accepted;
            let fields = with(tx_fields(graph, ix), json!({ "resolved_by": "mempool" }));
            s.emit("accepted", fields);
        } else {
            todo_unsent.push(ix);
        }
    }
    let todo = todo_unsent;
    // Each funding transaction spends the previous one's change, which the
    // mempool holds: send them back to back, stop at the first rejection.
    for &ix in &todo {
        {
            let mut s = lock(sh);
            let now = s.log.now_ms();
            let st = &mut s.states[ix];
            st.status = Status::InFlight;
            st.attempts += 1;
            st.first_sent_ms = now;
            st.last_sent_ms = now;
            let fields = with(tx_fields(graph, ix), json!({ "conn": 0, "attempt": 1 }));
            s.emit("sent", fields);
        }
        let started = Instant::now();
        let reply =
            tokio::time::timeout(opts.reply_timeout, conn.submit(era, &graph.txs[ix].cbor)).await;
        let reply_ms = started.elapsed().as_millis() as u64;
        let mut s = lock(sh);
        s.states[ix].reply_ms = Some(reply_ms);
        let base = tx_fields(graph, ix);
        match reply {
            Ok(Ok(Verdict::Accepted)) => {
                s.states[ix].status = Status::Accepted;
                s.emit(
                    "accepted",
                    with(base, json!({ "conn": 0, "reply_ms": reply_ms })),
                );
            }
            Ok(Ok(Verdict::Rejected(raw))) => {
                let reason = classify(&raw);
                s.emit(
                    "rejected",
                    with(
                        base,
                        json!({ "conn": 0, "reply_ms": reply_ms, "reason": reason.as_str(), "reason_cbor": hex::encode(&raw) }),
                    ),
                );
                let name = graph.txs[ix].name.clone();
                s.states[ix].status = Status::Rejected(reason, raw);
                return Err(format!(
                    "the node rejected funding transaction `{name}`; nothing else was sent"
                ));
            }
            Ok(Err(e)) => {
                s.states[ix].status = Status::Unknown;
                s.emit("disconnect", with(base, json!({ "conn": 0, "reason": e })));
                return Err(format!(
                    "connection lost while submitting `{}`",
                    graph.txs[ix].name
                ));
            }
            Err(_) => {
                s.states[ix].status = Status::Unknown;
                s.emit(
                    "timeout",
                    with(base, json!({ "conn": 0, "waited_ms": reply_ms })),
                );
                return Err(format!(
                    "no reply to `{}` within the reply timeout",
                    graph.txs[ix].name
                ));
            }
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        tokio::time::sleep(opts.poll).await;
        let (slot, found) = present_now(conn, graph, era, funding).await?;
        let mut s = lock(sh);
        for &ix in found.iter() {
            for t in state::mark_on_chain(graph, &mut s.states, ix, slot) {
                let fields = with(tx_fields(graph, t), json!({ "tip_slot": slot }));
                s.emit("on_chain", fields);
            }
        }
        if funding
            .iter()
            .all(|&ix| s.states[ix].on_chain_slot.is_some())
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("funding not observed on chain before the timeout".to_string());
        }
    }
}

/// `txflow replay`: release each send at time 0 plus its offset, observe,
/// and assign outcomes. `sends` are (manifest index, offset in ms), in time
/// order.
pub async fn replay(
    run: Run,
    sends: Vec<(usize, u64)>,
    opts: Options,
    log: EventLog,
) -> Result<Report, Error> {
    if opts.connections == 0 || opts.connections >= MAX_NODE_CONNECTIONS {
        return Err(format!(
            "--connections must be 1 to {}: at most {MAX_NODE_CONNECTIONS} connections to a \
             node, one of them observing",
            MAX_NODE_CONNECTIONS - 1
        ));
    }
    let graph = Arc::new(run.graph);
    let n = graph.txs.len();
    let sh: Sh = Arc::new(Mutex::new(Shared {
        states: vec![TxState::new(); n],
        queues: vec![0; opts.connections],
        released: 0,
        log,
    }));
    // Whatever happens, write the events (a refusal before time 0 included).
    let outcome: Result<Report, Error> = async {
        let gate = Arc::new(Gate::new(
            opts.socket.clone(),
            run.manifest.network_magic.into(),
            opts.give_up_after,
        ));
        let mut dead = gate.dead.subscribe();
        let (stop_tx, mut stop) = watch::channel(false);
        let observer_id = opts.connections;
        let mut obs = gate
            .open(observer_id, &sh, &mut stop)
            .await
            .ok_or_else(|| gate.gave_up().unwrap_or_else(|| "could not connect".into()))?;

        // FR-016: funding must be on chain. A funding transaction counts once
        // any of its outputs is seen, or a later one in its chain is.
        let funding: Vec<usize> = (0..n).filter(|&ix| graph.txs[ix].funding).collect();
        let (slot, found) = present_now(&mut obs, &graph, run.era, &funding).await?;
        {
            let mut s = lock(&sh);
            for &ix in found.iter() {
                state::mark_on_chain(&graph, &mut s.states, ix, slot);
            }
            if let Some(&missing) = funding
                .iter()
                .find(|&&ix| s.states[ix].on_chain_slot.is_none())
            {
                return Err(format!(
                    "funding transaction `{}` is not on chain (none of its outputs, or of \
                     later funding transactions, is unspent); run `txflow fund` first, or \
                     materialise again if this run already spent its funding",
                    graph.txs[missing].name
                ));
            }
        }
        check_mempool(&mut obs, &sh, &opts, observer_id).await?;
        // Open every submitting connection before time 0, one at a time, so
        // that the first releases do not wait for connects.
        let mut conns = Vec::with_capacity(opts.connections);
        for id in 0..opts.connections {
            conns.push(gate.open(id, &sh, &mut stop).await);
        }
        if let Some(why) = gate.gave_up() {
            return Err(why);
        }
        let start_slot = run.manifest.slots.and_then(|s| s.start);
        let slot = wait_for_start(&mut obs, start_slot).await?;
        let t0 = Instant::now();
        // The tip was already past the start: windows counted from the start
        // have that much less room (or none).
        let late_slots = start_slot.map(|start| slot.saturating_sub(start));
        if let Some(late) = late_slots.filter(|&l| l > 0) {
            eprintln!(
                "txflow: the tip (slot {slot}) is {late} slots past the manifest's start slot; \
                 validity windows that count from the start have that much less room"
            );
        }
        {
            let mut s = lock(&sh);
            s.log.start(t0).map_err(|e| e.to_string())?;
            s.emit(
                "start",
                json!({
                    "utc": utc_now(),
                    "tip_slot": slot,
                    "start_slot": start_slot,
                    "late_slots": late_slots,
                    "connections": opts.connections,
                    "experiment": run.manifest.experiment,
                    "run_id": run.manifest.run_id,
                    "ir_hash": run.manifest.ir_hash,
                    "sends": sends.len(),
                }),
            );
        }

        let mut receivers = Vec::new();
        let mut senders = Vec::new();
        for _ in 0..opts.connections {
            let (tx, rx) = mpsc::unbounded_channel();
            senders.push(tx);
            receivers.push(rx);
        }
        let ctx = Arc::new(Ctx {
            graph: graph.clone(),
            sh: sh.clone(),
            gate: gate.clone(),
            senders,
            opts: opts.clone(),
            era: run.era,
        });
        let mut tasks = Vec::new();
        for ((id, rx), conn) in receivers.into_iter().enumerate().zip(conns) {
            tasks.push(tokio::spawn(submitter(
                id,
                ctx.clone(),
                rx,
                stop.clone(),
                conn,
            )));
        }
        tasks.push(tokio::spawn(observer(
            ctx.clone(),
            obs,
            observer_id,
            stop.clone(),
        )));

        // Release each send at its time.
        for &(ix, at_ms) in &sends {
            tokio::select! {
                _ = tokio::time::sleep_until(t0 + Duration::from_millis(at_ms)) => {}
                _ = dead.changed() => break,
            }
            let mut s = lock(&sh);
            s.released += 1;
            let released = s.released;
            let conn = state::choose_conn(&graph, &s.states, ix, &s.queues);
            let st = &mut s.states[ix];
            st.released = released;
            st.at_ms = st.at_ms.or(Some(at_ms));
            st.conn = Some(conn);
            // A copy already awaiting its reply keeps the tx in flight.
            if st.in_flight == 0 {
                st.status = Status::Queued;
            }
            enqueue(
                &ctx,
                &mut s,
                conn,
                Job {
                    ix,
                    at_ms: Some(at_ms),
                },
            );
        }

        // Wait until nothing is left to submit, then observe for the window or
        // until every accepted transaction is on chain.
        let mut last_busy = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let s = lock(&sh);
            let busy = s.states.iter().any(TxState::busy);
            let waiting = s
                .states
                .iter()
                .any(|st| st.on_chain_slot.is_none() && st.status == Status::Accepted);
            drop(s);
            // The node is gone: what is still pending stays unresolved.
            if gate.gave_up().is_some() {
                break;
            }
            if busy {
                last_busy = Instant::now();
                continue;
            }
            if !waiting || last_busy.elapsed() >= opts.observe_for {
                break;
            }
        }
        let _ = stop_tx.send(true);
        for task in tasks {
            let _ = task.await;
        }
        let mut s = lock(&sh);
        let released: Vec<bool> = s.states.iter().map(|st| st.released > 0).collect();
        let mut rep = report(&graph, &mut s, |ix| released[ix]);
        rep.gave_up = gate.gave_up();
        Ok(rep)
    }
    .await;
    if let Err(e) = lock(&sh).log.finish() {
        eprintln!("txflow: cannot write the event log: {e}");
    }
    outcome
}

/// Wall-clock time as RFC 3339 UTC with milliseconds (no date crate needed).
fn utc_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let ms = now.as_millis() as i64;
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian
/// (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_node_that_cannot_be_reached_is_given_up() {
        let sh: Sh = Arc::new(Mutex::new(Shared {
            states: Vec::new(),
            queues: Vec::new(),
            released: 0,
            log: EventLog::new(Box::new(std::io::sink())),
        }));
        let gate = Gate::new("/nonexistent/node.socket".into(), 164, Duration::ZERO);
        let (_stop_tx, mut stop) = watch::channel(false);
        assert!(gate.open(0, &sh, &mut stop).await.is_none());
        assert!(gate.gave_up().unwrap().contains("giving up"));
        // Every later open gives up at once.
        assert!(gate.open(1, &sh, &mut stop).await.is_none());
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_781), (2026, 11, 24));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }
}
