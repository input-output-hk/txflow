//! Node-to-client (N2C) connection to a node socket, and the messages that
//! Pallas 1.4.0 does not encode for the Dijkstra era (`specs/replay-n2c.md`,
//! "Encodings Pallas 1.4.0 lacks").

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use pallas_codec::minicbor::{self, decode, encode, Decoder, Encoder};
use pallas_codec::utils::AnyCbor;
use pallas_network::miniprotocols::handshake::{self, n2c, Confirmation};
use pallas_network::miniprotocols::localstate::{self, queries_v16};
use pallas_network::miniprotocols::localtxsubmission::{EraTx, GenericClient, Response};
use pallas_network::miniprotocols::{
    Point, PROTOCOL_N2C_HANDSHAKE, PROTOCOL_N2C_STATE_QUERY, PROTOCOL_N2C_TX_MONITOR,
    PROTOCOL_N2C_TX_SUBMISSION,
};
use pallas_network::multiplexer::{Bearer, ChannelBuffer, Plexer, RunningPlexer};

/// How long a connect plus handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one query or mempool request may take before the connection is
/// treated as broken.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard-fork era index of a manifest's `tx_format`.
pub fn era_index(tx_format: &str) -> Result<u16, String> {
    match tx_format {
        "conway" => Ok(6),
        "dijkstra" => Ok(7),
        other => Err(format!("no N2C era index known for tx format `{other}`")),
    }
}

/// One N2C connection with every mini-protocol replay uses.
pub struct Conn {
    plexer: RunningPlexer,
    pub submit: GenericClient<EraTx, RawReject>,
    pub query: localstate::Client,
    pub monitor: ChannelBuffer,
}

