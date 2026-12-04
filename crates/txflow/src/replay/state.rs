//! What replay knows about each transaction, and the rules it applies: which
//! connection a send goes to, whether a rejection is retried, whether a send
//! is skipped, and the outcome at the end. Pure functions, no I/O.

use std::collections::HashMap;

use serde::Deserialize;

use super::n2c::{tx_id_bytes, Reason, TxIn};

/// The parts of a manifest replay reads (the manifest itself is written by
/// [`crate::materialise`] and is not read back elsewhere).
#[derive(Deserialize, Debug)]
pub struct ManifestView {
    pub experiment: String,
    pub ir_hash: String,
    pub run_id: String,
    pub era: String,
    pub tx_format: String,
    pub network_magic: u32,
    pub pparams: serde_json::Value,
    pub pparams_hash: String,
    #[serde(default)]
    pub slots: Option<SlotsView>,
    pub txs: Vec<TxView>,
}

#[derive(Deserialize, Debug, Clone, Copy)]
pub struct SlotsView {
    #[serde(default)]
    pub start: Option<u64>,
}

#[derive(Deserialize, Debug)]
pub struct TxView {
    pub name: String,
    pub kind: String,
    pub tx_id: String,
    pub inputs: Vec<InputView>,
    #[serde(default)]
    pub reference_inputs: Vec<InputView>,
    pub outputs: Vec<u64>,
    #[serde(default)]
    pub collateral: Option<String>,
    pub cbor_hex: String,
}

#[derive(Deserialize, Debug)]
pub struct InputView {
    pub utxo: String,
}

/// A manifest transaction as replay uses it.
#[derive(Debug)]
pub struct Tx {
    pub name: String,
    pub tx_id: String,
    pub id: [u8; 32],
    pub funding: bool,
    pub cbor: Vec<u8>,
    pub outputs: u64,
    /// Manifest transactions whose outputs this one spends or reads
    /// (inputs, reference inputs, collateral), each once.
    pub parents: Vec<usize>,
}

/// Every manifest transaction, with its parents and children.
#[derive(Debug)]
pub struct Graph {
    pub txs: Vec<Tx>,
    pub children: Vec<Vec<usize>>,
    by_id: HashMap<[u8; 32], usize>,
    by_name: HashMap<String, usize>,
}

impl Graph {
    pub fn new(manifest: &ManifestView) -> Result<Graph, String> {
        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        for (ix, tx) in manifest.txs.iter().enumerate() {
            by_id.insert(tx_id_bytes(&tx.tx_id)?, ix);
            by_name.insert(tx.name.clone(), ix);
        }
        let mut txs = Vec::with_capacity(manifest.txs.len());
        let mut children = vec![Vec::new(); manifest.txs.len()];
        for (ix, tx) in manifest.txs.iter().enumerate() {
            let mut parents = Vec::new();
            let spent = tx
                .inputs
                .iter()
                .chain(&tx.reference_inputs)
                .map(|i| &i.utxo);
            for utxo in spent.chain(tx.collateral.as_ref()) {
                let TxIn(id, _) = TxIn::parse(utxo).map_err(|e| format!("{}: {e}", tx.name))?;
                if let Some(&p) = by_id.get(&id) {
                    if p != ix && !parents.contains(&p) {
                        parents.push(p);
                        children[p].push(ix);
                    }
                }
            }
            let cbor = hex::decode(&tx.cbor_hex).map_err(|_| format!("{}: cbor_hex", tx.name))?;
            txs.push(Tx {
                name: tx.name.clone(),
                tx_id: tx.tx_id.clone(),
                id: tx_id_bytes(&tx.tx_id)?,
                funding: tx.kind == "funding",
                cbor,
                outputs: tx.outputs.len() as u64,
                parents,
            });
        }
        Ok(Graph {
            txs,
            children,
            by_id,
            by_name,
        })
    }

    pub fn by_name(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// The manifest transaction that creates this output, if any.
    pub fn producer(&self, txin: &TxIn) -> Option<usize> {
        self.by_id.get(&txin.0).copied()
    }

    /// Every output of a transaction.
    pub fn outputs(&self, ix: usize) -> impl Iterator<Item = TxIn> + '_ {
        let tx = &self.txs[ix];
        (0..tx.outputs).map(move |i| TxIn(tx.id, i))
    }
}

