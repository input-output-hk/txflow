//! Bind an IR to a chain context and build every transaction offline.
//!
//! Wallets all bind to one run key, derived from the funding key, the IR
//! hash and the seed, so a rerun of the same experiment and context yields
//! byte-identical transactions. Funding transactions spend the offered UTxOs
//! and create one output per IR source at the run address; experiment
//! transactions follow in topological order. Nothing is submitted.
//!
//! A tx with a script cost also spends a small output locked by the burner
//! script ([`crate::burner`]), its "fuel", with a redeemer that makes the
//! burner use that cost. Funding creates the fuel outputs and one collateral
//! output the script txs share; none of them is in the IR, so they add no
//! conflicts. Every script run is evaluated before the manifest is written,
//! and its measured cost is what the tx declares.
//!
//! A tx that mints or burns carries the native scripts of the policies it
//! uses ([`crate::assets`]) and is valid from the latest of their slots. The
//! tokens each output holds come from the IR's value flow
//! ([`txflow_core::assets::flow`]), so the `change` output takes the tokens
//! left over as it takes the leftover ADA; `min` outputs and the change are
//! sized for their tokens, and no output may hold more than maxValueSize.

use std::collections::BTreeMap;

use pallas_addresses::{
    Address, Network, ShelleyAddress, ShelleyDelegationPart, ShelleyPaymentPart,
};
use pallas_codec::minicbor;
use pallas_codec::utils::KeepRaw;
use pallas_crypto::hash::{Hash, Hasher};
use pallas_crypto::key::ed25519::SecretKey;
use pallas_primitives::conway;
use pallas_txbuilder::{BuildConway, Input, Output, StagingTransaction};
use pallas_txbuilder::{Bytes, Bytes32, ExUnits, ScriptKind};
use serde::Serialize;

use crate::assets::{self, Assets, ManifestPolicy, Minting, Policies};
use crate::burner::{self, Calibration, Knobs, Units};
use crate::context::{
    ChainContext, NetworkName, OfferedUtxo, ProtocolParams, RunSlots, SecretKeyBytes,
};
use crate::derive;
use crate::error::{Error, Result};
use crate::ir::{Amount, AmountKeyword, Ir, Tx};
use crate::metadata::{auxiliary_data, Metadata};
use crate::refscript;
use txflow_core::assets::Mint;
use txflow_core::cost::Cost;
use txflow_core::validity::{Anchor, Validity};

/// CIP-20 transaction message label, used to attribute txs on chain.
pub const METADATA_LABEL: u64 = txflow_core::metadata::MESSAGE_LABEL;

/// The first entry of every txflow tx's message: the tool and the version of
/// this message's layout. [`watermark`] adds where the tx was built.
pub const WATERMARK: &str = "txflow/1";

/// `txflow/1 <origin>`: the first message entry, e.g. `txflow/1 txflow.fun`
/// for the site or `txflow/1 cli` for the command line.
pub fn watermark(origin: &str) -> String {
    format!("{WATERMARK} {origin}")
}
/// At most this many IR sources are created by one funding transaction.
const SOURCES_PER_FUNDING_TX: usize = 200;
/// Upper bound on one input's serialised size: `[bytes(32), uint]`.
const INPUT_SIZE_BOUND: u64 = 44;
/// Upper bound on a change output, which may go to a base address.
const CHANGE_SIZE_BOUND: u64 = 100;
/// Upper bound on everything in a funding tx besides inputs and outputs:
/// headers, fee, metadata hash and metadata, one vkey witness.
const TX_OVERHEAD_BOUND: u64 = 512;
/// Upper bound on the serialised size of an ADA-only output to an enterprise
/// address (map header, address bytes, coin), used for the min-UTxO rule.
const OUTPUT_SIZE_BOUND: u64 = 65;
/// Constant overhead the ledger adds to an output's size for min-UTxO.
const OUTPUT_OVERHEAD: u64 = 160;
/// Fee iterations before giving up. Two or three are enough in practice.
const FEE_ROUNDS: usize = 8;

/// The materialised experiment: every transaction, signed, in release order.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Manifest {
    pub version: u32,
    pub experiment: String,
    pub ir_hash: String,
    pub run_id: String,
    pub seed: u64,
    /// Era of the target network, from the chain context.
    pub era: String,
    /// Era format the transactions are encoded in: `dijkstra` when the
    /// context names that era, otherwise `conway`.
    pub tx_format: String,
    pub network: NetworkName,
    pub network_magic: u32,
    /// The protocol parameters the fees and min-UTxO were computed with.
    pub pparams: ProtocolParams,
    /// `blake2b256:<hex>` over `pparams` (FR-014), to compare runs at a glance.
    pub pparams_hash: String,
    /// Enterprise address of the funding key: where the offered UTxOs are spent from.
    pub funding_address: String,
    /// Where the last funding tx returns change, if not `funding_address`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_address: Option<String>,
    pub run_address: String,
    /// Offered UTxOs the funding transactions spend, as `<tx id>#<index>`.
    pub funding_utxos: Vec<String>,
    /// The burner script, when any tx has a script cost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burner: Option<BurnerInfo>,
    /// The slots validity windows count from, when any tx has one. Not part
    /// of `run_id`: funding does not depend on them, so a run can build its
    /// experiment txs again for a later start and fund the same way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slots: Option<RunSlots>,
    /// The IR's minting policies, with their slots and policy ids.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub policies: BTreeMap<String, ManifestPolicy>,
    pub txs: Vec<ManifestTx>,
}

/// A tx's validity interval as absolute slots, as the ledger reads it.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Window {
    /// First slot the tx is valid in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_before: Option<u64>,
    /// First slot the tx is no longer valid in (its TTL).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_hereafter: Option<u64>,
}

/// What a tx's window was asked for and the slots it became.
#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
pub struct ManifestValidity {
    /// The tx's window in slots after its anchor, as the IR holds it: the
    /// spec's, moved by any `step` for the tx's generation.
    pub requested: Validity,
    #[serde(flatten)]
    pub window: Window,
}

/// The script txs with a cost run, and the collateral they share.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct BurnerInfo {
    /// blake2b-224 of the script, hex.
    pub script_hash: String,
    /// Enterprise address of the script, where fuel outputs are locked.
    pub address: String,
    /// The collateral output every script tx names, as `<tx id>#<index>`.
    pub collateral: String,
    /// The least a burner run costs under this cost model.
    pub floor: Units,
}

/// What a tx's script run was asked for and what it used.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ManifestCost {
    /// The cost as the spec wrote it.
    pub requested: Cost,
    /// The requested cost in units against this network's per-tx limit;
    /// `None` where the spec left a dimension to the burner.
    pub target: TargetUnits,
    /// What the run used when evaluated: what the tx declares and pays for.
    pub measured: Units,
    /// The redeemer that makes the burner use it.
    pub knobs: Knobs,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
pub struct TargetUnits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem: Option<u64>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ManifestTx {
    /// Position in `txs`; also written into the tx's metadata.
    pub index: usize,
    /// IR name, or `fund/<k>` for funding transactions.
    pub name: String,
    pub kind: TxKind,
    pub tx_id: String,
    pub fee: u64,
    pub size: usize,
    /// Inputs spent: IR reference and the UTxO it resolved to.
    pub inputs: Vec<ResolvedInput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reference_inputs: Vec<ResolvedInput>,
    /// Lovelace of each output, in output order.
    pub outputs: Vec<u64>,
    /// Funding txs: the IR source each output holds, by output index (the
    /// last output, change, is not a source).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Conflict sets (contested outputs) this tx spends from.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflict_sets: Vec<String>,
    /// Conflict sets among its ancestors: it is invalid if an ancestor loses.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub orphan_on: Vec<String>,
    /// Script txs: the collateral input, as `<tx id>#<index>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collateral: Option<String>,
    /// Script txs: the cost asked for and used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<ManifestCost>,
    /// Txs with a validity window: the window asked for and its slots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validity: Option<ManifestValidity>,
    /// Native assets minted (positive) or burned (negative), as in the IR.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mint: Mint,
    /// How many distinct native assets each output holds, in output order;
    /// empty when none holds any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<usize>,
    /// The first slot the tx is valid in, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from_slot: Option<u64>,
    /// Bytes of the reference script each output carries (0 for none), in
    /// output order; empty when none carries one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reference_scripts: Vec<u32>,
    /// The reference scripts the tx spends or reads, and the fee it pays for them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_scripts_read: Option<ManifestScriptsRead>,
    pub cbor_hex: String,
}

/// Bytes of reference scripts a tx spends or reads, and their fee.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestScriptsRead {
    pub bytes: u64,
    /// Lovelace, part of the tx's `fee`.
    pub fee: u64,
}