impl Conn {
    /// Connect and complete the handshake (any N2C version from 10 up).
    pub async fn open(socket: &Path, magic: u64) -> Result<Conn, String> {
        let bearer = tokio::time::timeout(HANDSHAKE_TIMEOUT, Bearer::connect_unix(socket))
            .await
            .map_err(|_| "connect timed out".to_string())?
            .map_err(|e| format!("connect: {e}"))?;
        let mut plexer = Plexer::new(bearer);
        let hs = plexer.subscribe_client(PROTOCOL_N2C_HANDSHAKE);
        let sq = plexer.subscribe_client(PROTOCOL_N2C_STATE_QUERY);
        let mo = plexer.subscribe_client(PROTOCOL_N2C_TX_MONITOR);
        let tx = plexer.subscribe_client(PROTOCOL_N2C_TX_SUBMISSION);
        let running = plexer.spawn();
        let mut client = handshake::N2CClient::new(hs);
        let versions = n2c::VersionTable::v10_and_above(magic);
        let refused =
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, client.handshake(versions)).await {
                Ok(Ok(Confirmation::Accepted(..))) => None,
                Ok(Ok(other)) => Some(format!("handshake refused: {other:?}")),
                Ok(Err(e)) => Some(format!("handshake: {e}")),
                Err(_) => Some("handshake timed out".to_string()),
            };
        if let Some(reason) = refused {
            running.abort().await;
            return Err(reason);
        }
        Ok(Conn {
            plexer: running,
            submit: GenericClient::new(tx),
            query: localstate::Client::new(sq),
            monitor: ChannelBuffer::new(mo),
        })
    }

    pub async fn close(self) {
        self.plexer.abort().await;
    }

    /// Submit one transaction and wait for the node's verdict.
    pub async fn submit(&mut self, era: u16, cbor: &[u8]) -> Result<Verdict, String> {
        match self.submit.submit_tx(EraTx(era, cbor.to_vec())).await {
            Ok(Response::Accepted) => Ok(Verdict::Accepted),
            Ok(Response::Rejected(RawReject(raw))) => Ok(Verdict::Rejected(raw)),
            Err(e) => Err(format!("{e}")),
        }
    }

    /// Acquire the node's current ledger state for a series of queries.
    pub async fn acquire(&mut self) -> Result<(), String> {
        timed(self.query.acquire(None)).await
    }

    pub async fn release(&mut self) -> Result<(), String> {
        timed(self.query.send_release()).await
    }

    /// The tip's slot (0 at origin). Needs an acquired state.
    pub async fn tip_slot(&mut self) -> Result<u64, String> {
        match timed(queries_v16::get_chain_point(&mut self.query)).await? {
            Point::Origin => Ok(0),
            Point::Specific(slot, _) => Ok(slot),
        }
    }

    /// Which of `txins` are unspent outputs. Needs an acquired state.
    pub async fn utxos_present(
        &mut self,
        era: u16,
        txins: &[TxIn],
    ) -> Result<BTreeSet<TxIn>, String> {
        let reply = timed(self.query.query_any(utxo_by_txin_query(era, txins))).await?;
        utxo_reply_keys(reply.raw_bytes())
    }

    /// Whether the mempool holds this transaction (LocalTxMonitor `HasTx`).
    pub async fn has_tx(&mut self, era: u16, tx_id: &[u8]) -> Result<bool, String> {
        self.monitor_acquire().await?;
        self.monitor_send(&Monitor::HasTx(era, tx_id.to_vec()))
            .await?;
        let reply = self.monitor_recv().await?;
        self.monitor_send(&Monitor::Release).await?;
        match reply {
            Monitor::ReplyHasTx(b) => Ok(b),
            other => Err(format!("unexpected mempool reply {other:?}")),
        }
    }

    /// The mempool's capacity, size in bytes and transaction count.
    pub async fn mempool_sizes(&mut self) -> Result<MempoolSizes, String> {
        self.monitor_acquire().await?;
        self.monitor_send(&Monitor::GetSizes).await?;
        let reply = self.monitor_recv().await?;
        self.monitor_send(&Monitor::Release).await?;
        match reply {
            Monitor::ReplySizes(s) => Ok(s),
            other => Err(format!("unexpected mempool reply {other:?}")),
        }
    }

    /// One snapshot of the mempool: its sizes and every transaction in it, as
    /// era and CBOR (LocalTxMonitor `NextTx` until the snapshot is
    /// exhausted). One round trip per transaction.
    pub async fn mempool_txs(&mut self) -> Result<(MempoolSizes, Vec<(u16, Vec<u8>)>), String> {
        self.monitor_acquire().await?;
        self.monitor_send(&Monitor::GetSizes).await?;
        let sizes = match self.monitor_recv().await? {
            Monitor::ReplySizes(s) => s,
            other => return Err(format!("unexpected mempool reply {other:?}")),
        };
        let mut txs = Vec::new();
        loop {
            self.monitor_send(&Monitor::NextTx).await?;
            match self.monitor_recv().await? {
                Monitor::ReplyNextTx(Some(tx)) => txs.push(tx),
                Monitor::ReplyNextTx(None) => break,
                other => return Err(format!("unexpected mempool reply {other:?}")),
            }
        }
        self.monitor_send(&Monitor::Release).await?;
        Ok((sizes, txs))
    }

    async fn monitor_acquire(&mut self) -> Result<(), String> {
        self.monitor_send(&Monitor::Acquire).await?;
        match self.monitor_recv().await? {
            Monitor::Acquired => Ok(()),
            other => Err(format!("unexpected mempool reply {other:?}")),
        }
    }

    async fn monitor_send(&mut self, msg: &Monitor) -> Result<(), String> {
        timed(self.monitor.send_msg_chunks(msg)).await
    }

    async fn monitor_recv(&mut self) -> Result<Monitor, String> {
        timed(self.monitor.recv_full_msg::<Monitor>()).await
    }
}

async fn timed<T, E: std::fmt::Display>(
    f: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(QUERY_TIMEOUT, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("no reply".to_string()),
    }
}

/// The node's verdict on one submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Accepted,
    /// The rejection as the node sent it (CBOR).
    Rejected(Vec<u8>),
}

/// A transaction input: transaction id (32 bytes) and output index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxIn(pub [u8; 32], pub u64);