/// Where a transaction is in its submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No send has released it yet.
    NotSent,
    /// Released, waiting in a connection's queue.
    Queued,
    /// Submitted, waiting for the node's reply.
    InFlight,
    Accepted,
    /// Rejected for good, with the classified reason and the raw reply.
    Rejected(Reason, Vec<u8>),
    /// Rejected for missing inputs that a pending transaction will create;
    /// it will be submitted again.
    Retrying,
    /// No reply (timeout or broken connection): may or may not be in the
    /// mempool. The observer resolves it.
    Unknown,
    /// Not sent: an ancestor was rejected and the schedule asks to skip
    /// descendants of rejected transactions.
    Skipped(usize),
}

#[derive(Debug, Clone)]
pub struct TxState {
    pub status: Status,
    /// Connection the transaction was last assigned to.
    pub conn: Option<usize>,
    /// Order in which transactions were released (for affinity), 0 = never.
    pub released: u64,
    /// Scheduled offset of the first send, ms after time 0.
    pub at_ms: Option<u64>,
    /// First and last submission, ms after time 0.
    pub first_sent_ms: Option<i64>,
    pub last_sent_ms: Option<i64>,
    /// Reply time of the last submission, ms.
    pub reply_ms: Option<u64>,
    pub attempts: u32,
    /// Tip slot of the poll that first saw it on chain (or a descendant).
    pub on_chain_slot: Option<u64>,
    /// When the first retry for missing inputs began, ms after time 0.
    pub retry_since_ms: Option<i64>,
    /// Polls that found an unknown transaction neither in the mempool nor on chain.
    pub absent_polls: u32,
    /// The node accepted it at least once (a later send of the same
    /// transaction is rejected as a duplicate and must not undo that).
    pub accepted: bool,
    /// Submissions of it awaiting the node's reply, on any connection.
    pub in_flight: u32,
}

impl TxState {
    pub fn new() -> TxState {
        TxState {
            status: Status::NotSent,
            conn: None,
            released: 0,
            at_ms: None,
            first_sent_ms: None,
            last_sent_ms: None,
            reply_ms: None,
            attempts: 0,
            on_chain_slot: None,
            retry_since_ms: None,
            absent_polls: 0,
            accepted: false,
            in_flight: 0,
        }
    }

    /// Submitted at least once and not yet seen on chain: the observer looks
    /// for its outputs.
    pub fn awaiting_chain(&self) -> bool {
        self.attempts > 0 && self.on_chain_slot.is_none()
    }

    /// Still on its way: released and without a final verdict or inclusion.
    pub fn pending(&self) -> bool {
        self.on_chain_slot.is_none()
            && matches!(
                self.status,
                Status::Queued
                    | Status::InFlight
                    | Status::Accepted
                    | Status::Retrying
                    | Status::Unknown
            )
    }

    /// The status a failed submission (rejected, timed out, disconnected)
    /// leaves when another submission of the same transaction already settles
    /// it: `Accepted` once the node accepted any copy, `InFlight` while
    /// another copy awaits its reply. `None`: the failure decides.
    pub fn kept_after_failure(&self) -> Option<Status> {
        if self.accepted {
            Some(Status::Accepted)
        } else if self.in_flight > 0 {
            Some(Status::InFlight)
        } else {
            None
        }
    }

    /// Replay still has work to do for it (a submission ahead).
    pub fn busy(&self) -> bool {
        self.on_chain_slot.is_none()
            && matches!(
                self.status,
                Status::Queued | Status::InFlight | Status::Retrying | Status::Unknown
            )
    }
}

impl Default for TxState {
    fn default() -> Self {
        TxState::new()
    }
}

