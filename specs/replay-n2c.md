# Design: `fund` and `replay` over N2C

Status: design for a first implementation (FR-016, FR-017, FR-019 to FR-022). N2N
(FR-018) stays the planned second transport and is not covered here. It adds a second,
optional way to submit: everything that already submits txflow manifests (the relay
bridge, `cardano-cli`) keeps working.

## Scope

In scope:

- `txflow fund`: submit the manifest's funding transactions and wait until they are
  observed on chain (FR-016).
- `txflow replay`: release the schedule's sends at their offsets over N2C
  LocalTxSubmission to a node socket (FR-017, FR-019), record one JSON line per event
  (FR-020), observe inclusion, and give every submitted transaction an outcome at the
  end of the observation window (FR-021, partly).
- Both refuse a fresh chain context whose era or protocol-parameter hash differs from
  the manifest's (FR-022).

Outcomes in this version: **included**, **rejected** (with the node's reason) and
**not seen**. Telling a lost conflict, an orphan and a lost reference apart (the rest of
FR-021) needs the IR's derived relations and is left for later; until then those cases
appear as `not seen`, with the rejection reason when the node gave one.

Not in scope: N2N; finding the block a transaction landed in (observation gives the
first poll at which it was seen, which bounds inclusion from above); `expect`.

## Commands

```
txflow fund   SPEC --manifest M --context C --socket PATH [--events FILE]
txflow replay SPEC --manifest M --context C --socket PATH [--network FILE]
              [--connections N] [--events FILE] [--results FILE] [options below]
```

- `SPEC` is the spec the manifest was materialised from. `replay` resolves its schedule
  with `schedule::plan`, so sends, targets, transports and offsets mean what `check`
  reports. The manifest's `ir_hash` must match the spec's expansion.
- `--context` is a **fresh** chain context (FR-022): only its era and protocol
  parameters are compared with the manifest's; its UTxOs are not used.
- `--socket PATH` is the node every send goes to, whatever its target: one node per
  run in this version (several N2C targets would need one connection pool per node). A
  send whose transport is `n2n` is refused before anything is submitted.
- `--events` defaults to stdout; `--results` writes the outcome table (JSON) at the end.

```
txflow mempool --socket PATH --magic N [--every 2s] [--for DURATION]
               [--manifest M]... [--size BYTES]... [-o FILE]
```

`mempool` watches a node's mempool over one connection, for checking the load before a
run and for logging it during one. Each poll writes a tab-separated line: UTC
milliseconds, capacity, bytes, transaction count (`GetSizes`). `--for` defaults to one
sample. With `--manifest` or `--size` it also takes a census of the same snapshot
(`NextTx` until the snapshot ends): per class, transactions and bytes, where the
classes are ours (a manifest's `tx_id`s), each exact `--size`, and other. Class bytes
are the transactions' own CBOR; the node's size counts 4 more bytes per transaction
(Musashi, `rc-2026w45`: 204 bytes for one 200-byte transaction). A census
costs one round trip per mempool transaction per poll. At the end it prints the
distinct transactions seen per class and the commonest sizes among the others; it
remembers at most 1,000,000 distinct transactions, and past that says the totals are
lower bounds. A failed poll is reported and the connection reopened at the next one.

## Load on the node

A node serves many clients; replay must not be the one that overwhelms it.

- **At most 8 connections to a node in total**, observation included. `--connections`
  (default 4, range 1 to 7) sets the submitting connections; one more connection
  observes. Each connection carries one submission at a time, so at most 7 submissions
  are in flight.
- Connections are opened **one at a time**, at least 250 ms apart, all before time 0,
  and a failed connect or handshake is retried with exponential backoff (1 s doubling
  to 30 s). A connection that fails later is reopened the same way. No burst of
  connects, ever.
- **Giving up.** When connecting has kept failing for `--give-up-after` (default
  10 min), the node is taken to be gone: no further sends are released, observation
  stops, every transaction still pending gets its outcome as it stands, the results are
  written, and `replay` exits with an error (`fund` fails at once).
- Measured on Musashi (2026-11-24, Leios prototype `rc-2026w45`): one submission round
  trip is 39 ms; 1 connection sustains 25 tx/s, 4 sustain 100 tx/s, 8 sustain 181 tx/s.
  Through an SSH socket forward, a burst of new connections while the mempool was full
  made the forward's own connects to the node fail (`open failed: connect failed`), which
  clients saw as resets: one reason connections are long-lived and few.

## Time

- **Time 0.** When the manifest has `slots.start`, replay waits until the node's tip
  reaches that slot, then takes that instant as time 0, so validity windows that count
  from the start hold. The tip moves only with blocks, so time 0 can fall up to one
  block interval after the start slot's wall-clock time (10 slots in the first Musashi
  test). Without `slots.start`, time 0 is when replay is ready to send. If the tip is
  already past the start slot, replay warns and records how far in `late_slots`.
- Every event carries `t_ms`, milliseconds since time 0 from a monotonic clock
  (negative before time 0). The first event, `start`, records the wall-clock time
  (UTC) and the tip slot at time 0 (FR-020).
- A send is released at time 0 + `at_ms`. If its connection is still busy, it waits in
  that connection's queue; the lateness is visible as `sent.t_ms - at_ms`.

## Connections and order

- **Dependency affinity.** A transaction goes to the connection of its most recently
  sent parent that is not yet observed on chain (parents: the manifest transactions
  whose outputs it spends or reads, collateral included). Without such a parent it goes
  to the connection with the least work, counting the submission in flight (lowest
  index on ties), so a connection blocked on a full mempool gets no new work. One connection submits in order, so a
  parent's verdict always precedes its child's submission on that connection.
- Parents already on chain do not pin a transaction, so shared parents (funding,
  collateral) do not funnel everything into one connection.
- Across connections there is no ordering guarantee; schedules that send a child within
  a round trip of its parent on another connection rely on the retry option below.

## Submission

- Each submission waits at most `--reply-timeout` (default 120 s) for the node's reply.
  A node holds the reply while its mempool is full, so this is where a full mempool
  shows up. On timeout the transaction becomes **unknown** (it may have been added), the
  connection is closed (LocalTxSubmission cannot abandon a request) and reopened, and the
  observer resolves the transaction: in the mempool (`HasTx`) or on chain counts as
  accepted. A transaction the observer finds in neither is sent again, once per
  confirmed absence; replay never resends an unknown transaction blindly.
- **A repeated send** of one transaction (a later `every` wave, or a second release)
  is submitted again; the node rejects the copy as a duplicate. Once the node has
  accepted any copy, or while another copy awaits its reply, such a failure is
  logged (`duplicate: true`) and leaves the transaction's status as it was.
- **Rejections are final by default**: txflow submits descendants of rejected
  transactions on purpose (spec, Edge Cases). With the schedule option
  `skip_descendants_of_rejected`, descendants of a rejected transaction are not sent and
  get a `skipped` event.
- **Opt-in retry for missing inputs** (`--retry-missing-inputs DURATION`, retry every
  `--retry-every`, default 10 s): a rejection that names missing inputs
  (`AllInputsAreSpent`, or `BadInputsUTxO`; the errors that follow from a missing input,
  such as value not conserved, come with it) is retried only while some missing input is
  an output of a manifest transaction that is still pending (sent, accepted or unknown,
  and not yet on chain). A missing input that nothing pending will
  create makes the rejection final at once. A transaction waiting to retry does not hold
  its connection.
- Mempool fill is read (LocalTxMonitor `GetSizes`) before time 0. Above
  `--max-mempool-fill` (default 0.9 of capacity) replay refuses to start unless
  `--allow-full-mempool` is given. During the run the observer records it with every
  poll.

## Observation

One connection polls every `--poll` (default 5 s):

1. the tip slot;
2. LocalStateQuery `GetUTxOByTxIn` for every output of every transaction that has been
   sent and is not yet seen on chain, in queries of at most 5,000 inputs (about 80 ms
   each on Musashi, independent of size);
3. LocalTxMonitor `HasTx` for unknown transactions, and `GetSizes`.

A transaction is **on chain** once any of its outputs is seen, or once any descendant is
on chain (a child cannot be included before its parent). The `on_chain` event records
the tip slot of the poll that saw it. A transaction whose outputs are all spent by
transactions outside the manifest before a poll sees them is reported `not seen`.

Observation ends when every accepted transaction is on chain, or `observe_for` (schedule
option, or `--observe-for`, default 10 min) after the last send, whichever is first.

## Events (one JSON object per line)

Common fields: `t_ms`, `event`, and for transaction events `tx` (symbolic name) and
`tx_id`.

| `event` | Extra fields |
|---|---|
| `start` | `utc`, `tip_slot`, `connections`; for `replay` also `start_slot`, `late_slots` (how far the tip was past it), `experiment`, `run_id`, `ir_hash`, `sends` |
| `connect` | `conn` |
| `connect_failed` | `conn`, `reason`, `retry_in_ms` |
| `gave_up` | `conn`, `reason` (connecting failed for `--give-up-after`; the run ends) |
| `disconnect` | `conn`, `reason`; when a submission was waiting, also the transaction and `waited_ms` |
| `sent` | `conn`, `at_ms` (scheduled offset; null for a retry or resend), `attempt` |
| `accepted` | `conn`, `reply_ms`; or `resolved_by: "mempool"` when the observer found an unknown transaction there |
| `rejected` | `conn`, `reply_ms`, `attempt`, `reason` (classified), `missing`, `retry` (whether it will be retried), `duplicate` (another copy was already accepted or is in flight, so the status stays), `reason_cbor` (hex) |
| `timeout` | `conn`, `waited_ms` |
| `resend` | `conn` (an unknown transaction found neither in the mempool nor on chain) |
| `skipped` | `rejected_ancestor` |
| `on_chain` | `tip_slot` |
| `mempool` | `conn`, `tip_slot` (during the run), `capacity_bytes`, `size_bytes`, `txs` |
| `outcome` | `outcome`, `causes`, `at_ms`, `first_sent_ms`, `last_sent_ms`, `reply_ms`, `attempts`, `on_chain_slot`, `reason`, `reason_cbor` |
| `end` | `outcomes`: count per outcome |

`reason` is `all_inputs_spent`, `bad_inputs` (with `missing`, the inputs named) or
`other`; `reason_cbor` is always the node's full reply.

## Encodings Pallas 1.4.0 lacks

Pallas 1.4.0 knows eras up to Conway (6); the Leios prototype is Dijkstra (7). The
N2C stack (multiplexer, handshake, LocalTxSubmission, LocalStateQuery and
LocalTxMonitor framing) works unchanged (N2C version 23 negotiated); these messages are
encoded here instead:

- the submitted transaction: `EraTx(7, bytes)`;
- rejection reasons, kept raw: `[[7, [error...]]]`, where `AllInputsAreSpent` is `[3]`
  and `BadInputsUTxO` is `[1, [1, [0, [1, #6.258([txin...])]]]]` (observed on Musashi,
  `rc-2026w45`; any other shape is `other`);
- `GetUTxOByTxIn`: `[0, [0, [7, [15, #6.258([txin...])]]]]`, reply `[utxo-map]`;
- `HasTx`: the era-wrapped id `[7, txid]` (Pallas's own encoding gets the connection
  dropped), `GetSizes` (`[9]`, reply `[10, [capacity, size, count]]`), and `NextTx`
  (`[5]`, reply `[6, [era, #6.24(bytes .cbor tx)]]`, or `[6]` at the snapshot's end).

## Code

- `crates/txflow/src/replay/` (`n2c.rs` connections and codecs, `state.rs` the
  manifest graph and per-transaction state, `events.rs` the event log, `mod.rs`
  submission, observation and orchestration, `mempool.rs` the `mempool` command), and
  three subcommands in `main.rs`.
- New dependencies, in the `txflow` crate only (not `txflow-core`, so the WebAssembly
  build is unaffected): `pallas-network = "=1.4.0"` (the same Pallas pin) and `tokio`.
- Tests: codecs against fixtures captured from Musashi; affinity, retry and outcome
  rules as pure functions. There is no automated end-to-end test against a node; the
  runs on Musashi below are the end-to-end checks.

## First test (Musashi, 2026-11-24)

140 sends (40 setup at time 0, 100 workload over 10 minutes, clean-up) over 4
connections, with `--retry-missing-inputs 15m`: 140 accepted, 140 included, no
rejection, retry, timeout or reconnect. Node replies p50 40 ms, max 203 ms. Workload
sends left at most 11 ms after their offset; the 33 setup sends at time 0 waited up to
1.4 s, while connections were still being opened one by one (since then, they are opened
before time 0). The mempool held 0.7 to 4.4 MB of 10.2 MB meanwhile.