impl TxIn {
    /// Parse `<tx id hex>#<index>`.
    pub fn parse(text: &str) -> Result<TxIn, String> {
        let (id, ix) = text
            .split_once('#')
            .ok_or_else(|| format!("`{text}` is not `<tx id>#<index>`"))?;
        let ix = ix
            .parse()
            .map_err(|_| format!("`{text}`: bad output index"))?;
        Ok(TxIn(tx_id_bytes(id)?, ix))
    }
}

impl std::fmt::Display for TxIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", hex::encode(self.0), self.1)
    }
}

/// A 64-digit hex transaction id as bytes.
pub fn tx_id_bytes(hex_id: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(hex_id).map_err(|_| format!("`{hex_id}` is not hex"))?;
    bytes
        .try_into()
        .map_err(|_| format!("`{hex_id}` is not a 32-byte transaction id"))
}

/// A rejection kept as raw CBOR: Pallas 1.4.0's typed decoder stops at Conway.
#[derive(Debug)]
pub struct RawReject(pub Vec<u8>);

impl<'b, C> minicbor::Decode<'b, C> for RawReject {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let start = d.position();
        d.skip()?;
        Ok(RawReject(d.input()[start..d.position()].to_vec()))
    }
}

impl<C> minicbor::Encode<C> for RawReject {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.writer_mut()
            .write_all(&self.0)
            .map_err(encode::Error::write)?;
        Ok(())
    }
}

impl From<String> for RawReject {
    fn from(s: String) -> Self {
        RawReject(s.into_bytes())
    }
}

/// What a rejection says, as far as replay acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// `AllInputsAreSpent`: none of the spent inputs is in the ledger.
    AllInputsSpent,
    /// `BadInputsUTxO`: these inputs (spent, collateral or reference) are missing.
    BadInputs(Vec<TxIn>),
    /// Anything else; the raw CBOR is kept in the event.
    Other,
}

impl Reason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Reason::AllInputsSpent => "all_inputs_spent",
            Reason::BadInputs(_) => "bad_inputs",
            Reason::Other => "other",
        }
    }
}

/// Classify a Dijkstra rejection, `[[era, [error, ...]]]`. Observed shapes
/// (Musashi, Leios prototype `rc-2026w45`): `AllInputsAreSpent` is `[3]`;
/// `BadInputsUTxO` is `[1, [1, [0, [1, set]]]]` (LedgerFailure, UtxowFailure,
/// UtxoFailure, BadInputsUTxO). Any error naming missing inputs makes the
/// rejection one about missing inputs: the errors that follow from a missing
/// input (value not conserved, collateral) come with it.
pub fn classify(raw: &[u8]) -> Reason {
    errors(raw)
        .map(|errors| {
            let mut missing = Vec::new();
            let mut all_spent = false;
            for e in &errors {
                if e == &[0x81, 0x03] {
                    all_spent = true;
                } else if let Some(mut inputs) = bad_inputs(e) {
                    missing.append(&mut inputs);
                }
            }
            if !missing.is_empty() {
                missing.sort();
                missing.dedup();
                Reason::BadInputs(missing)
            } else if all_spent {
                Reason::AllInputsSpent
            } else {
                Reason::Other
            }
        })
        .unwrap_or(Reason::Other)
}

/// The raw CBOR of each error in `[[era, [error, ...]]]`.
fn errors(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut d = Decoder::new(raw);
    if d.array().ok()? != Some(1) || d.array().ok()? != Some(2) {
        return None;
    }
    d.u64().ok()?;
    let n = d.array().ok()??;
    let mut out = Vec::new();
    for _ in 0..n {
        let start = d.position();
        d.skip().ok()?;
        out.push(raw[start..d.position()].to_vec());
    }
    Some(out)
}

/// The inputs of `[1, [1, [0, [1, set]]]]`, or `None` for any other error.
fn bad_inputs(error: &[u8]) -> Option<Vec<TxIn>> {
    let mut d = Decoder::new(error);
    for tag in [1u64, 1, 0, 1] {
        if d.array().ok()? != Some(2) || d.u64().ok()? != tag {
            return None;
        }
    }
    read_txin_set(&mut d).ok()
}