/// The connection a released transaction goes to: that of its most recently
/// released parent still pending, so that one connection submits parent
/// before child; otherwise the connection with the shortest queue (lowest
/// index on ties). Parents already on chain do not pin it.
pub fn choose_conn(graph: &Graph, states: &[TxState], ix: usize, queue_lens: &[usize]) -> usize {
    let pinned = graph.txs[ix]
        .parents
        .iter()
        .filter(|&&p| states[p].pending())
        .filter_map(|&p| states[p].conn.map(|c| (states[p].released, c)))
        .max();
    match pinned {
        Some((_, conn)) if conn < queue_lens.len() => conn,
        _ => queue_lens
            .iter()
            .enumerate()
            .min_by_key(|&(i, len)| (*len, i))
            .map(|(i, _)| i)
            .unwrap_or(0),
    }
}

/// Whether a rejection for missing inputs is worth retrying: some missing
/// input is an output of a manifest transaction that is still pending.
/// `AllInputsAreSpent` names no inputs; it stands for all the spent inputs.
pub fn retry_worthwhile(graph: &Graph, states: &[TxState], ix: usize, reason: &Reason) -> bool {
    let pending_producer = |txin: &TxIn| {
        graph
            .producer(txin)
            .is_some_and(|p| p != ix && states[p].pending())
    };
    match reason {
        Reason::BadInputs(missing) => missing.iter().any(pending_producer),
        Reason::AllInputsSpent => graph.txs[ix].parents.iter().any(|&p| states[p].pending()),
        Reason::Other => false,
    }
}

/// The nearest rejected ancestor (rejected for good and not on chain), if any.
pub fn rejected_ancestor(graph: &Graph, states: &[TxState], ix: usize) -> Option<usize> {
    let mut stack: Vec<usize> = graph.txs[ix].parents.clone();
    let mut seen = vec![false; graph.txs.len()];
    while let Some(p) = stack.pop() {
        if std::mem::replace(&mut seen[p], true) {
            continue;
        }
        let state = &states[p];
        if state.on_chain_slot.is_some() {
            continue;
        }
        if matches!(state.status, Status::Rejected(..) | Status::Skipped(_)) {
            return Some(p);
        }
        stack.extend(&graph.txs[p].parents);
    }
    None
}

/// Mark a transaction on chain as of `slot`, with every ancestor not yet
/// marked (a child cannot be included before its parents). Returns the
/// transactions newly marked.
pub fn mark_on_chain(graph: &Graph, states: &mut [TxState], ix: usize, slot: u64) -> Vec<usize> {
    let mut marked = Vec::new();
    let mut stack = vec![ix];
    while let Some(t) = stack.pop() {
        if states[t].on_chain_slot.is_some() {
            continue;
        }
        states[t].on_chain_slot = Some(slot);
        marked.push(t);
        stack.extend(&graph.txs[t].parents);
    }
    marked
}