/// An input as named in the IR and as spent on chain.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ResolvedInput {
    /// IR reference; for funding txs, the offered UTxO or `fund/<k>.<ix>`.
    #[serde(rename = "ref")]
    pub reference: String,
    /// `<tx id>#<index>`.
    pub utxo: String,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TxKind {
    Funding,
    Experiment,
}

/// One output of a transaction being built.
pub(crate) struct PlannedOutput {
    pub(crate) address: Address,
    /// `None` for the change output.
    pub(crate) lovelace: Option<u64>,
    /// Native assets it holds.
    pub(crate) assets: Assets,
    /// The Plutus V3 reference script it carries, if any.
    pub(crate) script: Option<std::rc::Rc<[u8]>>,
}

/// What [`build_signed`] returns.
/// The wire format of the built transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxFormat {
    /// `[body, witnesses, is_valid, auxiliary_data]`, as Pallas builds it.
    Conway,
    /// `[body, witnesses, auxiliary_data]`: Dijkstra drops `is_valid`. The
    /// body and witnesses are the same bytes, so the tx id and signatures
    /// do not change.
    Dijkstra,
}

impl TxFormat {
    /// `pp` as this format's ledger applies them: Conway fixes the
    /// reference-script tiers and limit and has no reference-input charge,
    /// so those parameters, which a Dijkstra node's `pparams_file` may give,
    /// are dropped and the reference-script pricing falls back to Conway's.
    pub fn parameters(self, pp: &ProtocolParams) -> ProtocolParams {
        match self {
            TxFormat::Dijkstra => pp.clone(),
            TxFormat::Conway => pp.without_dijkstra_parameters(),
        }
    }

    pub fn for_era(era: &str) -> TxFormat {
        if era.eq_ignore_ascii_case("dijkstra") {
            TxFormat::Dijkstra
        } else {
            TxFormat::Conway
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            TxFormat::Conway => "conway",
            TxFormat::Dijkstra => "dijkstra",
        }
    }

    /// The `cardano-cli` text envelope type for a signed tx in this format.
    pub fn envelope_type(self) -> &'static str {
        match self {
            TxFormat::Conway => "Tx ConwayEra",
            TxFormat::Dijkstra => "Tx DijkstraEra",
        }
    }
}

/// Re-encode a signed Conway tx as a Dijkstra one by dropping `is_valid`.
pub fn conway_to_dijkstra(conway: &[u8]) -> Result<Vec<u8>> {
    let bad = |what: &str| Error::Materialise(format!("unexpected Conway tx encoding: {what}"));
    if conway.first() != Some(&0x84) {
        return Err(bad("not an array of four"));
    }
    let after_body = cbor_skip(conway, 1).ok_or_else(|| bad("body"))?;
    let after_witnesses = cbor_skip(conway, after_body).ok_or_else(|| bad("witnesses"))?;
    if conway.get(after_witnesses) != Some(&0xf5) {
        return Err(bad("is_valid is not `true`"));
    }
    let mut out = Vec::with_capacity(conway.len() - 1);
    out.push(0x83);
    out.extend_from_slice(&conway[1..after_witnesses]);
    out.extend_from_slice(&conway[after_witnesses + 1..]);
    Ok(out)
}

/// Offset just past the CBOR item that starts at `at`, or `None` if the
/// item is malformed or runs past the end.
pub fn cbor_skip(bytes: &[u8], at: usize) -> Option<usize> {
    let initial = *bytes.get(at)?;
    let (major, info) = (initial >> 5, initial & 0x1f);
    let mut at = at + 1;
    let value = match info {
        0..=23 => u64::from(info),
        24..=27 => {
            let width = 1usize << (info - 24);
            let raw = bytes.get(at..at + width)?;
            at += width;
            raw.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b))
        }
        31 if (2..=5).contains(&major) => {
            // Indefinite length: items (or chunks) until the break byte.
            while *bytes.get(at)? != 0xff {
                at = cbor_skip(bytes, at)?;
            }
            return Some(at + 1);
        }
        _ => return None,
    };
    match major {
        0 | 1 | 7 => Some(at),
        2 | 3 => at
            .checked_add(usize::try_from(value).ok()?)
            .filter(|end| *end <= bytes.len()),
        4 | 5 => {
            let items = if major == 5 {
                value.checked_mul(2)?
            } else {
                value
            };
            for _ in 0..items {
                at = cbor_skip(bytes, at)?;
            }
            Some(at)
        }
        6 => cbor_skip(bytes, at),
        _ => None,
    }
}

pub(crate) struct Built {
    pub(crate) tx_id: [u8; 32],
    pub(crate) bytes: Vec<u8>,
    /// The same tx in the Conway format, which the script evaluator reads.
    pub(crate) conway_bytes: Vec<u8>,
    pub(crate) fee: u64,
    /// The part of `fee` paid for the reference scripts it spends or reads.
    pub(crate) ref_script_fee: u64,
    pub(crate) outputs: Vec<u64>,
}

/// The script part of a tx with a script cost.
pub(crate) struct ScriptRun<'a> {
    /// The burner-locked input; it is also in the tx's inputs.
    pub(crate) fuel: Input,
    pub(crate) collateral: Input,
    pub(crate) knobs: Knobs,
    /// What the run uses: declared in the redeemer and paid for.
    pub(crate) units: Units,
    pub(crate) cost_model: &'a [i64],
    /// Lovelace for `units` at the execution prices.
    pub(crate) script_fee: u64,
}

/// What script txs need from the context, read once.
struct ScriptSetup<'a> {
    calibration: Calibration,
    cost_model: &'a [i64],
    protocol_major: u16,
    limit: crate::context::ExecutionUnits,
    prices: crate::context::ExecutionPrices,
    collateral_percentage: u64,
    address: Address,
}