/// `#6.258([txin...])` or `[txin...]`, txin = `[bytes .size 32, uint]`.
fn read_txin_set(d: &mut Decoder<'_>) -> Result<Vec<TxIn>, decode::Error> {
    if d.datatype()? == minicbor::data::Type::Tag {
        d.tag()?;
    }
    let n = d
        .array()?
        .ok_or_else(|| decode::Error::message("indefinite input set"))?;
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        out.push(read_txin(d)?);
    }
    Ok(out)
}

fn read_txin(d: &mut Decoder<'_>) -> Result<TxIn, decode::Error> {
    d.array()?;
    let id: [u8; 32] = d
        .bytes()?
        .try_into()
        .map_err(|_| decode::Error::message("tx id is not 32 bytes"))?;
    Ok(TxIn(id, d.u64()?))
}

/// `[0, [0, [era, [15, #6.258([txin...])]]]]`: LedgerQuery (BlockQuery (era,
/// GetUTxOByTxIn)).
pub fn utxo_by_txin_query(era: u16, txins: &[TxIn]) -> AnyCbor {
    let mut e = Encoder::new(Vec::new());
    // Writing into a Vec cannot fail.
    let _ = (|| -> Result<(), encode::Error<std::convert::Infallible>> {
        e.array(2)?.u16(0)?;
        e.array(2)?.u16(0)?;
        e.array(2)?.u16(era)?;
        e.array(2)?.u16(15)?;
        e.tag(minicbor::data::Tag::new(258))?;
        e.array(txins.len() as u64)?;
        for TxIn(id, ix) in txins {
            e.array(2)?.bytes(id)?.u64(*ix)?;
        }
        Ok(())
    })();
    AnyCbor::from_raw_bytes(e.into_writer())
}

/// The keys of the UTxO map in a `QueryIfCurrent` reply: `[map]` when the
/// era matches, anything else when it does not.
pub fn utxo_reply_keys(raw: &[u8]) -> Result<BTreeSet<TxIn>, String> {
    let mismatch = || {
        format!(
            "unexpected UTxO reply (era mismatch?): {}",
            hex::encode(&raw[..raw.len().min(80)])
        )
    };
    let mut d = Decoder::new(raw);
    if d.array().map_err(|_| mismatch())? != Some(1) {
        return Err(mismatch());
    }
    let mut keys = BTreeSet::new();
    let mut entry = |d: &mut Decoder<'_>| -> Result<(), String> {
        keys.insert(read_txin(d).map_err(|e| e.to_string())?);
        d.skip().map_err(|e| e.to_string())
    };
    // The node writes the map definite or indefinite (both seen on Musashi).
    match d.map().map_err(|_| mismatch())? {
        Some(n) => {
            for _ in 0..n {
                entry(&mut d)?;
            }
        }
        None => {
            while d.datatype().map_err(|e| e.to_string())? != minicbor::data::Type::Break {
                entry(&mut d)?;
            }
        }
    }
    Ok(keys)
}

/// A transaction's id: the hash of its body, the first element of its CBOR.
pub fn tx_id_of(cbor: &[u8]) -> Result<[u8; 32], String> {
    let mut d = Decoder::new(cbor);
    let body = (|| {
        d.array()?;
        let start = d.position();
        d.skip()?;
        Ok::<_, decode::Error>(start..d.position())
    })()
    .map_err(|e| format!("transaction CBOR: {e}"))?;
    let hash = pallas_crypto::hash::Hasher::<256>::hash(&cbor[body]);
    let mut id = [0u8; 32];
    id.copy_from_slice(hash.as_ref());
    Ok(id)
}

/// Mempool capacity and contents (LocalTxMonitor `GetSizes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MempoolSizes {
    pub capacity_bytes: u64,
    pub size_bytes: u64,
    pub txs: u64,
}

impl MempoolSizes {
    pub fn fill(&self) -> f64 {
        if self.capacity_bytes == 0 {
            0.0
        } else {
            self.size_bytes as f64 / self.capacity_bytes as f64
        }
    }
}