/// A transaction's outcome at the end of observation (FR-021, partly), with
/// its causes.
pub fn outcome(state: &TxState) -> (&'static str, Vec<String>) {
    if state.on_chain_slot.is_some() {
        return ("included", Vec::new());
    }
    match &state.status {
        Status::NotSent => ("not sent", Vec::new()),
        Status::Skipped(_) => ("skipped", vec!["rejected ancestor".to_string()]),
        Status::Rejected(reason, _) => ("rejected", vec![reason.as_str().to_string()]),
        Status::Accepted => ("not seen", vec!["accepted".to_string()]),
        Status::Unknown => ("not seen", vec!["no reply from the node".to_string()]),
        Status::Retrying => ("not seen", vec!["still waiting for inputs".to_string()]),
        Status::Queued | Status::InFlight => ("not seen", vec!["not submitted".to_string()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> String {
        hex::encode([n; 32])
    }

    /// fund/0 → a → b → c, and d spends fund/0 too.
    fn graph() -> Graph {
        let tx = |name: &str, n: u8, kind: &str, inputs: Vec<String>| TxView {
            name: name.to_string(),
            kind: kind.to_string(),
            tx_id: id(n),
            inputs: inputs.into_iter().map(|utxo| InputView { utxo }).collect(),
            reference_inputs: Vec::new(),
            outputs: vec![1, 2],
            collateral: None,
            cbor_hex: "80".to_string(),
        };
        let manifest = ManifestView {
            experiment: "x".into(),
            ir_hash: "h".into(),
            run_id: "r".into(),
            era: "dijkstra".into(),
            tx_format: "dijkstra".into(),
            network_magic: 164,
            pparams: serde_json::Value::Null,
            pparams_hash: "p".into(),
            slots: None,
            txs: vec![
                tx("fund/0", 1, "funding", vec![format!("{}#0", id(9))]),
                tx("a", 2, "experiment", vec![format!("{}#0", id(1))]),
                tx("b", 3, "experiment", vec![format!("{}#0", id(2))]),
                tx("c", 4, "experiment", vec![format!("{}#1", id(3))]),
                tx("d", 5, "experiment", vec![format!("{}#1", id(1))]),
            ],
        };
        Graph::new(&manifest).unwrap()
    }

    #[test]
    fn parents_and_children() {
        let g = graph();
        assert_eq!(g.txs[3].parents, [2]);
        assert_eq!(g.children[0], [1, 4]);
        assert!(g.txs[0].parents.is_empty());
        assert_eq!(g.outputs(1).count(), 2);
    }

    #[test]
    fn affinity_follows_pending_parent_only() {
        let g = graph();
        let mut s = vec![TxState::new(); 5];
        s[0].on_chain_slot = Some(1);
        s[0].conn = Some(2);
        s[1].status = Status::Accepted;
        s[1].conn = Some(1);
        s[1].released = 1;
        // b follows its pending parent a to connection 1, whatever the queues.
        assert_eq!(choose_conn(&g, &s, 2, &[0, 5, 0]), 1);
        // d's only parent is on chain: shortest queue.
        assert_eq!(choose_conn(&g, &s, 4, &[3, 5, 0]), 2);
        assert_eq!(choose_conn(&g, &s, 4, &[0, 5, 0]), 0);
    }

    #[test]
    fn retry_only_while_a_producer_is_pending() {
        let g = graph();
        let mut s = vec![TxState::new(); 5];
        let missing = Reason::BadInputs(vec![TxIn([2; 32], 0)]);
        s[1].status = Status::InFlight;
        assert!(retry_worthwhile(&g, &s, 2, &missing));
        assert!(retry_worthwhile(&g, &s, 2, &Reason::AllInputsSpent));
        s[1].status = Status::Rejected(Reason::Other, Vec::new());
        assert!(!retry_worthwhile(&g, &s, 2, &missing));
        assert!(!retry_worthwhile(&g, &s, 2, &Reason::AllInputsSpent));
        // An input from outside the manifest is never worth waiting for.
        let outside = Reason::BadInputs(vec![TxIn([9; 32], 0)]);
        assert!(!retry_worthwhile(&g, &s, 2, &outside));
        assert!(!retry_worthwhile(&g, &s, 2, &Reason::Other));
    }

    #[test]
    fn a_duplicate_failure_keeps_an_earlier_acceptance() {
        let mut st = TxState::new();
        assert_eq!(st.kept_after_failure(), None);
        st.in_flight = 1;
        assert_eq!(st.kept_after_failure(), Some(Status::InFlight));
        st.in_flight = 0;
        st.accepted = true;
        assert_eq!(st.kept_after_failure(), Some(Status::Accepted));
    }

    #[test]
    fn rejected_ancestors_and_inclusion() {
        let g = graph();
        let mut s = vec![TxState::new(); 5];
        s[1].status = Status::Rejected(Reason::Other, Vec::new());
        assert_eq!(rejected_ancestor(&g, &s, 3), Some(1));
        assert_eq!(rejected_ancestor(&g, &s, 4), None);
        // Seeing c on chain marks b, a and fund/0 too; a is then no rejected ancestor.
        assert_eq!(mark_on_chain(&g, &mut s, 3, 70), [3, 2, 1, 0]);
        assert_eq!(rejected_ancestor(&g, &s, 3), None);
        assert_eq!(outcome(&s[1]).0, "included");
        s[4].status = Status::Accepted;
        assert_eq!(outcome(&s[4]), ("not seen", vec!["accepted".to_string()]));
    }
}