/// Build and sign every transaction of `ir` against `context`.
pub fn materialise(
    experiment: &str,
    ir: &Ir,
    seed: u64,
    context: &ChainContext,
) -> Result<Manifest> {
    let derived = derive::derive(ir)?;
    let format = TxFormat::for_era(&context.era);
    let pp = &format.parameters(&context.pparams);
    let network = match context.network {
        NetworkName::Testnet => Network::Testnet,
        NetworkName::Mainnet => Network::Mainnet,
    };

    let funding_key = SecretKey::from(context.funding_key.0);
    let funding_address = key_address(&funding_key, network);
    // Intermediate funding txs are spent by the next one, which only the
    // funding key signs, so only the last funding tx pays `change_address`.
    let final_change = match &context.change_address {
        Some(text) => change_address(text, network)?,
        None => funding_address.clone(),
    };
    let run_key = SecretKey::from(run_key(&context.funding_key, &derived.hash, seed).0);
    let run_address = key_address(&run_key, network);
    let ir_prefix = derived
        .hash
        .strip_prefix("blake2b256:")
        .and_then(|h| h.get(..16))
        .ok_or_else(|| Error::Materialise("unexpected IR hash format".to_string()))?
        .to_string();
    let min_lovelace = min_for(&run_address, pp)?;

    let mut txs: Vec<ManifestTx> = Vec::new();
    // Reference text (`source` or `tx.N`) → spendable input and its value.
    let mut utxos: BTreeMap<String, (Input, u64)> = BTreeMap::new();

    // --- Script setup -----------------------------------------------------
    let costed: Vec<(&String, &Cost)> = derived
        .topo_order
        .iter()
        .filter_map(|name| Some((name, ir.txs.get(name)?.cost.as_ref()?)))
        .collect();
    let setup = if costed.is_empty() {
        None
    } else {
        Some(script_setup(pp, network)?)
    };
    // Native assets: the policies' scripts, and what each output holds.
    let policies = Policies::of(ir);
    let minting = ir.txs.values().any(|tx| !tx.mint.is_empty());
    let tokens_of = txflow_core::assets::flow(ir, &derived.topo_order)?;
    let max_value_size = match minting {
        true => Some(pp.max_value_size.ok_or_else(|| {
            Error::Context(
                "txs that mint native assets need `maxValueSize` in the protocol parameters \
                 (`cardano-cli query protocol-parameters` prints it)"
                    .to_string(),
            )
        })?),
        false => None,
    };
    // The parameters the run depends on: the script ones only when a tx runs
    // a script and the value size only when one mints, so a run without them
    // keeps its id whatever else the context holds.
    let recorded = match setup {
        Some(_) => pp.clone(),
        None => pp.without_scripts(),
    };
    let recorded = match minting {
        true => recorded,
        false => recorded.without_assets(),
    };
    // Reference scripts: bytes each tx spends or reads. A run whose outputs
    // carry scripts needs, and records, their price: the txs that read them
    // pay it, and so does the sweep of whatever the run leaves.
    let carries_scripts = ir
        .txs
        .values()
        .any(|tx| txflow_core::refscript::carried_by(tx) > 0);
    let mut read_of: BTreeMap<&String, u64> = BTreeMap::new();
    // `tx.N` → the script that output carries, made before anything is
    // built. Each is tagged with the spec, seed and output, so outputs'
    // scripts differ, within a run and across runs (except small ones; see
    // `refscript::script_of_size`).
    let mut script_of: BTreeMap<String, std::rc::Rc<[u8]>> = BTreeMap::new();
    if carries_scripts {
        read_of = txflow_core::refscript::reads(ir)?;
        let pricing = refscript::Pricing::of(pp)?;
        let mut scripts = refscript::Scripts::default();
        for (name, tx) in &ir.txs {
            // Such a tx could never be built: refuse it before making its
            // scripts, which would otherwise all be held at once.
            let carried = txflow_core::refscript::carried_by(tx);
            if carried > pp.max_tx_size {
                return Err(Error::Materialise(format!(
                    "tx `{name}` creates {carried} bytes of reference scripts, more \
                     than a transaction holds, {} (maxTxSize)",
                    pp.max_tx_size
                )));
            }
            // A script past the network's limit could be neither read nor swept.
            for (i, output) in tx.outputs.iter().enumerate() {
                let Some(script) = output.reference_script else {
                    continue;
                };
                if u64::from(script.bytes) > pricing.max_per_tx {
                    return Err(Error::Materialise(format!(
                        "tx `{name}`: a reference script of {} bytes is more than this \
                         network lets a tx spend or read, {} (maxRefScriptSizePerTx)",
                        script.bytes, pricing.max_per_tx
                    )));
                }
                let reference = format!("{name}.{i}");
                let tag = Hasher::<256>::hash(
                    format!("txflow/refscript/{}/{seed}/{reference}", derived.hash).as_bytes(),
                );
                let made = scripts
                    .make(script.bytes, tag.as_ref())
                    .map_err(|e| in_tx(name, e))?;
                script_of.insert(reference, made.into());
            }
        }
        for (name, read) in &read_of {
            if *read > pricing.max_per_tx {
                return Err(Error::Materialise(format!(
                    "tx `{name}` spends or reads {read} bytes of reference scripts; this \
                     network allows at most {} (maxRefScriptSizePerTx)",
                    pricing.max_per_tx
                )));
            }
        }
    }
    let recorded = match carries_scripts {
        true => recorded,
        false => recorded.without_reference_scripts(),
    };
    // Dijkstra may charge for native assets in reference inputs, which txflow
    // does not build; refuse such a read rather than underpay it.
    let reads_assets = ir.txs.values().any(|tx| {
        tx.reference_inputs
            .iter()
            .any(|r| tokens_of.get(r).is_some_and(|t| !t.is_empty()))
    });
    // Conway has no such charge, and a context that does not give one is
    // taken at its word, as before the parameter existed.
    let charged = pp
        .ref_inputs_cost_per_multi_asset_policy
        .is_some_and(|cost| cost > 0);
    if reads_assets && charged {
        return Err(Error::Materialise(
            "a reference input holds native assets, which this network may charge for \
             (refInputsCostPerMultiAssetPolicy is not 0); txflow does not build that \
             charge yet"
                .to_string(),
        ));
    }
    // So the charge is 0 or not given, which builds the same txs: it is not
    // recorded, and runs keep their id whatever the context says of it.
    let recorded = recorded.without_reference_input_costs();

    // Each script tx's target, the burner's knobs for it, and their fee, in
    // topological order; made before funding so an unreachable cost stops the
    // run before anything is built.
    let mut plans: Vec<(&String, CostPlan)> = Vec::new();
    if let Some(setup) = &setup {
        for (name, cost) in &costed {
            plans.push((name, plan_cost(cost, setup).map_err(|e| in_tx(name, e))?));
        }
    }
    let plan_of: BTreeMap<&String, &CostPlan> = plans.iter().map(|(n, p)| (*n, p)).collect();

    // Each windowed tx's slots; resolved before funding so a context without
    // the slots a window counts from stops the run before anything is built.
    if ir.txs.values().any(|t| t.validity.is_some()) {
        context.slots.validate()?;
    }
    let mut window_of: BTreeMap<&String, (Validity, Window)> = BTreeMap::new();
    for name in &derived.topo_order {
        let Some(validity) = ir.txs.get(name).and_then(|t| t.validity) else {
            continue;
        };
        let (invalid_before, invalid_hereafter) = validity
            .absolute(context.slots.start, context.slots.tip)
            .ok_or_else(|| match validity.anchor {
                Anchor::ReleaseTip => Error::Materialise(format!(
                    "tx `{name}`: its validity window counts from the tip at release \
                     (`anchor: release-tip`), which the run does not know until it fires \
                     each release wave; use `anchor: tip` to fix the window from the run's \
                     start tip"
                )),
                anchor => Error::Context(format!(
                    "tx `{name}`: its validity window counts from the run's {anchor}, so \
                     the context needs `slots.{anchor}`",
                    anchor = anchor.as_str()
                )),
            })?;
        window_of.insert(
            name,
            (
                validity,
                Window {
                    invalid_before,
                    invalid_hereafter,
                },
            ),
        );
    }

    // --- Funding ----------------------------------------------------------
    for (name, source) in &ir.sources {
        if source.lovelace < min_lovelace {
            return Err(Error::Materialise(format!(
                "source `{name}` holds {} lovelace, below the minimum {min_lovelace}",
                source.lovelace
            )));
        }
    }
    // IR sources by name, then the collateral and each script tx's fuel.
    let mut sources: Vec<(String, u64, Address)> = ir
        .sources
        .iter()
        .map(|(n, s)| (n.clone(), s.lovelace, run_address.clone()))
        .collect();
    // The collateral covers a script tx's whole fee, reference scripts included.
    let most_read_by_script_tx = costed
        .iter()
        .filter_map(|(name, _)| read_of.get(name).copied())
        .max()
        .unwrap_or(0);
    if let Some(setup) = &setup {
        sources.push((
            COLLATERAL.to_string(),
            collateral_lovelace(pp, setup, most_read_by_script_tx)?.max(min_lovelace),
            run_address.clone(),
        ));
        // Fuel also pays its tx's execution fee, so a cost needs no larger sources.
        let fuel = min_for(&setup.address, pp)?;
        for (name, plan) in &plans {
            let lovelace = fuel
                .checked_add(plan.fee)
                .ok_or_else(|| Error::Materialise("fuel overflows".to_string()))?;
            sources.push((fuel_name(name), lovelace, setup.address.clone()));
        }
    }
    let total_sources = sources
        .iter()
        .try_fold(0u64, |acc, (_, l, _)| acc.checked_add(*l))
        .ok_or_else(|| Error::Materialise("source total overflows".to_string()))?;
    let (mut selected, chunk_sizes) = plan_funding(
        &context.offered,
        sources.len(),
        total_sources,
        min_for(&final_change, pp)?,
        pp,
    )?;
    // Spent as a set; sorted so the manifest does not depend on offer order.
    selected.sort_by_key(|u| (u.tx_id, u.index));
    let run_id = run_id(
        &derived.hash,
        seed,
        &recorded,
        &selected,
        &final_change,
        &funding_address,
        context.magic,
    );
    let mut chunks: Vec<&[(String, u64, Address)]> = Vec::new();
    let mut rest: &[(String, u64, Address)] = &sources;
    for size in &chunk_sizes {
        let (chunk, tail) = rest.split_at((*size).min(rest.len()));
        chunks.push(chunk);
        rest = tail;
    }

    let mut carry: Vec<(Input, u64)> = selected
        .iter()
        .map(|u| (Input::new(Hash::new(u.tx_id), u.index), u.lovelace))
        .collect();
    let mut carry_names: Vec<ResolvedInput> = selected
        .iter()
        .map(|u| ResolvedInput {
            reference: utxo_text(u),
            utxo: utxo_text(u),
        })
        .collect();
    for (k, chunk) in chunks.iter().enumerate() {
        let index = txs.len();
        let mut planned: Vec<PlannedOutput> = chunk
            .iter()
            .map(|(_, lovelace, address)| PlannedOutput {
                address: address.clone(),
                lovelace: Some(*lovelace),
                assets: Assets::new(),
                script: None,
            })
            .collect();
        let change_to = if k + 1 == chunks.len() {
            &final_change
        } else {
            &funding_address
        };
        planned.push(PlannedOutput {
            address: change_to.clone(),
            lovelace: None,
            assets: Assets::new(),
            script: None,
        });
        let built = build_signed(
            &carry,
            &[],
            &planned,
            &metadata(&context.origin, &ir_prefix, &run_id, index, None, 0),
            &funding_key,
            pp,
            format,
        )
        .map_err(|e| in_tx(&format!("fund/{k}"), e))?;
        let tx_hash = Hash::new(built.tx_id);
        for (i, (name, lovelace, _)) in chunk.iter().enumerate() {
            utxos.insert(name.clone(), (Input::new(tx_hash, i as u64), *lovelace));
        }
        let change_index = chunk.len();
        let change = built
            .outputs
            .get(change_index)
            .copied()
            .ok_or_else(|| Error::Materialise("funding change output missing".to_string()))?;
        let name = format!("fund/{k}");
        let mut entry = manifest_tx(
            index,
            &name,
            TxKind::Funding,
            &built,
            carry_names,
            vec![],
            vec![],
        );
        entry.sources = chunk.iter().map(|(name, _, _)| name.clone()).collect();
        txs.push(entry);
        carry = vec![(Input::new(tx_hash, change_index as u64), change)];
        carry_names = vec![ResolvedInput {
            reference: format!("{name}.{change_index}"),
            utxo: format!("{}#{change_index}", hex::encode(built.tx_id)),
        }];
    }

    // --- Experiment -------------------------------------------------------
    let member_of = derive::membership(&derived.conflict_sets);
    for name in &derived.topo_order {
        let tx = ir
            .txs
            .get(name)
            .ok_or_else(|| Error::Graph(format!("missing tx `{name}`")))?;
        let index = txs.len();
        let mut inputs = resolve_all(&utxos, &tx.inputs)?;
        let reference_inputs = resolve_all(&utxos, &tx.reference_inputs)?;
        let refs: Vec<Input> = reference_inputs
            .iter()
            .map(|(input, _)| input.clone())
            .collect();
        let mut planned = Vec::new();
        for (i, output) in tx.outputs.iter().enumerate() {
            let held = match tokens_of.get(&format!("{name}.{i}")) {
                Some(tokens) => policies.assets(tokens).map_err(|e| in_tx(name, e))?,
                None => Assets::new(),
            };
            let script = script_of.get(&format!("{name}.{i}")).cloned();
            let min = match (held.is_empty(), &script) {
                (true, None) => min_lovelace,
                _ => assets::min_lovelace_with(&run_address, &held, script.as_deref(), pp)?,
            };
            let lovelace = match output.lovelace {
                Amount::Fixed(l) => {
                    if l < min {
                        return Err(Error::Materialise(format!(
                            "tx `{name}`: output of {l} lovelace is below the minimum {min}"
                        )));
                    }
                    Some(l)
                }
                Amount::Keyword(AmountKeyword::Min) => Some(min),
                Amount::Keyword(AmountKeyword::Change) => None,
            };
            planned.push(PlannedOutput {
                address: run_address.clone(),
                lovelace,
                assets: held,
                script,
            });
        }
        let pad: Option<u32> = {
            let mut pads = tx.outputs.iter().filter_map(|o| o.pad_bytes);
            let first = pads.next();
            if pads.next().is_some() {
                return Err(in_tx(
                    name,
                    Error::Materialise(
                        "`pad_bytes` may be set on at most one output of a transaction".to_string(),
                    ),
                ));
            }
            first
        };
        // Bytes of reference scripts on what it spends or reads.
        let read = read_of.get(name).copied().unwrap_or(0);
        let mint = policies.minting(&tx.mint).map_err(|e| in_tx(name, e))?;
        let mut input_refs = tx.inputs.clone();
        let run = match (plan_of.get(name), &setup) {
            (Some(plan), Some(setup)) => {
                let (fuel, fuel_lovelace) = utxos
                    .get(&fuel_name(name))
                    .cloned()
                    .ok_or_else(|| Error::Materialise(format!("no fuel for `{name}`")))?;
                let collateral = utxos
                    .get(COLLATERAL)
                    .map(|(input, _)| input.clone())
                    .ok_or_else(|| Error::Materialise("no collateral output".to_string()))?;
                inputs.push((fuel.clone(), fuel_lovelace));
                input_refs.push(fuel_name(name));
                Some((
                    plan.cost,
                    plan.target,
                    ScriptRun {
                        fuel,
                        collateral,
                        knobs: plan.knobs,
                        units: plan.units,
                        cost_model: setup.cost_model,
                        script_fee: plan.fee,
                    },
                ))
            }
            _ => None,
        };
        let built = build_signed_with(
            &inputs,
            &refs,
            &planned,
            &metadata(&context.origin, &ir_prefix, &run_id, index, Some(tx), 0),
            &run_key,
            pp,
            format,
            run.as_ref().map(|(_, _, run)| run),
            window_of.get(name).map(|(_, window)| window),
            mint.as_ref(),
            read,
        )
        .map_err(|e| in_tx(name, e))?;
        // `pad_bytes` names a *total* size, only known once the fee has
        // converged, so build once unpadded to learn the size, then again with
        // enough padding to reach the target.
        let built = match pad {
            None => built,
            Some(target) => {
                let target = target as usize;
                let base = built.bytes.len();
                if base >= target {
                    return Err(in_tx(
                        name,
                        Error::Materialise(format!(
                            "`pad_bytes` target of {target} bytes is not larger than the \
                             transaction's {base} bytes"
                        )),
                    ));
                }
                let chunks = (target - base).div_ceil(PAD_CHUNK_BYTES);
                build_signed_with(
                    &inputs,
                    &refs,
                    &planned,
                    &metadata(
                        &context.origin,
                        &ir_prefix,
                        &run_id,
                        index,
                        Some(tx),
                        chunks,
                    ),
                    &run_key,
                    pp,
                    format,
                    run.as_ref().map(|(_, _, run)| run),
                    window_of.get(name).map(|(_, window)| window),
                    mint.as_ref(),
                    read,
                )
                .map_err(|e| in_tx(name, e))?
            }
        };
        if let Some(max) = max_value_size {
            for (i, (output, lovelace)) in planned.iter().zip(&built.outputs).enumerate() {
                let size = assets::value_size(*lovelace, &output.assets)?;
                if size > max {
                    return Err(in_tx(
                        name,
                        Error::Materialise(format!(
                            "output {i} holds {} assets in a value of {size} bytes; the \
                             network allows at most {max} (maxValueSize)",
                            assets::count(&output.assets)
                        )),
                    ));
                }
            }
        }
        let mut cost_entry = None;
        let mut collateral_entry = None;
        if let (Some((requested, target, run)), Some(setup)) = (&run, &setup) {
            // Every input the evaluator needs, with the address it sits at.
            let mut resolved_inputs: Vec<Resolved> = Vec::new();
            for (reference, (input, lovelace)) in tx
                .inputs
                .iter()
                .chain(std::iter::once(&fuel_name(name)))
                .chain(tx.reference_inputs.iter())
                .zip(inputs.iter().chain(reference_inputs.iter()))
            {
                let address = if *input == run.fuel {
                    &setup.address
                } else {
                    &run_address
                };
                let held = match tokens_of.get(reference) {
                    Some(tokens) => policies.assets(tokens)?,
                    None => Assets::new(),
                };
                let script = script_of.get(reference).map(|script| &script[..]);
                resolved_inputs.push((input.clone(), *lovelace, address, held, script));
            }
            let collateral_lovelace = utxos.get(COLLATERAL).map(|(_, l)| *l).unwrap_or(0);
            resolved_inputs.push((
                run.collateral.clone(),
                collateral_lovelace,
                &run_address,
                Assets::new(),
                None,
            ));
            let measured = measure(&built.conway_bytes, &resolved_inputs, setup)
                .map_err(|e| in_tx(name, e))?;
            if measured != run.units {
                return Err(in_tx(
                    name,
                    Error::Materialise(format!(
                        "the burner used {measured:?}, not the {:?} it was built for",
                        run.units
                    )),
                ));
            }
            cost_entry = Some(ManifestCost {
                requested: *requested,
                target: *target,
                measured,
                knobs: run.knobs,
            });
            collateral_entry = Some(format!(
                "{}#{}",
                hex::encode(run.collateral.tx_hash.0),
                run.collateral.txo_index
            ));
        }
        let tx_hash = Hash::new(built.tx_id);
        for (i, lovelace) in built.outputs.iter().enumerate() {
            utxos.insert(
                format!("{name}.{i}"),
                (Input::new(tx_hash, i as u64), *lovelace),
            );
        }
        let carried: Vec<u32> = tx
            .outputs
            .iter()
            .map(|o| o.reference_script.map_or(0, |s| s.bytes))
            .collect();
        let mut entry = manifest_tx(
            index,
            name,
            TxKind::Experiment,
            &built,
            resolved(&input_refs, &inputs),
            resolved(&tx.reference_inputs, &reference_inputs),
            tx.labels.clone(),
        );
        entry.collateral = collateral_entry;
        entry.cost = cost_entry;
        entry.validity = window_of
            .get(name)
            .map(|(requested, window)| ManifestValidity {
                requested: *requested,
                window: *window,
            });
        entry.mint = tx.mint.clone();
        if carried.iter().any(|b| *b > 0) {
            entry.reference_scripts = carried;
        }
        if read > 0 {
            entry.reference_scripts_read = Some(ManifestScriptsRead {
                bytes: read,
                fee: built.ref_script_fee,
            });
        }
        if planned.iter().any(|o| !o.assets.is_empty()) {
            entry.assets = planned.iter().map(|o| assets::count(&o.assets)).collect();
        }
        // A window's own lower bound and the policies' slot: the later wins.
        let window_from = window_of.get(name).and_then(|(_, w)| w.invalid_before);
        entry.valid_from_slot = mint
            .as_ref()
            .map(|m| window_from.map_or(m.valid_from, |slot| slot.max(m.valid_from)));
        entry.conflict_sets = member_of
            .get(name.as_str())
            .map(|sets| sets.iter().cloned().collect())
            .unwrap_or_default();
        entry.orphan_on = derived.orphan_on.get(name).cloned().unwrap_or_default();
        txs.push(entry);
    }

    Ok(Manifest {
        version: 0,
        experiment: experiment.to_string(),
        ir_hash: derived.hash,
        run_id,
        seed,
        era: context.era.clone(),
        tx_format: format.name().to_string(),
        network: context.network,
        network_magic: context.magic,
        pparams_hash: pparams_hash(&recorded),
        pparams: recorded,
        funding_address: bech32(&funding_address)?,
        change_address: match &context.change_address {
            Some(_) => Some(bech32(&final_change)?),
            None => None,
        },
        run_address: bech32(&run_address)?,
        funding_utxos: selected.iter().map(utxo_text).collect(),
        burner: match &setup {
            Some(setup) => Some(BurnerInfo {
                script_hash: hex::encode(burner::script_hash()),
                address: bech32(&setup.address)?,
                collateral: utxos
                    .get(COLLATERAL)
                    .map(|(input, _)| {
                        format!("{}#{}", hex::encode(input.tx_hash.0), input.txo_index)
                    })
                    .unwrap_or_default(),
                floor: setup.calibration.floor(),
            }),
            None => None,
        },
        slots: (!window_of.is_empty()).then_some(context.slots),
        policies: policies.manifest(),
        txs,
    })
}

