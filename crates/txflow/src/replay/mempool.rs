//! `txflow mempool`: watch a node's mempool over one N2C connection.
//!
//! Each poll writes one tab-separated line: the time, and the mempool's
//! capacity, size in bytes and transaction count (LocalTxMonitor
//! `GetSizes`). With a census, the same snapshot's transactions are also
//! read (`NextTx`) and counted by class: ours (in a given manifest), each
//! exact size asked for, and other. A census costs one round trip per
//! transaction in the mempool, so poll no faster than it completes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use super::n2c::{tx_id_of, Conn, MempoolSizes};

pub struct WatchOptions {
    pub socket: PathBuf,
    pub magic: u64,
    pub every: Duration,
    /// Poll until this much time has passed; zero takes one sample.
    pub duration: Duration,
    pub census: Option<Census>,
}

/// How a census classifies the mempool's transactions.
#[derive(Default)]
pub struct Census {
    /// Transaction ids counted as ours.
    pub ours: HashSet<[u8; 32]>,
    /// Exact serialized sizes counted separately (for example another
    /// workload's fixed-size transactions).
    pub sizes: Vec<u64>,
}

impl Census {
    fn classes(&self) -> Vec<String> {
        let mut classes = vec!["ours".to_string()];
        classes.extend(self.sizes.iter().map(|b| format!("size_{b}")));
        classes.push("other".to_string());
        classes
    }

    fn class_of(&self, id: &[u8; 32], len: u64) -> usize {
        if self.ours.contains(id) {
            0
        } else if let Some(i) = self.sizes.iter().position(|&b| b == len) {
            1 + i
        } else {
            self.sizes.len() + 1
        }
    }
}

/// Distinct transactions seen over the whole watch.
#[derive(Default, Debug)]
pub struct Summary {
    /// Polls attempted, and those that failed (connection or request).
    pub polls: usize,
    pub failed_polls: usize,
    /// Per class: distinct transactions and their total bytes.
    pub classes: Vec<(String, u64, u64)>,
    /// Sizes of distinct "other" transactions, most common first.
    pub other_sizes: Vec<(u64, u64)>,
    /// The distinct set reached `MAX_DISTINCT`: later new transactions were
    /// counted per poll but not in the totals, which are then lower bounds.
    pub distinct_capped: bool,
}

/// Distinct transactions remembered over a watch (about 50 bytes each), so
/// that a long `--for` under heavy load cannot grow without bound.
pub const MAX_DISTINCT: usize = 1_000_000;

/// Poll until `duration` has passed, writing one line per poll to `out`.
/// A failed poll is reported on stderr and the connection reopened at the
/// next poll.
pub async fn watch(opts: WatchOptions, out: &mut dyn Write) -> Result<Summary, String> {
    let classes = opts.census.as_ref().map(Census::classes);
    let mut header = vec!["utc_ms", "capacity_bytes", "size_bytes", "txs"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    for class in classes.iter().flatten() {
        header.push(format!("{class}_txs"));
        header.push(format!("{class}_bytes"));
    }
    line(out, &header)?;

    let mut summary = Summary::default();
    let mut seen: HashMap<[u8; 32], (usize, u64)> = HashMap::new();
    let mut conn: Option<Conn> = None;
    let start = Instant::now();
    loop {
        let poll_start = Instant::now();
        summary.polls += 1;
        if conn.is_none() {
            match Conn::open(&opts.socket, opts.magic).await {
                Ok(c) => conn = Some(c),
                Err(e) => {
                    summary.failed_polls += 1;
                    eprintln!("txflow mempool: connect: {e}");
                }
            }
        }
        if let Some(c) = conn.as_mut() {
            match poll(c, opts.census.as_ref()).await {
                Ok((sizes, txs)) => {
                    let mut row = vec![
                        utc_ms().to_string(),
                        sizes.capacity_bytes.to_string(),
                        sizes.size_bytes.to_string(),
                        sizes.txs.to_string(),
                    ];
                    if let (Some(census), Some(classes)) = (opts.census.as_ref(), &classes) {
                        let mut counts = vec![(0u64, 0u64); classes.len()];
                        for (id, len) in txs {
                            let class = census.class_of(&id, len);
                            counts[class].0 += 1;
                            counts[class].1 += len;
                            if seen.len() < MAX_DISTINCT || seen.contains_key(&id) {
                                seen.insert(id, (class, len));
                            } else {
                                summary.distinct_capped = true;
                            }
                        }
                        for (n, bytes) in counts {
                            row.push(n.to_string());
                            row.push(bytes.to_string());
                        }
                    }
                    line(out, &row)?;
                }
                Err(e) => {
                    summary.failed_polls += 1;
                    eprintln!("txflow mempool: {e}; reconnecting");
                    if let Some(c) = conn.take() {
                        c.close().await;
                    }
                }
            }
        }
        let elapsed = start.elapsed();
        if elapsed >= opts.duration {
            break;
        }
        let next = poll_start + opts.every;
        tokio::time::sleep_until(next.min(start + opts.duration)).await;
    }
    if let Some(c) = conn {
        c.close().await;
    }

    if let Some(classes) = classes {
        let mut totals = vec![(0u64, 0u64); classes.len()];
        let mut other: BTreeMap<u64, u64> = BTreeMap::new();
        let other_class = classes.len() - 1;
        for (class, len) in seen.values() {
            totals[*class].0 += 1;
            totals[*class].1 += len;
            if *class == other_class {
                *other.entry(*len).or_default() += 1;
            }
        }
        summary.classes = classes
            .into_iter()
            .zip(totals)
            .map(|(c, (n, b))| (c, n, b))
            .collect();
        let mut other: Vec<(u64, u64)> = other.into_iter().collect();
        other.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
        summary.other_sizes = other;
    }
    Ok(summary)
}

/// One snapshot: sizes, and with a census each transaction's id and size.
async fn poll(
    conn: &mut Conn,
    census: Option<&Census>,
) -> Result<(MempoolSizes, Vec<([u8; 32], u64)>), String> {
    if census.is_none() {
        return Ok((conn.mempool_sizes().await?, Vec::new()));
    }
    let (sizes, txs) = conn.mempool_txs().await?;
    let txs = txs
        .into_iter()
        .map(|(_, cbor)| Ok((tx_id_of(&cbor)?, cbor.len() as u64)))
        .collect::<Result<Vec<_>, String>>()?;
    Ok((sizes, txs))
}

fn line(out: &mut dyn Write, fields: &[String]) -> Result<(), String> {
    writeln!(out, "{}", fields.join("\t"))
        .and_then(|_| out.flush())
        .map_err(|e| format!("write: {e}"))
}

fn utc_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn census_classes() {
        let census = Census {
            ours: [[1u8; 32]].into_iter().collect(),
            sizes: vec![1300],
        };
        assert_eq!(census.classes(), ["ours", "size_1300", "other"]);
        assert_eq!(census.class_of(&[1u8; 32], 1300), 0);
        assert_eq!(census.class_of(&[2u8; 32], 1300), 1);
        assert_eq!(census.class_of(&[2u8; 32], 1301), 2);
    }
}