/// LocalTxMonitor messages, encoded here: Pallas 1.4.0 sends `HasTx` ids as
/// text, and the node closes the connection.
#[derive(Debug)]
enum Monitor {
    Acquire,
    Acquired,
    Release,
    HasTx(u16, Vec<u8>),
    ReplyHasTx(bool),
    GetSizes,
    ReplySizes(MempoolSizes),
    NextTx,
    /// `[era, #6.24(bytes .cbor tx)]`, or nothing at the snapshot's end.
    ReplyNextTx(Option<(u16, Vec<u8>)>),
}

impl minicbor::Encode<()> for Monitor {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut (),
    ) -> Result<(), encode::Error<W::Error>> {
        match self {
            Monitor::Acquire => {
                e.array(1)?.u16(1)?;
            }
            Monitor::Release => {
                e.array(1)?.u16(3)?;
            }
            // The id is era-wrapped, `[era, txid]`.
            Monitor::HasTx(era, id) => {
                e.array(2)?.u16(7)?;
                e.array(2)?.u16(*era)?.bytes(id)?;
            }
            Monitor::GetSizes => {
                e.array(1)?.u16(9)?;
            }
            Monitor::NextTx => {
                e.array(1)?.u16(5)?;
            }
            Monitor::Acquired
            | Monitor::ReplyHasTx(_)
            | Monitor::ReplySizes(_)
            | Monitor::ReplyNextTx(_) => {
                return Err(encode::Error::message("a reply is never sent"));
            }
        }
        Ok(())
    }
}