/// Name of the collateral output in funding. `:` cannot appear in IR names.
const COLLATERAL: &str = ":collateral";

/// Name of a script tx's fuel output in funding.
fn fuel_name(tx: &str) -> String {
    format!("{tx}:fuel")
}

/// Read what script txs need from the protocol parameters.
fn script_setup(pp: &ProtocolParams, network: Network) -> Result<ScriptSetup<'_>> {
    let missing = |field: &str| {
        Error::Context(format!(
            "txs with a script cost need `{field}` in the protocol parameters \
             (`cardano-cli query protocol-parameters` prints it)"
        ))
    };
    let cost_model = pp
        .cost_models
        .as_ref()
        .and_then(|c| c.plutus_v3.as_deref())
        .ok_or_else(|| missing("costModels.PlutusV3"))?;
    let protocol_major = pp
        .protocol_version
        .map(|v| v.major)
        .ok_or_else(|| missing("protocolVersion"))?;
    let limit = pp
        .max_tx_execution_units
        .ok_or_else(|| missing("maxTxExecutionUnits"))?;
    let prices = pp
        .execution_unit_prices
        .clone()
        .ok_or_else(|| missing("executionUnitPrices"))?;
    let collateral_percentage = pp
        .collateral_percentage
        .ok_or_else(|| missing("collateralPercentage"))?;
    Ok(ScriptSetup {
        collateral_percentage,
        calibration: Calibration::new(cost_model, protocol_major)?,
        cost_model,
        protocol_major,
        limit,
        prices,
        address: Address::Shelley(ShelleyAddress::new(
            network,
            ShelleyPaymentPart::script_hash(Hash::new(burner::script_hash())),
            ShelleyDelegationPart::Null,
        )),
    })
}

