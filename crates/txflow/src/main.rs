//! `txflow` command line.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use txflow::context::{signing_key, ChainContext, NetworkName};
use txflow::error::{in_file, on_file, read_file, Error, Result};
use txflow::limits::Limits;
use txflow::network::Network;
use txflow::spec::ExperimentSpec;
use txflow::{expand, materialise, replay};

#[derive(Parser)]
#[command(name = "txflow", about = "Declarative transaction-flow experiments")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum NetworkArg {
    Testnet,
    Mainnet,
}

impl From<NetworkArg> for NetworkName {
    fn from(arg: NetworkArg) -> Self {
        match arg {
            NetworkArg::Testnet => NetworkName::Testnet,
            NetworkArg::Mainnet => NetworkName::Mainnet,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Check that a spec is runnable and describe what it builds.
    Check {
        spec: PathBuf,
        /// Also hold it to a deployment's limits file (e.g. `limits.json`).
        #[arg(long)]
        limits: Option<PathBuf>,
        /// Resolve the schedule against a network file (e.g. `networks/musashi.json`).
        #[arg(long)]
        network: Option<PathBuf>,
    },
    /// Print the JSON Schema for specs of the version this build reads.
    Schema,
    /// Print the pattern catalogue as Markdown.
    Catalogue,
    /// Print a limits file as sentences (Markdown list).
    Limits { file: PathBuf },
    /// Print a network file's relays as Markdown.
    Network { file: PathBuf },
    /// Expand an experiment spec into its graph IR (with derived relations).
    Expand {
        spec: PathBuf,
        /// Write the IR here instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Build and sign every transaction offline against a chain context.
    Materialise {
        spec: PathBuf,
        #[arg(long)]
        context: PathBuf,
        /// Write the manifest here instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Print the slot addresses of a pool key: fund each with the same amount
    /// so that runs can lease them. Prints addresses only, never keys.
    Slots {
        /// The pool's payment signing key (`.skey`).
        #[arg(long)]
        key: PathBuf,
        /// How many slots.
        #[arg(long, default_value_t = 10)]
        slots: u32,
        #[arg(long, value_enum, default_value_t = NetworkArg::Testnet)]
        network: NetworkArg,
    },
    /// Submit the manifest's funding transactions to a node (N2C) and wait
    /// until they are on chain. Funding already on chain is not sent again.
    Fund {
        spec: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        /// A fresh chain context: refused if its era or protocol parameters
        /// differ from the manifest's.
        #[arg(long)]
        context: PathBuf,
        /// The node's socket.
        #[arg(long)]
        socket: PathBuf,
        /// Write events (JSON lines) here instead of stdout.
        #[arg(long)]
        events: Option<PathBuf>,
        /// Give up if funding is not on chain within this long.
        #[arg(long, default_value = "20m")]
        timeout: String,
        /// How long to wait for the node's reply to one submission.
        #[arg(long, default_value = "120s")]
        reply_timeout: String,
        /// Look for the funding on chain this often.
        #[arg(long, default_value = "5s")]
        poll: String,
        /// Refuse to start above this mempool fill (0 to 1).
        #[arg(long, default_value_t = 0.9)]
        max_mempool_fill: f64,
        /// Give up when connecting to the node has kept failing this long.
        #[arg(long, default_value = "10m")]
        give_up_after: String,
        #[arg(long)]
        allow_full_mempool: bool,
    },
    /// Release the spec's schedule to a node over N2C LocalTxSubmission,
    /// observe inclusion, and give each transaction an outcome
    /// (`specs/replay-n2c.md`).
    Replay {
        spec: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        /// A fresh chain context: refused if its era or protocol parameters
        /// differ from the manifest's.
        #[arg(long)]
        context: PathBuf,
        /// The node's socket; every send goes there, whatever its target.
        #[arg(long)]
        socket: PathBuf,
        /// Resolve relay targets against a network file.
        #[arg(long)]
        network: Option<PathBuf>,
        /// Submitting connections (1 to 7); one more observes. At most 8
        /// connections to a node in total.
        #[arg(long, default_value_t = 4)]
        connections: usize,
        /// Write events (JSON lines) here instead of stdout.
        #[arg(long)]
        events: Option<PathBuf>,
        /// Write each transaction's outcome here (JSON).
        #[arg(long)]
        results: Option<PathBuf>,
        /// How long to wait for the node's reply to one submission; then the
        /// transaction is unknown and the connection is reopened.
        #[arg(long, default_value = "120s")]
        reply_timeout: String,
        /// Retry rejections for missing inputs that a pending transaction
        /// will create, for up to this long (off by default).
        #[arg(long)]
        retry_missing_inputs: Option<String>,
        #[arg(long, default_value = "10s")]
        retry_every: String,
        /// Observe the chain and the mempool this often.
        #[arg(long, default_value = "5s")]
        poll: String,
        /// Watch for inclusion this long after the last submission (default:
        /// the schedule's `observe_for`, else 10m).
        #[arg(long)]
        observe_for: Option<String>,
        /// Refuse to start above this mempool fill (0 to 1).
        #[arg(long, default_value_t = 0.9)]
        max_mempool_fill: f64,
        /// Give up when connecting to the node has kept failing this long.
        #[arg(long, default_value = "10m")]
        give_up_after: String,
        #[arg(long)]
        allow_full_mempool: bool,
    },
    /// Watch a node's mempool over one N2C connection: one tab-separated
    /// line per poll with its capacity, bytes and transaction count, and
    /// optionally a census of its transactions by class.
    Mempool {
        /// The node's socket.
        #[arg(long)]
        socket: PathBuf,
        /// Network magic for the handshake.
        #[arg(long)]
        magic: u64,
        /// Poll this often.
        #[arg(long, default_value = "2s")]
        every: String,
        /// Keep polling this long (default: one sample).
        #[arg(long = "for", default_value = "0s")]
        duration: String,
        /// Take a census: count the transactions of these manifests as ours
        /// (repeatable). One round trip per mempool transaction per poll.
        #[arg(long)]
        manifest: Vec<PathBuf>,
        /// Take a census and count transactions of exactly this many bytes
        /// as their own class (repeatable).
        #[arg(long = "size")]
        sizes: Vec<u64>,
        /// Write the lines here instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Write the run key (owner of every source and experiment output) as a
    /// cardano-cli signing key, to recover leftover funds with other tools.
    RunKey {
        spec: PathBuf,
        #[arg(long)]
        context: PathBuf,
        /// The `.skey` file to write. Treat it as a secret.
        #[arg(short, long)]
        output: PathBuf,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("txflow: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Check {
            spec,
            limits,
            network,
        } => {
            let limits = match limits {
                Some(path) => {
                    Limits::from_text(&read_file(&path)?).map_err(|e| in_file(&path, e))?
                }
                None => Limits::default(),
            };
            let network = match network {
                Some(path) => {
                    Some(Network::from_text(&read_file(&path)?).map_err(|e| in_file(&path, e))?)
                }
                None => None,
            };
            let report = txflow::check::check_within(&read_file(&spec)?, &limits, network.as_ref());
            if !report.ok {
                return Err(Error::Parse {
                    path: spec.display().to_string(),
                    message: report.errors.join("; "),
                });
            }
            write(None, |w| {
                for line in report.summary.iter().flat_map(|s| &s.description) {
                    writeln!(w, "{line}")?;
                }
                for warning in &report.warnings {
                    writeln!(w, "warning: {warning}")?;
                }
                Ok(())
            })
        }
        Command::Network { file } => {
            let network = Network::from_text(&read_file(&file)?).map_err(|e| in_file(&file, e))?;
            write(None, |w| Ok(write!(w, "{}", network.describe())?))
        }
        Command::Limits { file } => {
            let limits = Limits::from_text(&read_file(&file)?).map_err(|e| in_file(&file, e))?;
            write(None, |w| {
                for line in limits.describe() {
                    writeln!(w, "- {line}")?;
                }
                Ok(())
            })
        }
        Command::Catalogue => write(None, |w| {
            Ok(w.write_all(txflow::catalogue::markdown().as_bytes())?)
        }),
        Command::Schema => write(None, |w| {
            serde_json::to_writer_pretty(&mut *w, &txflow::schema::schema())?;
            Ok(w.write_all(b"\n")?)
        }),
        Command::Expand { spec, output } => {
            let spec = load_spec(&spec)?;
            let ir = expand::expand(&spec)?;
            // serde_yaml ends the document with a newline.
            write(output.as_deref(), |w| Ok(serde_yaml::to_writer(w, &ir)?))
        }
        Command::Materialise {
            spec,
            context,
            output,
        } => {
            let spec = load_spec(&spec)?;
            let ir = expand::expand(&spec)?;
            let context = ChainContext::load(&context)?;
            let manifest = materialise::materialise(&spec.experiment, &ir, spec.seed, &context)?;
            write(output.as_deref(), |w| {
                serde_json::to_writer_pretty(&mut *w, &manifest)?;
                Ok(w.write_all(b"\n")?)
            })
        }
        Command::Slots {
            key,
            slots,
            network,
        } => {
            let pool = signing_key(&read_file(&key)?).map_err(|e| in_file(&key, e))?;
            let network = network.into();
            // Slots are numbered from 1, as the Worker's funding pool numbers them.
            let slots = (1..=slots)
                .map(|slot| {
                    let key = txflow::funds::slot_key(&pool, slot);
                    Ok(serde_json::json!({
                        "slot": slot,
                        "address": txflow::funds::address(&key, network)?,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;
            let out = serde_json::json!({
                "pool": txflow::funds::address(&pool, network)?,
                "slots": slots,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Command::Fund {
            spec,
            manifest,
            context,
            socket,
            events,
            timeout,
            reply_timeout,
            poll,
            max_mempool_fill,
            give_up_after,
            allow_full_mempool,
        } => {
            let (_, _, run) = load_run(&spec, &manifest, &context)?;
            let opts = replay::Options {
                socket,
                connections: 1,
                reply_timeout: duration_arg("reply-timeout", &reply_timeout)?,
                retry_missing_inputs: None,
                retry_every: std::time::Duration::from_secs(10),
                poll: duration_arg("poll", &poll)?,
                observe_for: std::time::Duration::ZERO,
                give_up_after: duration_arg("give-up-after", &give_up_after)?,
                max_mempool_fill,
                allow_full_mempool,
                skip_descendants_of_rejected: false,
            };
            let timeout = duration_arg("timeout", &timeout)?;
            let log = events_out(events.as_deref())?;
            let report = runtime()?
                .block_on(replay::fund(run, opts, timeout, log))
                .map_err(Error::Replay)?;
            summarize(&report);
            Ok(())
        }
        Command::Replay {
            spec,
            manifest,
            context,
            socket,
            network,
            connections,
            events,
            results,
            reply_timeout,
            retry_missing_inputs,
            retry_every,
            poll,
            observe_for,
            max_mempool_fill,
            give_up_after,
            allow_full_mempool,
        } => {
            let (spec_doc, ir, run) = load_run(&spec, &manifest, &context)?;
            let network = match network {
                Some(path) => {
                    Some(Network::from_text(&read_file(&path)?).map_err(|e| in_file(&path, e))?)
                }
                None => None,
            };
            let schedule = spec_doc
                .schedule
                .clone()
                .ok_or_else(|| Error::Replay(format!("{} has no schedule", spec.display())))?;
            let plan = txflow::schedule::plan(&schedule, &spec_doc, &ir, network.as_ref())?;
            let mut sends = Vec::with_capacity(plan.sends.len());
            for send in &plan.sends {
                if send.via != txflow::schedule::Via::N2c {
                    return Err(Error::Replay(format!(
                        "`{}` is released via {}; replay supports n2c only so far",
                        send.tx,
                        send.via.as_str()
                    )));
                }
                let ix = run.graph.by_name(&send.tx).ok_or_else(|| {
                    Error::Replay(format!(
                        "`{}` is scheduled but not in the manifest",
                        send.tx
                    ))
                })?;
                sends.push((ix, send.at_ms));
            }
            let options = schedule.options.as_ref();
            let observe_for = match observe_for
                .as_deref()
                .or(options.and_then(|o| o.observe_for.as_deref()))
            {
                Some(text) => duration_arg("observe-for", text)?,
                None => std::time::Duration::from_secs(600),
            };
            let opts = replay::Options {
                socket,
                connections,
                reply_timeout: duration_arg("reply-timeout", &reply_timeout)?,
                retry_missing_inputs: retry_missing_inputs
                    .as_deref()
                    .map(|t| duration_arg("retry-missing-inputs", t))
                    .transpose()?,
                retry_every: duration_arg("retry-every", &retry_every)?,
                poll: duration_arg("poll", &poll)?,
                observe_for,
                give_up_after: duration_arg("give-up-after", &give_up_after)?,
                max_mempool_fill,
                allow_full_mempool,
                skip_descendants_of_rejected: options
                    .and_then(|o| o.skip_descendants_of_rejected)
                    .unwrap_or(false),
            };
            let log = events_out(events.as_deref())?;
            let report = runtime()?
                .block_on(replay::replay(run, sends, opts, log))
                .map_err(Error::Replay)?;
            if let Some(path) = results {
                write(Some(&path), |w| {
                    serde_json::to_writer_pretty(&mut *w, &report.results)?;
                    Ok(w.write_all(b"\n")?)
                })?;
            }
            summarize(&report);
            match report.gave_up {
                Some(why) => Err(Error::Replay(why)),
                None => Ok(()),
            }
        }
        Command::Mempool {
            socket,
            magic,
            every,
            duration,
            manifest,
            sizes,
            output,
        } => {
            let census = if manifest.is_empty() && sizes.is_empty() {
                None
            } else {
                let mut ours = std::collections::HashSet::new();
                for path in &manifest {
                    let doc: serde_json::Value = serde_json::from_str(&read_file(path)?)
                        .map_err(|e| in_file(path, e.into()))?;
                    let txs = doc["txs"].as_array().ok_or_else(|| {
                        Error::Mempool(format!("{} has no `txs`", path.display()))
                    })?;
                    for tx in txs {
                        let id = tx["tx_id"].as_str().ok_or_else(|| {
                            Error::Mempool(format!("{}: a tx has no `tx_id`", path.display()))
                        })?;
                        ours.insert(replay::n2c::tx_id_bytes(id).map_err(Error::Mempool)?);
                    }
                }
                Some(replay::mempool::Census { ours, sizes })
            };
            let opts = replay::mempool::WatchOptions {
                socket,
                magic,
                every: duration_arg("every", &every)?,
                duration: duration_arg("for", &duration)?,
                census,
            };
            let mut out: Box<dyn Write> = match &output {
                Some(path) => Box::new(std::io::BufWriter::new(
                    std::fs::File::create(path).map_err(on_file(path))?,
                )),
                None => Box::new(std::io::stdout()),
            };
            let summary = runtime()?
                .block_on(replay::mempool::watch(opts, &mut *out))
                .map_err(Error::Mempool)?;
            for (class, n, bytes) in &summary.classes {
                eprintln!("txflow: distinct {class}: {n} txs, {bytes} bytes");
            }
            if summary.distinct_capped {
                eprintln!(
                    "txflow: more than {} distinct transactions seen; the distinct totals are \
                     lower bounds",
                    replay::mempool::MAX_DISTINCT
                );
            }
            if !summary.other_sizes.is_empty() {
                let common: Vec<String> = summary
                    .other_sizes
                    .iter()
                    .take(10)
                    .map(|(len, n)| format!("{len} B x{n}"))
                    .collect();
                eprintln!("txflow: commonest other sizes: {}", common.join(", "));
            }
            if summary.polls == summary.failed_polls {
                return Err(Error::Mempool("no poll succeeded".to_string()));
            }
            Ok(())
        }
        Command::RunKey {
            spec,
            context,
            output,
        } => {
            let spec = load_spec(&spec)?;
            let ir = expand::expand(&spec)?;
            let context = ChainContext::load(&context)?;
            let ir_hash = txflow::derive::ir_hash(&ir)?;
            let key = materialise::run_key(&context.funding_key, &ir_hash, spec.seed);
            let envelope = serde_json::json!({
                "type": "PaymentSigningKeyShelley_ed25519",
                "description": format!("txflow run key for {}", spec.experiment),
                "cborHex": format!("5820{}", hex::encode(key.0)),
            });
            write_secret(&output, &serde_json::to_string_pretty(&envelope)?)
        }
    }
}

/// The spec, the manifest built from it (checked against the spec's IR
/// hash) and a fresh context (FR-022).
fn load_run(
    spec: &Path,
    manifest: &Path,
    context: &Path,
) -> Result<(ExperimentSpec, txflow::ir::Ir, replay::Run)> {
    let spec_doc = load_spec(spec)?;
    let ir = expand::expand(&spec_doc)?;
    let view: replay::state::ManifestView =
        serde_json::from_str(&read_file(manifest)?).map_err(|e| in_file(manifest, e.into()))?;
    let ir_hash = txflow::derive::ir_hash(&ir)?;
    if view.ir_hash != ir_hash {
        return Err(Error::Replay(format!(
            "{} was not materialised from {} (IR hash {} there, {ir_hash} here)",
            manifest.display(),
            spec.display(),
            view.ir_hash
        )));
    }
    let context = ChainContext::load(context)?;
    replay::check_context(&view, &context).map_err(Error::Replay)?;
    Ok((spec_doc, ir, replay::Run::new(view).map_err(Error::Replay)?))
}

fn duration_arg(flag: &str, text: &str) -> Result<std::time::Duration> {
    txflow::schedule::duration(text)
        .map(std::time::Duration::from_millis)
        .map_err(|e| Error::Replay(format!("--{flag}: {e}")))
}

fn events_out(path: Option<&Path>) -> Result<replay::events::EventLog> {
    let out: Box<dyn Write + Send> = match path {
        Some(path) => Box::new(std::io::BufWriter::new(
            std::fs::File::create(path).map_err(on_file(path))?,
        )),
        None => Box::new(std::io::stdout()),
    };
    Ok(replay::events::EventLog::new(out))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

fn summarize(report: &replay::Report) {
    let counts: Vec<String> = report
        .counts
        .iter()
        .map(|(k, v)| format!("{v} {k}"))
        .collect();
    eprintln!("txflow: {}", counts.join(", "));
}

fn load_spec(path: &Path) -> Result<ExperimentSpec> {
    ExperimentSpec::from_yaml(&read_file(path)?).map_err(|e| in_file(path, e))
}

/// Stream a document to a file or stdout. Streamed rather than built as a
/// `String` first: outputs can be hundreds of MB.
fn write(path: Option<&Path>, emit: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let Some(path) = path else {
        // Not `print!`, so a closed pipe is an error, not a panic.
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        emit(&mut out)?;
        return Ok(out.flush()?);
    };
    let file = std::fs::File::create(path).map_err(on_file(path))?;
    let mut out = std::io::BufWriter::new(file);
    emit(&mut out)
        .and_then(|()| Ok(out.flush()?))
        .map_err(|e| in_output(path, e))
}

/// Name the output file an error came from. Serializers wrap I/O failures in
/// their own error types, so every kind is named.
fn in_output(path: &Path, error: Error) -> Error {
    match error {
        Error::Io(e) => on_file(path)(e),
        other => on_file(path)(std::io::Error::other(other.to_string())),
    }
}

/// Write a secret: never over an existing file, readable by the owner only.
fn write_secret(path: &Path, text: &str) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(on_file(path))?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        // Leave no partial key behind for the next attempt to trip over.
        let _ = std::fs::remove_file(path);
        return Err(on_file(path)(e));
    }
    Ok(())
}