impl<'b> minicbor::Decode<'b, ()> for Monitor {
    fn decode(d: &mut Decoder<'b>, _: &mut ()) -> Result<Self, decode::Error> {
        let len = d.array()?;
        match d.u16()? {
            6 => {
                if len == Some(1) {
                    return Ok(Monitor::ReplyNextTx(None));
                }
                d.array()?;
                let era = d.u16()?;
                if d.tag()?.as_u64() != 24 {
                    return Err(decode::Error::message("mempool tx not tagged 24"));
                }
                Ok(Monitor::ReplyNextTx(Some((era, d.bytes()?.to_vec()))))
            }
            2 => {
                d.u64()?;
                Ok(Monitor::Acquired)
            }
            8 => Ok(Monitor::ReplyHasTx(d.bool()?)),
            10 => {
                // [capacity, size, count]; newer nodes may add fields.
                let n = d.array()?.unwrap_or(0);
                let mut v = Vec::new();
                for _ in 0..n {
                    match d.datatype()? {
                        minicbor::data::Type::U8
                        | minicbor::data::Type::U16
                        | minicbor::data::Type::U32
                        | minicbor::data::Type::U64 => v.push(d.u64()?),
                        _ => d.skip()?,
                    }
                }
                if v.len() < 3 {
                    return Err(decode::Error::message("short mempool sizes"));
                }
                Ok(Monitor::ReplySizes(MempoolSizes {
                    capacity_bytes: v[0],
                    size_bytes: v[1],
                    txs: v[2],
                }))
            }
            t => Err(decode::Error::message(format!(
                "unexpected tx-monitor message {t}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Rejections captured from Musashi (Leios prototype rc-2026w45), 2026-11-24.
    const ALL_SPENT: &str = "818207818103";
    // BadInputsUTxO naming three inputs, followed by other errors (truncated
    // after the first error's input set and re-closed: 1 error).
    const BAD_INPUTS: &str = "818207818201820182008201d901028382582004e44e667a5a41e04e55783594b5124f36165a1c31f5c6e7c2aa0aeaf6a9dc15008258202d5a635d257ff0a3b1876126e81359e97d79136683a0803d9f4fd3ea1d1c24c706825820ec49649f5b2565513bd25212dc666b688bebfbe25847bfe6996849c6f9e382da182d";

    #[test]
    fn all_inputs_spent() {
        assert_eq!(
            classify(&hex::decode(ALL_SPENT).unwrap()),
            Reason::AllInputsSpent
        );
    }

    #[test]
    fn bad_inputs_names_the_inputs() {
        let Reason::BadInputs(inputs) = classify(&hex::decode(BAD_INPUTS).unwrap()) else {
            panic!("not bad inputs");
        };
        let shown: Vec<String> = inputs.iter().map(|i| i.to_string()).collect();
        assert_eq!(
            shown,
            [
                "04e44e667a5a41e04e55783594b5124f36165a1c31f5c6e7c2aa0aeaf6a9dc15#0",
                "2d5a635d257ff0a3b1876126e81359e97d79136683a0803d9f4fd3ea1d1c24c7#6",
                "ec49649f5b2565513bd25212dc666b688bebfbe25847bfe6996849c6f9e382da#45",
            ]
        );
    }

    #[test]
    fn anything_else_is_other() {
        assert_eq!(
            classify(&[0x81, 0x82, 0x07, 0x81, 0x82, 0x05, 0x00]),
            Reason::Other
        );
        assert_eq!(classify(b"not cbor"), Reason::Other);
    }

    #[test]
    fn utxo_query_shape() {
        let id = [0xab; 32];
        let q = utxo_by_txin_query(7, &[TxIn(id, 2)]);
        let mut expected =
            hex::decode("82008200820782 0f d90102 81 82 5820".replace(' ', "")).unwrap();
        expected.extend_from_slice(&id);
        expected.push(0x02);
        assert_eq!(q.raw_bytes(), &expected[..]);
    }

    #[test]
    fn utxo_reply_keys_reads_the_map() {
        // [{[h'ab..', 2]: <anything>}]
        let mut raw = hex::decode("81a1825820").unwrap();
        raw.extend_from_slice(&[0xab; 32]);
        raw.extend_from_slice(&[0x02, 0x00]);
        let keys = utxo_reply_keys(&raw).unwrap();
        assert_eq!(keys.into_iter().collect::<Vec<_>>(), [TxIn([0xab; 32], 2)]);
        // The same, as an indefinite map.
        let mut raw = hex::decode("81bf825820").unwrap();
        raw.extend_from_slice(&[0xab; 32]);
        raw.extend_from_slice(&[0x02, 0x00, 0xff]);
        let keys = utxo_reply_keys(&raw).unwrap();
        assert_eq!(keys.into_iter().collect::<Vec<_>>(), [TxIn([0xab; 32], 2)]);
        assert!(utxo_reply_keys(&[0x80]).is_err());
    }

    #[test]
    fn mempool_messages() {
        let mut e = Encoder::new(Vec::new());
        e.encode(Monitor::HasTx(7, vec![0x01; 32])).unwrap();
        let mut expected = hex::decode("8207820758 20".replace(' ', "")).unwrap();
        expected.extend_from_slice(&[0x01; 32]);
        assert_eq!(e.into_writer(), expected);
        let sizes: Monitor =
            minicbor::decode(&hex::decode("820a831a003fc0001a0001e0f019013a").unwrap()).unwrap();
        let Monitor::ReplySizes(s) = sizes else {
            panic!("not sizes")
        };
        assert_eq!(
            (s.capacity_bytes, s.size_bytes, s.txs),
            (4_177_920, 123_120, 314)
        );
        let mut e = Encoder::new(Vec::new());
        e.encode(Monitor::NextTx).unwrap();
        assert_eq!(e.into_writer(), [0x81, 0x05]);
        let end: Monitor = minicbor::decode(&[0x81, 0x06]).unwrap();
        assert!(matches!(end, Monitor::ReplyNextTx(None)));
        // [6, [7, 24(h'8400a0f5f6')]]
        let one: Monitor =
            minicbor::decode(&hex::decode("82068207d818458400a0f5f6").unwrap()).unwrap();
        let Monitor::ReplyNextTx(Some((era, tx))) = one else {
            panic!("not a transaction")
        };
        assert_eq!((era, tx), (7, vec![0x84, 0x00, 0xa0, 0xf5, 0xf6]));
    }

    #[test]
    fn tx_id_hashes_the_body() {
        // [{}, {}, true, null]: the body is the empty map `a0`.
        let id = tx_id_of(&[0x84, 0xa0, 0xa0, 0xf5, 0xf6]).unwrap();
        let expected = pallas_crypto::hash::Hasher::<256>::hash(&[0xa0]);
        assert_eq!(&id[..], expected.as_ref());
        assert!(tx_id_of(&[0x01]).is_err());
    }
}