/// How a script tx meets its cost.
struct CostPlan {
    /// The cost as the IR states it.
    cost: Cost,
    /// The cost in units against the per-tx limit.
    target: TargetUnits,
    /// The burner's redeemer for it.
    knobs: Knobs,
    /// What those knobs use.
    units: Units,
    /// The execution fee for `units`.
    fee: u64,
}

fn plan_cost(cost: &Cost, setup: &ScriptSetup) -> Result<CostPlan> {
    let target = TargetUnits {
        steps: cost.cpu.map(|v| v.units(setup.limit.steps)),
        mem: cost.mem.map(|v| v.units(setup.limit.memory)),
    };
    for (what, asked, limit) in [
        ("CPU steps", target.steps, setup.limit.steps),
        ("memory units", target.mem, setup.limit.memory),
    ] {
        if let Some(asked) = asked {
            if asked > limit {
                return Err(Error::Materialise(format!(
                    "script cost of {asked} {what} is above the per-tx limit of {limit}"
                )));
            }
        }
    }
    let knobs = setup
        .calibration
        .solve(target.steps, target.mem)
        .map_err(|e| match e {
            Error::Materialise(message) => Error::Materialise(format!("script cost: {message}")),
            other => other,
        })?;
    let units = setup.calibration.predict(knobs);
    if units.steps > setup.limit.steps || units.mem > setup.limit.memory {
        return Err(Error::Materialise(format!(
            "script cost: the burner needs {units:?}, above the per-tx limit"
        )));
    }
    Ok(CostPlan {
        cost: *cost,
        target,
        knobs,
        units,
        fee: script_fee(&setup.prices, units)?,
    })
}

/// `ceil(price_memory * mem + price_steps * steps)`, as the ledger computes it.
fn script_fee(prices: &crate::context::ExecutionPrices, units: Units) -> Result<u64> {
    let (m, s) = (prices.price_memory, prices.price_steps);
    let numerator = u128::from(m.numerator) * u128::from(units.mem) * u128::from(s.denominator)
        + u128::from(s.numerator) * u128::from(units.steps) * u128::from(m.denominator);
    let denominator = u128::from(m.denominator) * u128::from(s.denominator);
    u64::try_from(numerator.div_ceil(denominator))
        .map_err(|_| Error::Materialise("script fee overflows".to_string()))
}

/// Enough collateral for any tx: the fee of a maximum-size tx using the
/// whole per-tx execution limit and reading `ref_script_bytes` of reference
/// scripts (the most any script tx reads), times the collateral percentage.
fn collateral_lovelace(
    pp: &ProtocolParams,
    setup: &ScriptSetup,
    ref_script_bytes: u64,
) -> Result<u64> {
    let overflow = || Error::Materialise("collateral overflows".to_string());
    let percentage = setup.collateral_percentage;
    let execution = script_fee(
        &setup.prices,
        Units {
            steps: setup.limit.steps,
            mem: setup.limit.memory,
        },
    )?;
    let reference = refscript::fee_for(ref_script_bytes, pp)?;
    let most = max_fee(pp)?
        .checked_add(execution)
        .and_then(|f| f.checked_add(reference))
        .ok_or_else(overflow)?;
    let needed = u128::from(most) * u128::from(percentage);
    u64::try_from(needed.div_ceil(100)).map_err(|_| overflow())
}

/// An input as the evaluator sees it: its value, its address, its assets
/// and the reference script it carries.
type Resolved<'a> = (Input, u64, &'a Address, Assets, Option<&'a [u8]>);

/// Evaluate the tx's script run with the Plutus evaluator and return what it used.
fn measure(conway: &[u8], inputs: &[Resolved], setup: &ScriptSetup) -> Result<Units> {
    let encode = |e: minicbor::encode::Error<std::convert::Infallible>| {
        Error::Materialise(format!("encoding a resolved input: {e}"))
    };
    let mut utxos: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (input, lovelace, address, held, script) in inputs {
        let key = conway::TransactionInput {
            transaction_id: Hash::new(input.tx_hash.0),
            index: input.txo_index,
        };
        let value = conway::TransactionOutput::PostAlonzo(KeepRaw::from(
            conway::PostAlonzoTransactionOutput {
                address: address.to_vec().into(),
                value: assets::value(*lovelace, held)?,
                datum_option: None,
                script_ref: script.map(assets::script_ref),
            },
        ));
        utxos.push((
            minicbor::to_vec(&key).map_err(encode)?,
            minicbor::to_vec(&value).map_err(encode)?,
        ));
    }
    // `{2: [costs]}`: the Plutus V3 cost model.
    let cost_models = minicbor::to_vec(language_views(setup.cost_model))
        .map_err(|e| Error::Materialise(format!("cost model: {e}")))?;
    let results = uplc::tx::eval_phase_two_raw_with_protocol(
        conway,
        &utxos,
        Some(&cost_models),
        (setup.limit.steps, setup.limit.memory),
        (0, 0, 1000),
        setup.protocol_major,
        false,
        |_| (),
    )
    .map_err(|e| Error::Materialise(format!("script evaluation: {e}")))?;
    match results.as_slice() {
        [(_, result)] => {
            result
                .result()
                .map_err(|e| Error::Materialise(format!("the burner failed: {e}")))?;
            let used = result.cost();
            let units = |value: i64| {
                u64::try_from(value).map_err(|_| {
                    Error::Materialise(format!("the evaluator reported a budget of {value}"))
                })
            };
            Ok(Units {
                steps: units(used.cpu)?,
                mem: units(used.mem)?,
            })
        }
        other => Err(Error::Materialise(format!(
            "expected one script run, evaluated {}",
            other.len()
        ))),
    }
}

/// The run key that owns every source and experiment output: blake2b256 over
/// a tag, the funding key, the IR hash and the seed. `txflow run-key` writes
/// it out so leftover funds can be spent with other tools.
pub fn run_key(funding_key: &SecretKeyBytes, ir_hash: &str, seed: u64) -> SecretKeyBytes {
    let mut hasher = Hasher::<256>::new();
    hasher.input(b"txflow/run-key/v0");
    hasher.input(&funding_key.0);
    hasher.input(ir_hash.as_bytes());
    hasher.input(&seed.to_be_bytes());
    SecretKeyBytes(*hasher.finalize())
}

/// Name the transaction a materialise error happened in.
fn in_tx(name: &str, error: Error) -> Error {
    match error {
        Error::Materialise(message) => Error::Materialise(format!("tx `{name}`: {message}")),
        other => other,
    }
}

/// First 8 bytes of blake2b256 over the IR hash, the seed, the protocol
/// parameters used, the funding UTxOs spent (with their lovelace), the change
/// and funding addresses and the network magic: the same inputs give the same id.
/// `funding` must already be sorted, so offer order does not matter.
fn run_id(
    ir_hash: &str,
    seed: u64,
    pp: &ProtocolParams,
    funding: &[&OfferedUtxo],
    change_address: &Address,
    funding_address: &Address,
    magic: u32,
) -> String {
    let mut hasher = Hasher::<256>::new();
    hasher.input(b"txflow/run-id/v0");
    hasher.input(ir_hash.as_bytes());
    hasher.input(&seed.to_be_bytes());
    hasher.input(pparams_hash(pp).as_bytes());
    for utxo in funding {
        hasher.input(&utxo.tx_id);
        hasher.input(&utxo.index.to_be_bytes());
        hasher.input(&utxo.lovelace.to_be_bytes());
    }
    hasher.input(&change_address.to_vec());
    hasher.input(&funding_address.to_vec());
    hasher.input(&magic.to_be_bytes());
    let digest = hasher.finalize();
    hex::encode(digest.as_ref().iter().take(8).copied().collect::<Vec<u8>>())
}

/// Enterprise address (payment key only) of `key`.
pub(crate) fn key_address(key: &SecretKey, network: Network) -> Address {
    let key_hash = Hasher::<224>::hash(key.public_key().as_ref());
    Address::Shelley(ShelleyAddress::new(
        network,
        ShelleyPaymentPart::key_hash(key_hash),
        ShelleyDelegationPart::Null,
    ))
}

pub(crate) fn bech32(address: &Address) -> Result<String> {
    address
        .to_bech32()
        .map_err(|e| Error::Materialise(format!("address encoding: {e}")))
}

fn utxo_text(utxo: &&OfferedUtxo) -> String {
    format!("{}#{}", hex::encode(utxo.tx_id), utxo.index)
}

/// Choose the offered UTxOs to spend and how many sources each funding tx
/// creates, so that every funding tx stays under `max_tx_size`. The first
/// funding tx spends all selected UTxOs, so it has room for fewer sources.
fn plan_funding<'a>(
    offered: &'a [OfferedUtxo],
    sources: usize,
    total_sources: u64,
    min_change: u64,
    pp: &ProtocolParams,
) -> Result<(Vec<&'a OfferedUtxo>, Vec<usize>)> {
    if sources == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let rest_capacity = funding_capacity(1, pp);
    if rest_capacity == 0 {
        return Err(Error::Materialise(format!(
            "max_tx_size {} is too small for a funding transaction",
            pp.max_tx_size
        )));
    }
    let mut reserved_txs: usize = 1;
    for _ in 0..8 {
        let reserve = max_fee(pp)?
            .checked_mul(reserved_txs as u64)
            .ok_or_else(|| Error::Materialise("fee reserve overflows".to_string()))?;
        let needed = total_sources
            .checked_add(reserve)
            .and_then(|n| n.checked_add(min_change))
            .ok_or_else(|| Error::Materialise("funding total overflows".to_string()))?;
        let selected = select_offered(offered, needed)?;
        let first_capacity = funding_capacity(selected.len(), pp);
        if first_capacity == 0 {
            return Err(Error::Materialise(format!(
                "the {} offered UTxOs needed do not fit in one funding transaction; \
                 offer fewer, larger UTxOs",
                selected.len()
            )));
        }
        let mut sizes = vec![first_capacity.min(sources)];
        let mut left = sources.saturating_sub(first_capacity);
        while left > 0 {
            sizes.push(rest_capacity.min(left));
            left = left.saturating_sub(rest_capacity);
        }
        if sizes.len() <= reserved_txs {
            return Ok((selected, sizes));
        }
        reserved_txs = sizes.len();
    }
    Err(Error::Materialise(
        "funding plan did not converge".to_string(),
    ))
}

/// How many sources a funding tx with `inputs` inputs can create.
fn funding_capacity(inputs: usize, pp: &ProtocolParams) -> usize {
    let fixed = TX_OVERHEAD_BOUND
        .saturating_add(CHANGE_SIZE_BOUND)
        .saturating_add(INPUT_SIZE_BOUND.saturating_mul(inputs as u64));
    let room = pp.max_tx_size.saturating_sub(fixed) / OUTPUT_SIZE_BOUND;
    usize::try_from(room)
        .unwrap_or(usize::MAX)
        .min(SOURCES_PER_FUNDING_TX)
}

/// The smallest prefix of `offered` whose value covers `needed`.
fn select_offered(offered: &[OfferedUtxo], needed: u64) -> Result<Vec<&OfferedUtxo>> {
    let mut selected = Vec::new();
    let mut total: u64 = 0;
    for utxo in offered {
        if total >= needed {
            break;
        }
        total = total.saturating_add(utxo.lovelace);
        selected.push(utxo);
    }
    if total < needed {
        return Err(Error::Materialise(format!(
            "offered UTxOs hold {total} lovelace; the experiment needs {needed} \
             (sources, a fee reserve per funding tx, and change)"
        )));
    }
    Ok(selected)
}

fn resolved(refs: &[String], inputs: &[(Input, u64)]) -> Vec<ResolvedInput> {
    refs.iter()
        .zip(inputs)
        .map(|(r, (input, _))| ResolvedInput {
            reference: r.clone(),
            utxo: format!("{}#{}", hex::encode(input.tx_hash.0), input.txo_index),
        })
        .collect()
}

fn resolve_all(
    utxos: &BTreeMap<String, (Input, u64)>,
    refs: &[String],
) -> Result<Vec<(Input, u64)>> {
    refs.iter()
        .map(|r| {
            // Validated by derive; this only fails on an internal ordering bug.
            utxos
                .get(r)
                .cloned()
                .ok_or_else(|| Error::Materialise(format!("`{r}` is not built yet")))
        })
        .collect()
}

/// `(160 + output size) * coinsPerUTxOByte` for an ADA-only output to
/// `address`, sized with the largest coin encoding so it is an upper bound.
fn min_for(address: &Address, pp: &ProtocolParams) -> Result<u64> {
    // Map header, two keys, the address's bytes header (2) and bytes, a 9-byte coin.
    let size = 1 + 1 + 2 + address.to_vec().len() as u64 + 1 + 9;
    (OUTPUT_OVERHEAD + size)
        .checked_mul(pp.coins_per_utxo_byte)
        .ok_or_else(|| Error::Materialise("min UTxO overflows".to_string()))
}

/// Parse `change_address`: a Shelley payment address on `network`.
pub(crate) fn change_address(text: &str, network: Network) -> Result<Address> {
    let address =
        Address::from_bech32(text).map_err(|e| Error::Context(format!("change_address: {e}")))?;
    match &address {
        Address::Shelley(shelley)
            if shelley.network() == network
                && matches!(shelley.payment(), ShelleyPaymentPart::Key(_)) =>
        {
            Ok(address)
        }
        Address::Shelley(shelley) if matches!(shelley.payment(), ShelleyPaymentPart::Script(_)) => {
            Err(Error::Context(format!(
                "change_address `{text}` is a script address; use a key address"
            )))
        }
        Address::Shelley(_) => Err(Error::Context(format!(
            "change_address `{text}` is for another network"
        ))),
        _ => Err(Error::Context(format!(
            "change_address `{text}` is not a Shelley payment address"
        ))),
    }
}

/// `blake2b256:<hex>` over the protocol parameters used.
pub(crate) fn pparams_hash(pp: &ProtocolParams) -> String {
    let mut hasher = Hasher::<256>::new();
    for value in [
        pp.min_fee_a,
        pp.min_fee_b,
        pp.max_tx_size,
        pp.coins_per_utxo_byte,
    ] {
        hasher.input(&value.to_be_bytes());
    }
    // Script parameters only when present, so parameters without them hash
    // as they did before they were read.
    let script = (
        &pp.collateral_percentage,
        &pp.execution_unit_prices,
        &pp.max_tx_execution_units,
        &pp.cost_models,
        &pp.protocol_version,
    );
    if script != (&None, &None, &None, &None, &None) {
        let json = serde_json::to_vec(&script).unwrap_or_default();
        hasher.input(&json);
    }
    // Likewise the value size, read only when a tx mints.
    if let Some(size) = pp.max_value_size {
        hasher.input(b"max_value_size");
        hasher.input(&size.to_be_bytes());
    }
    // And the reference-script pricing, recorded only when outputs carry
    // scripts: its effective values, Conway's where the context leaves them
    // out, fractions in lowest terms, so equal pricing hashes alike however
    // it is written.
    if let Ok(pricing) = refscript::Pricing::of(pp) {
        hasher.input(b"reference_scripts");
        for value in [pricing.price.reduced(), pricing.multiplier.reduced()] {
            hasher.input(&value.numerator.to_be_bytes());
            hasher.input(&value.denominator.to_be_bytes());
        }
        hasher.input(&pricing.stride.to_be_bytes());
        hasher.input(&pricing.max_per_tx.to_be_bytes());
    }
    format!("blake2b256:{}", hex::encode(hasher.finalize()))
}

/// Fee of a transaction of the maximum size.
pub(crate) fn max_fee(pp: &ProtocolParams) -> Result<u64> {
    pp.min_fee_a
        .checked_mul(pp.max_tx_size)
        .and_then(|f| f.checked_add(pp.min_fee_b))
        .ok_or_else(|| Error::Materialise("fee overflows".to_string()))
}

/// Build, sign and balance: the change output takes inputs minus outputs minus
/// fee, and the fee is raised until it covers `a * size + b` of the signed tx.
pub(crate) fn build_signed(
    inputs: &[(Input, u64)],
    reference_inputs: &[Input],
    planned: &[PlannedOutput],
    metadata: &[u8],
    key: &SecretKey,
    pp: &ProtocolParams,
    format: TxFormat,
) -> Result<Built> {
    build_signed_with(
        inputs,
        reference_inputs,
        planned,
        metadata,
        key,
        pp,
        format,
        None,
        None,
        None,
        0,
    )
}

/// [`build_signed`] with the mint (or burn) part of a tx, and the bytes of
/// reference scripts its inputs carry.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_signed_minting(
    inputs: &[(Input, u64)],
    planned: &[PlannedOutput],
    metadata: &[u8],
    key: &SecretKey,
    pp: &ProtocolParams,
    format: TxFormat,
    minting: Option<&Minting>,
    ref_script_bytes: u64,
) -> Result<Built> {
    build_signed_with(
        inputs,
        &[],
        planned,
        metadata,
        key,
        pp,
        format,
        None,
        None,
        minting,
        ref_script_bytes,
    )
}

/// [`build_signed`], with a script run when `script` is given: the burner as
/// a witness, the redeemer on the fuel input, the collateral, the script data
/// hash, and the script's execution fee on top of the size fee. `window`, when
/// given, is the tx's validity interval. With `minting`, the tx mints or
/// burns, carries the policies' native scripts and is valid from their latest
/// slot, or from the window's start if that is later. `ref_script_bytes` are
/// the bytes of reference scripts the inputs and reference inputs carry: the
/// tx pays their fee ([`refscript::fee_for`]) on top of the size fee.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_signed_with(
    inputs: &[(Input, u64)],
    reference_inputs: &[Input],
    planned: &[PlannedOutput],
    metadata: &[u8],
    key: &SecretKey,
    pp: &ProtocolParams,
    format: TxFormat,
    script: Option<&ScriptRun>,
    window: Option<&Window>,
    minting: Option<&Minting>,
    ref_script_bytes: u64,
) -> Result<Built> {
    let ref_script_fee = refscript::fee_for(ref_script_bytes, pp)?;
    let min_change = match planned.iter().find(|o| o.lovelace.is_none()) {
        Some(change) if change.assets.is_empty() && change.script.is_none() => {
            min_for(&change.address, pp)?
        }
        Some(change) => assets::min_lovelace_with(
            &change.address,
            &change.assets,
            change.script.as_deref(),
            pp,
        )?,
        None => return Err(Error::Materialise("no change output".to_string())),
    };
    let total_in = inputs
        .iter()
        .try_fold(0u64, |acc, (_, l)| acc.checked_add(*l))
        .ok_or_else(|| Error::Materialise("input total overflows".to_string()))?;
    let fixed = planned
        .iter()
        .filter_map(|o| o.lovelace)
        .try_fold(0u64, |acc, l| acc.checked_add(l))
        .ok_or_else(|| Error::Materialise("output total overflows".to_string()))?;

    let mut fee: u64 = 0;
    for _ in 0..FEE_ROUNDS {
        let change = total_in
            .checked_sub(fixed)
            .and_then(|c| c.checked_sub(fee))
            .ok_or_else(|| {
                Error::Materialise(format!(
                    "inputs hold {total_in} lovelace, outputs need {fixed} plus fee {fee}"
                ))
            })?;
        if change < min_change {
            return Err(Error::Materialise(format!(
                "change of {change} lovelace is below the minimum {min_change} \
                 (inputs {total_in}, outputs {fixed}, fee {fee})"
            )));
        }
        let mut staging = StagingTransaction::new();
        for (input, _) in inputs {
            staging = staging.input(input.clone());
        }
        // Pallas sorts spent inputs but not reference inputs; sort both so
        // the tx id does not depend on the order the IR lists them in.
        let mut sorted_refs: Vec<&Input> = reference_inputs.iter().collect();
        sorted_refs.sort_by_key(|i| (i.tx_hash.0, i.txo_index));
        for input in sorted_refs {
            staging = staging.reference_input(input.clone());
        }
        let mut amounts = Vec::new();
        for output in planned {
            let lovelace = output.lovelace.unwrap_or(change);
            amounts.push(lovelace);
            let mut built = Output::new(output.address.clone(), lovelace);
            for (id, names) in &output.assets {
                for (name, quantity) in names {
                    built = built
                        .add_asset(Hash::new(*id), name.clone(), *quantity)
                        .map_err(|e| Error::Materialise(format!("build: {e}")))?;
                }
            }
            if let Some(script) = &output.script {
                built = built.set_inline_script(ScriptKind::PlutusV3, script.to_vec());
            }
            staging = staging.output(built);
        }
        let mut staging = staging.fee(fee).add_auxiliary_data(metadata.to_vec());
        let mut valid_from = window.and_then(|w| w.invalid_before);
        if let Some(minting) = minting {
            for (id, names) in &minting.mint {
                for (name, quantity) in names {
                    staging = staging
                        .mint_asset(Hash::new(*id), name.clone(), *quantity)
                        .map_err(|e| Error::Materialise(format!("build: {e}")))?;
                }
            }
            for script in &minting.scripts {
                staging = staging.script(ScriptKind::Native, script.clone());
            }
            valid_from =
                Some(valid_from.map_or(minting.valid_from, |slot| slot.max(minting.valid_from)));
        }
        if let Some(slot) = window.and_then(|w| w.invalid_hereafter) {
            staging = staging.invalid_from_slot(slot);
        }
        if let Some(slot) = valid_from {
            staging = staging.valid_from_slot(slot);
        }
        if let Some(run) = script {
            staging = staging
                .collateral_input(run.collateral.clone())
                .script(ScriptKind::PlutusV3, burner::script())
                .add_spend_redeemer(
                    run.fuel.clone(),
                    run.knobs.redeemer(),
                    Some(ExUnits {
                        mem: run.units.mem,
                        steps: run.units.steps,
                    }),
                )
                .add_language(ScriptKind::PlutusV3, run.cost_model.to_vec());
        }
        // Pallas drops metadata it cannot decode without an error, and the
        // metadata is what keeps the members of a conflict set distinct.
        if staging.auxiliary_data.is_none() {
            return Err(Error::Materialise(
                "the attribution metadata does not decode".to_string(),
            ));
        }
        let mut unsigned = staging
            .build_conway_raw()
            .map_err(|e| Error::Materialise(format!("build: {e}")))?;
        if let Some(run) = script {
            let (tx, body_hash) = redeemers_as_map(&unsigned.tx_bytes.0, run.cost_model)?;
            unsigned.tx_bytes = Bytes(tx);
            unsigned.tx_hash = Bytes32(body_hash);
        }
        if minting.is_some_and(|m| m.scripts.len() > 1) {
            unsigned.tx_bytes = Bytes(sort_native_scripts(&unsigned.tx_bytes.0)?);
        }
        let signed = unsigned
            .sign(key)
            .map_err(|e| Error::Materialise(format!("build: {e}")))?;
        let conway_bytes = signed.tx_bytes.0;
        let bytes = match format {
            TxFormat::Conway => conway_bytes.clone(),
            TxFormat::Dijkstra => conway_to_dijkstra(&conway_bytes)?,
        };
        let size = bytes.len();
        let required = pp
            .min_fee_a
            .checked_mul(size as u64)
            .and_then(|f| f.checked_add(pp.min_fee_b))
            .and_then(|f| f.checked_add(script.map_or(0, |run| run.script_fee)))
            .and_then(|f| f.checked_add(ref_script_fee))
            .ok_or_else(|| Error::Materialise("fee overflows".to_string()))?;
        if fee >= required {
            if size as u64 > pp.max_tx_size {
                return Err(Error::Materialise(format!(
                    "{size} bytes exceeds the maximum transaction size {}",
                    pp.max_tx_size
                )));
            }
            return Ok(Built {
                tx_id: signed.tx_hash.0,
                bytes,
                conway_bytes,
                fee,
                ref_script_fee,
                outputs: amounts,
            });
        }
        fee = required;
    }
    Err(Error::Materialise("fee did not converge".to_string()))
}

/// `{2: [costs]}`: the Plutus V3 cost model, as the script data hash and the
/// evaluator read it.
fn language_views(cost_model: &[i64]) -> conway::LanguageViews {
    conway::LanguageViews([(2, cost_model.to_vec())].into_iter().collect())
}

/// Pallas writes redeemers as the array `[[tag, index, data, ex_units]]`,
/// which Dijkstra no longer accepts. Rebuild the tx with them as the map
/// `{[tag, index] => [data, ex_units]}`, which Conway accepts too, and with
/// the script data hash over that map. Returns the unsigned tx and its new
/// body hash.
fn redeemers_as_map(tx: &[u8], cost_model: &[i64]) -> Result<(Vec<u8>, [u8; 32])> {
    let bad = |what: &str| Error::Materialise(format!("rewriting the redeemers: {what}"));
    let conway::Tx {
        transaction_body,
        transaction_witness_set,
        success,
        auxiliary_data,
    } = minicbor::decode(tx).map_err(|e| bad(&format!("decode: {e}")))?;
    let mut witnesses = transaction_witness_set.unwrap();
    let redeemers = match witnesses.redeemer.take().map(|r| r.unwrap()) {
        Some(conway::Redeemers::List(list)) => conway::Redeemers::Map(
            list.into_iter()
                .map(|r| {
                    (
                        conway::RedeemersKey {
                            tag: r.tag,
                            index: r.index,
                        },
                        conway::RedeemersValue {
                            data: r.data,
                            ex_units: r.ex_units,
                        },
                    )
                })
                .collect(),
        ),
        Some(map @ conway::Redeemers::Map(_)) => map,
        None => return Err(bad("no redeemers")),
    };
    let script_data = conway::ScriptData {
        redeemers: Some(redeemers.clone()),
        datums: witnesses.plutus_data.clone(),
        language_views: Some(language_views(cost_model)),
    };
    let mut body = transaction_body.unwrap();
    body.script_data_hash = Some(script_data.hash());
    witnesses.redeemer = Some(KeepRaw::from(redeemers));
    let rebuilt = conway::Tx {
        transaction_body: KeepRaw::from(body),
        transaction_witness_set: KeepRaw::from(witnesses),
        success,
        auxiliary_data,
    };
    let bytes = minicbor::to_vec(&rebuilt).map_err(|e| bad(&format!("encode: {e}")))?;
    let body_hash = Hasher::<256>::hash_cbor(&rebuilt.transaction_body);
    Ok((bytes, *body_hash))
}

/// Pallas keeps a tx's scripts in a hash map, so several native scripts come
/// out in any order. List them by policy id, so the same tx always has the
/// same bytes. The body, and so the tx id, does not change.
fn sort_native_scripts(tx: &[u8]) -> Result<Vec<u8>> {
    let bad = |what: &str| Error::Materialise(format!("ordering the native scripts: {what}"));
    let conway::Tx {
        transaction_body,
        transaction_witness_set,
        success,
        auxiliary_data,
    } = minicbor::decode(tx).map_err(|e| bad(&format!("decode: {e}")))?;
    let mut witnesses = transaction_witness_set.unwrap();
    if let Some(scripts) = witnesses.native_script.take() {
        let mut scripts: Vec<_> = scripts.to_vec();
        scripts.sort_by_key(|s| assets::script_hash(s.raw_cbor()));
        witnesses.native_script = conway::NonEmptySet::from_vec(scripts);
    }
    let rebuilt = conway::Tx {
        transaction_body,
        transaction_witness_set: KeepRaw::from(witnesses),
        success,
        auxiliary_data,
    };
    minicbor::to_vec(&rebuilt).map_err(|e| bad(&format!("encode: {e}")))
}

fn manifest_tx(
    index: usize,
    name: &str,
    kind: TxKind,
    built: &Built,
    inputs: Vec<ResolvedInput>,
    reference_inputs: Vec<ResolvedInput>,
    labels: Vec<String>,
) -> ManifestTx {
    ManifestTx {
        index,
        name: name.to_string(),
        kind,
        tx_id: hex::encode(built.tx_id),
        fee: built.fee,
        size: built.bytes.len(),
        inputs,
        reference_inputs,
        outputs: built.outputs.clone(),
        sources: vec![],
        labels,
        conflict_sets: vec![],
        orphan_on: vec![],
        collateral: None,
        cost: None,
        validity: None,
        mint: Mint::new(),
        assets: vec![],
        valid_from_slot: None,
        reference_scripts: vec![],
        reference_scripts_read: None,
        cbor_hex: hex::encode(&built.bytes),
    }
}

/// Label of the auxiliary-data entry `pad_bytes` uses, a list of 64-byte
/// byte strings: the ledger caps any single metadata byte string at 64 bytes,
/// so the padding is chunked.
pub const PAD_LABEL: u64 = 1023;
/// Byte strings in metadata are at most 64 bytes; CBOR adds a two-byte header
/// to each, so a padding chunk of 64 zero bytes inflates the tx by 66.
const PAD_CHUNK_BYTES: usize = 66;

/// Shelley-format auxiliary data:
/// `{674: {"msg": ["txflow/1 <origin>", "spec:<ir>", "run:<run>#<index>"]}}`,
/// plus the tx's own metadata and colour tag from the spec, if any, and, when
/// `pad_chunks` is non-zero, a list of that many 64-byte byte strings under
/// label 1023 as size padding. The run id and index also keep the members of
/// a conflict set distinct.
fn metadata(
    origin: &str,
    ir_prefix: &str,
    run_id: &str,
    index: usize,
    tx: Option<&Tx>,
    pad_chunks: usize,
) -> Vec<u8> {
    let empty = Metadata::new();
    let user = tx.map_or(&empty, |tx| &tx.metadata);
    let padded;
    let meta = if pad_chunks == 0 {
        user
    } else {
        let zero = format!("0x{}", "00".repeat(64));
        padded = {
            let mut m = user.clone();
            m.insert(
                txflow_core::metadata::Label(PAD_LABEL),
                serde_json::Value::Array(
                    std::iter::repeat_n(serde_json::Value::String(zero), pad_chunks).collect(),
                ),
            );
            m
        };
        &padded
    };
    auxiliary_data(
        &[
            &watermark(origin),
            &format!("spec:{ir_prefix}"),
            &format!("run:{run_id}#{index}"),
        ],
        meta,
        tx.and_then(|tx| tx.color.as_deref()),
    )
}

/// `{674: {"msg": [parts...]}}`.
pub(crate) fn message(parts: &[&str]) -> Vec<u8> {
    auxiliary_data(parts, &Metadata::new(), None)
}
