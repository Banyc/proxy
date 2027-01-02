# The proxy opt-in test inventory

This file records every `#[ignore]`d test in the workspace members. `cargo
test` silently skips them all, so each one's opt-in classification is named
here and machine-checked by `python3 tools/check-ignored.py`, which fails if a
test is added, removed, renamed, or reclassified without this manifest being
updated — an unnoticed `#[ignore]` skip is impossible.

Run the checker after touching any `#[ignore]`d test (including its doc and
its reason string):

```sh
python3 tools/check-ignored.py
```

## Scope model (pointer)

The proxy's lifetime/ownership scopes (process, config generation, listener,
connector, route graph, pool entry, probe, session, flow/request, dial/call,
reverse-tunnel registration, reverse-tunnel initiator actor) are defined with
code anchors and ownership rules in `README.md` ("Lifetime and ownership
scopes"), summarized in `ARCHITECTURE.md`, and tied to the refactor evidence in
`perf/isp-udp-cap/REPORT.md`.

## Classifications

- **perf** — an *asserting* test kept opt-in because it is an end-to-end
  throughput benchmark. `perf_bulk_rtp_mux` pushes 32 MiB through a real
  proxy chain and asserts byte-exact delivery at the receiver
  (`assert_eq!`/`debug_assert_eq!` on the read total), then prints the
  achieved MiB/s. It is a real gate — it fails on a relay corruption or a
  wedged session — but the run is wall-clock-measured and takes seconds, so
  it stays opt-in. Run it with:

  ```sh
  cargo test -p tests --lib perf_bulk_rtp_mux -- --ignored
  ```

  The byte-exactness property it checks is the same class the default-tier
  `*_relays_bytes_byte_exact` tests assert on smaller transfers; the
  benchmark adds the bulk-throughput measurement on top. The checker
  requires its body to keep an assertion token, so the integrity check
  cannot silently evaporate while staying ignored.

  `proxy_path_matched_rtt_delta` is `perf` for the same reason — an end-to-end
  run against the real `proxy` binary, too slow for the default suite — but it
  asserts **only instrument sanity and delivery integrity** (something was
  measured, nothing was left unanswered, every echo matched, every arm dialed,
  the topologies really were compared at the same end-to-end base RTT — the
  protocol-only arm against its regime's calibration — the direct arm really
  carried bulk traffic, and every stream-pool arm really observed a ready pool
  entry before its window opened). It asserts **no product bound**. See "The
  deployed-path diagnosis" below.
- **unrunnable** — a test whose triggering condition cannot be produced on
  this host. `basics` waits for a real OS suspend/resume notification
  (`spawn_suspend_watcher` with the system clock); that cannot be faked in a
  test process. The decision rule it exercises is pinned by the
  deterministically-runnable clock-seam tests in the same module
  (`a_gap_past_the_tolerance_notifies_the_resume_signal`,
  `the_suspend_threshold_pins_the_coefficient_and_is_strict`). The
  checker requires the `#[ignore]` reason to state the constraint, so it
  stays visible. It cannot be run on this host at all.

## Ignored-test manifest

Each line is `RELATIVE_PATH::fn = classification`. The set must equal the
`#[ignore]`d tests found in the member crates by `tools/check-ignored.py`.

```ignored-manifest
tests/src/stream.rs::perf_bulk_rtp_mux = perf
common/src/lifecycle/suspend.rs::basics = unrunnable
server/tests/proxy_path_perf.rs::proxy_path_matched_rtt_delta = perf
```

## Performance: the tri-mandate constitution (pointer)

The operator's product constitution is **three mandates** — low tail latency
of the interactive lane, reasonable goodput of that lane (`delivery = 1.000`
without inflating its own wire), and high goodput of the bulk lane — and they
apply to this workspace's product as a whole, `proxy` included. The mandates
are **asserted by `rtp_mux`**, which owns the production dual-lane topology
(`rtp_mux/GATE.md`, "Performance", states the full constitution with each
bound's derivation; `netem_test/tests/README.md` carries the pointer table).
The bounds are never restated here, or anywhere else — one authority per
mandate.

Run the asserting gates from the `rtp_mux` checkout:

```sh
# M2 (default tier — runs on every cargo test -p rtp_mux; deterministic counts):
cargo test -p rtp_mux

# M1, median-of-3 tail-latency floor (opt-in full tier):
cargo test --release -p rtp_mux --test rtp_mux_jitter -- \
    --ignored jitter_duallane_constitution_gate_p99 --nocapture --test-threads=1

# M3, bulk-goodput capacity fraction (opt-in full tier):
cargo test --release -p rtp_mux --test dual_lane_mandates -- \
    --ignored bulk_lane_goodput_stays_above_capacity_fraction --nocapture --test-threads=1
```

Proxy owns no mandate bound. The layer's per-stream/per-byte allocation and
relay freedoms are pinned by its own default-tier tests, and the constitution's
gates live with their topology owner. `proxy` does own one **diagnosis** (the
`perf`-tier scenario below); a diagnosis reports, and any threshold it asserts
is about its own instrument.

## The deployed-path diagnosis (`perf` tier)

`server/tests/proxy_path_perf.rs::proxy_path_matched_rtt_delta` measures the
assembled artifact the operator runs — the `proxy` binary from a real config
file, entered through the access server's own TCP listener, with
`access_server` → `stream.upstream` hop `rtpmux://…` → `proxy_server`, and the
hop impaired by the same seeded `netem_test` instrument the tri-mandate arms
use — against the same load shape on the same `rtp_mux` transport with no proxy
in the path, and against the same binary's `proxy_server` entered by the
harness's own protocol client (the chain minus its access-server ingress), at
**matched end-to-end client-to-echo base RTT**.

```sh
cargo test --release -p server --test proxy_path_perf -- --ignored --nocapture
```

**Tier.** `perf` in this file's own inventory — and `full` in the shared gate
manifest, because the shared checker reserves `perf` for a report-only
scenario (see "Two vocabularies share the word `perf`") — opt-in, report-only
with respect to the product. It asserts
only its instrument (non-zero samples, zero unanswered requests, echo
integrity, every arm dialed, matched base RTT, bulk traffic actually carried)
and it restates no mandate bound: those live in `rtp_mux/GATE.md` §Performance
and the mandate metrics are reported, never gated here.

**Cost.** Measured 429.9 s wall-clock on a warm release build over 71 arms (38
pair arms and 6 protocol-only arms, which are the run's own `arms` list — 44
entries — less its `proto_arms` list, 6; plus the 27 stream-pool arms in its
three `pool_*_arms` lists), on a host whose one-minute load average was 5.7–7.9
at start and 1.9–5.8 at finish (three runs, `finished in 427.65s`, `427.79s` and
`429.86s`, all exit 0); the previous revision measured 414 s over 65 arms (32 pair arms)
on a host also running three concurrent agent builds;
earlier figures were 292 s and 260 s over the 40-arm set on a quieter machine,
and 234 s over the 34-arm set. The six arms the mid-window-ingress pair adds
(carried at all three regimes) are +24 s over the previous revision's declared
403.6 s. An earlier revision of this section said 67 arms
over "34 pair arms, 6 protocol-only arms, 27 stream-pool arms"; that does not
add up on any revision, because 34 is the *total* arm count of the revision
before the protocol-only arms existed (its `report.json` lists 34 arms and no
`direct_proto` arm), so the line mixed one revision's total with another's
breakdown. The counts are stable only if they are read from the run's own
`report.json`, which is why they are quoted that way here. It starts the
real binary once per proxy arm (5–9 per run, plus one per protocol-only arm and
three per stream-pool replication — control, pooled-at-readiness, pooled with
settle), one in-process `rtp_mux` server + two `NetemPair` instances per direct
arm, and spends 4 s of interactive load (plus a 2 s drain) or a 3 s + 5 s bulk
window per arm. The pool arms add 27 binary starts (3 replications × 3 arms ×
3 regimes), each 4 s of load, plus the pool's own readiness wait (0.3 s at
25 ms OWD, 1.1 s at 100 ms) and a 3 s settle on the settled arm. The controls
added alongside the client-fronting and byte-relay pair cost 3 cadence arms at
25 ms OWD (`direct_front_relay` twice, at 25 ms and 100 ms, and its two
relay-stack siblings once each) plus one warm-cadence arm at each 25 ms-OWD
scale.

**Coverage.** Baseline: the tri-mandate `clean` impairment shape, the 256 B
interactive message, the `rtpmux` hop. Arms vary one dimension from it:

| cell | covered by |
| --- | --- |
| scale: 25 ms vs 100 ms one-way (≈50 ms vs ≈190 ms RTT) | `regime=clean25`, `regime=field100` |
| impairment: 2 % iid loss vs lossless, jitter held | `clean25` vs `jitter25` |
| load shape: request/response depth 1 vs ~5 ms pipelined cadence | `shape=rr` vs `shape=cadence` |
| multiplexing: one vs four concurrent access flows on one hop | `shape=flows4` |
| state: an established flow's own window vs the same window with a **fresh ingress** opened halfway through it | `shape=ingress1`, one dimension from `shape=rr`, at all three regimes |
| lane: interactive lane under a bulk flow (the flow migrates to the bulk lane) | `shape=bulk` on `clean25_shaped` |
| layer: proxy chain vs direct transport | every pair, both topologies |
| attribution: client-side TCP fronting, server-side byte relay | `direct_tcp_front`, `direct_relay` (cadence, 25 ms OWD) |
| attribution: those two stages stacked — the chain minus the proxy protocol, its stream wrappers and its chain plumbing | `direct_front_relay` (cadence, 25 ms and 100 ms OWD) |
| attribution: the proxy's own relay implementation, one wrapper layer per arm — `TimeoutStreamShared` plus the proxy's `copy_bidirectional` fork, then that plus `async_speed_limit::Limiter::new(f64::INFINITY)` | `direct_front_relay_tout`, `direct_front_relay_timed` (cadence, 25 ms OWD) |
| window: the measured window opening on the client's first write vs after one warm round trip | `cadence` vs `cadence_steady` (25 ms OWD) |
| mitigation: a configured, background-pre-paired `[stream.pool]` vs no pool | `proxy_chain_pool` vs `proxy_chain_nopool`, paired per replication, at all three regimes |
| warm-up: the window opening the moment the pool reports ready vs 3 s later | `proxy_chain_pool_ready` vs `proxy_chain_pool`, one dimension apart |
| attribution: the chain's access-server ingress (TCP accept, chain selection, pooled connect) | `direct_proto` — the same binary with only `proxy_server` listeners, entered by the harness's own protocol client (rr + cadence, every regime) |
| clock: the connection's establishment measured on the arm's own side of `connect()` vs charged to the chain's first message | every arm's `connect_ms`; the chain's establishment appears in its `first_ms` instead |
| metric: p50/p75/p90/p95/p99/p99.9/max, over-250 ms count, the slow samples' index span / episode count / longest run, per-segment wire multiple, delivery | every arm |
| metric: the cold-connection total (`connect_ms` + first echo) and its `rtp_mux` lane-pairing and proxy-protocol parts | every arm (`connect_ms`, `mux_dial_ms`, `protocol_ms`, `first_ms`, `cold_total_ms` in `report.json`; the cold table on stdout) |

**Deliberately empty cells.** Burst (Gilbert-Elliot) impairment: the
tri-mandate `hostile` arm's model is measured at the `rtp_mux` layer, and this
scenario's job is the *level* delta, which the iid-loss and lossless arms
bracket. Residual-loss / retransmission accounting above the transport: the
per-segment wire multiple is reported, its cause is not decomposed. The bulk
arm is a **composite** (rate shaping plus flow migration) and is reported as a
range because it varied 0.28–0.99× of the direct arm across three runs; it is
not attributed. Cross-host RTT asymmetry and real NIC/scheduler paths: every
arm is loopback, so host-local CPU and loopback TCP are inside the measurement.
The relay-stack arms (`direct_front_relay_tout`, `direct_front_relay_timed`) and
the warm arm (`cadence_steady`) are not run at 100 ms OWD: they exist to
separate the relay implementation and the window's start from the delta the
25 ms-OWD cadence carries, and the 100 ms-OWD direct arm is itself a queueing
artifact of the harness (its in-process-echo arm carries 452–492 of 760–783
samples over 250 ms across two runs), so a further control there would not
attribute. The protocol-only arm's *cadence* row at 100 ms OWD has the same
shape for the same reason and is quoted, not attributed. **The split of the
`rtp_mux` lane pairing into the `rtp` session handshake and the mux pairing is
not measured**: that needs an arm against `rtp`'s own public session API, in a
crate this workspace does not own, and the pairing is reported whole. **Why a
freshly born mux session is unusable for about a second** — the settle the pool
arms need (see "The `[stream.pool]` mitigation" below) — is not attributed: the
instrument shows the effect, not its cause, and the candidates (the session's
own path exploration settling, its send-window ramp, the second lane's lazy
birth) are listed as candidates only. **The pool's behaviour above its 16-entry
queue depth is not measured**: every pool arm dials one flow, so what a burst of
more than 16 concurrent new flows pays, and whether the queue drains in time for
a 17th, is outside this scenario. **The pool's lifetime across a config reload
or a system resume is not measured either**; the reload path replaces the pool
wholesale and no arm reloads.

**Matched RTT.** Because the chain has more hops than the direct arm, the
delta is only interpretable at matched end-to-end client-to-echo base RTT, and
"loopback is negligible" is measured rather than assumed: each regime is
calibrated on the round-trip arm, and the direct link's one-way delay is
corrected by half the difference. Measured correction was `0 ms` in every
regime (chain 41.5 ms vs direct 41.0 ms at 25 ms OWD; 192.0 ms vs 192.2 ms at
100 ms OWD), so the chain's extra loopback hops add no measurable baseline. The
protocol-only arm is asserted against the regime's calibrated direct base by the
same tolerance (measured 41.0 vs 41.0 ms at `clean25`, 40.7 vs 40.9 at
`jitter25`, 191.9 vs 192.2 at `field100`), because it carries the proxy server's
loopback upstream hop that the chain also carries. The
per-arm `base` column is the shape's own minimum and is **not** the matched
baseline — a queued pipelined arm has none; the delta table prints the
calibration pair's `cal_P`/`cal_D` instead.

**What the delta is, and what the establishment charge is made of.** Matching
the base RTT does not by itself make the two windows comparable, because they
open at different points in their connection's lifecycle: `Target::connect()`
establishes the direct arm's `rtp_mux` stream before its window opens, while the
chain arm's `connect()` is a TCP accept at the access server, so the chain's
window opens while the mux session, the proxy protocol preamble and header, the
flow-kind dispatch and the upstream TCP connect are still being made. Two arms
carry that reading rather than assuming it: the plain `cadence` arm's samples
above 250 ms form **one contiguous run starting at index 0** (98 of ~800 at
25 ms OWD with 2 % loss, 81 at 0 % loss, 646 at 100 ms OWD), and the `flows4`
arm shows exactly four such samples — one per concurrent flow — with the
round-trip arm showing exactly one, at index 0. A steady-state cost cannot have
that shape: it would be spread across the arm and would scale with the sample
count rather than with the number of connections. `cadence_steady` — the same
cadence with one warm round trip taken before the window opens, on both
topologies — measures that established path: its proxy-minus-direct p99
collapses to +20.3 ms at 2 % loss and +32.8 ms at 0 % loss (the previous
revision measured −5.6 and +25.1 ms, i.e. the same collapse with the two
regimes' order swapped), with zero samples above 250 ms in either topology,
against +242 and +296 ms for the unwarmed arms in the same run.

Because the windows open at different points, one arm's first-sample latency
cannot be compared across topologies on its own. Each arm records what its own
`connect()` did, and `connect_ms + first echo` is then the same clock on every
topology: the client's first act of connecting to its first echo. Two full runs
(A, then B) attribute the charge:

| regime | topology | run | connect | of which lane pairing | of which protocol | first echo | total |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `clean25` (2 % loss) | `proxy_chain` | A / B | 0.2 / 0.1 | – | – | 447.0 / 531.3 | 447.2 / 531.4 |
| `clean25` | `direct_transport` | A / B | 341.4 / 339.4 | 341.3 / 339.4 | – | 44.7 / 47.8 | 386.1 / 387.2 |
| `clean25` | `direct_proto` | A / B | 330.7 / 336.2 | 330.5 / 336.2 | 0.3 / 0.0 | 62.0 / 69.1 | 392.8 / 405.3 |
| `jitter25` (0 % loss) | `proxy_chain` | A / B | 0.2 / 0.1 | – | – | 410.1 / 415.4 | 410.3 / 415.4 |
| `jitter25` | `direct_transport` | A / B | 299.2 / 327.7 | 299.2 / 327.7 | – | 46.7 / 49.2 | 346.0 / 376.9 |
| `jitter25` | `direct_proto` | A / B | 298.1 / 351.2 | 298.1 / 351.2 | 0.0 / 0.0 | 65.5 / 67.5 | 363.6 / 418.7 |
| `field100` | `proxy_chain` | A / B | 0.1 / 0.1 | – | – | 1286.5 / 1299.1 | 1286.6 / 1299.2 |
| `field100` | `direct_transport` | A / B | 1105.7 / 1127.0 | 1105.7 / 1127.0 | – | 193.7 / 193.2 | 1299.4 / 1320.2 |
| `field100` | `direct_proto` | A / B | 1098.7 / 1099.3 | 1098.7 / 1099.3 | 0.0 / 0.0 | 222.1 / 224.5 | 1320.8 / 1323.8 |

**The charge is the `rtp_mux` lane pairing.** (This table and the counts in
this paragraph were measured on the pins *before* `rtp_mux` v0.0.23; the
re-measurement below supersedes them, names what changed and why.) It is
7.3-8.3 base RTTs at the two 25 ms-OWD scales and 5.8 at 100 ms OWD, and the
**proxy-free** direct
transport pays all of it before its window even opens. Across the two runs the
pairing reproduces within 12 % (339-341 ms at `clean25`, 299-328 at `jitter25`,
1099-1127 at `field100`), and the lossless regime removes only 12-16 % of it, so
the cost is structural rather than a loss realisation. The proxy protocol's own
bytes (flow kind, preamble, relay header) cost at most 0.3 ms. So the `+242 ms`
proxy-minus-direct p99 the unwarmed cadence reports at `clean25` is a
**clock-placement artifact**: on one clock the direct transport pays the same
pairing the chain charges to its first message.

**Re-measured on the current pins (2026-09-28, 405 s, host load 2-5 on 10
cores): the 7-8 base RTTs are gone, and the charge is ~3 round trips.** The
table above was measured with `rtp_mux` before **v0.0.23**, which landed
`fix(rtp_mux): dial the two lanes' rtp sessions concurrently`; the
re-measurement above ran at the **v0.0.27** the manifest carried then
(`58710e0ca578`), and the manifest now pins **v0.0.31**. Both lanes' `rtp`
opening handshakes now run under one `tokio::try_join!` over `interactive` and
`bulk` in `rtp_mux/src/connector/dial.rs` (`:228` at the pinned v0.0.31; `:212`
at the v0.0.27 these runs were measured on) instead
of one after the other, so the second lane's handshake — its two round trips
plus its random pre-handshake delay — is no longer serialized onto the first's.
That is the drop: against the two recorded runs the pairing falls by
**125-127 ms at `clean25` and 435-457 ms at `field100`**, against the
predicted `2 x base RTT + a 0..50 ms opening jitter` of 82-132 ms and
384-434 ms (run B's `field100` reading sits 23 ms past the top of that range,
against the two recorded runs' own 21 ms spread at that scale).

| regime | base RTT | chain cold total | lane pairing | pairing / base RTT |
| --- | --- | --- | --- | --- |
| `clean25` | 41.0 | 261.0 | 213.9 | 5.2 |
| `jitter25` | 40.9 | 236.5 | 211.7 | 5.2 |
| `field100` | 191.8 | 873.7 | 670.3 | 3.5 |

Only two scales are in the set, so the linear read is a bound, not a fit with a
residual: the pairing falls from 5.2 to 3.5 base RTTs when the base RTT grows
4.7x, which by itself proves an absolute component. The two points give
`~3.0 x RTT + ~90 ms`; the ~90 ms is the size of one `rtp` opening jitter draw
(a random `0..=50 ms` per lane) plus task and flush overhead, and because each
arm dials once the fixed term is estimated only to roughly +/-40 ms.

**The three round trips, named.** `rtp::udp::FrameDeliveryIo::connect` is two
lockstep legs — `Hello -> HelloAck`, then `Confirm -> ConfirmAck`
(`rtp/src/traffic_shaping/control/handshake/opening/mod.rs:93`) — and the third
is the client's first complete mux frame, the server's birth-liveness heartbeat
written after the server reads the lane hello — `rtp_mux/src/server.rs`'s
`write_birth_heartbeat_result`, called from each post-hello admission branch
(`:960` at the pinned v0.0.31; `:916` at the v0.0.27 these runs were measured
on, where that line was the function's own body).
The birth waits on both lanes under `try_join!`, so the two lanes cost three
round trips total, not six. The chain adds **0.06 base RTT**: its cold total is
`+2.7 ms` over the proxy-free direct arm at `clean25` and `+10.4 ms` at
`field100`, and `connect_ms` is the TCP accept alone (`0.07-0.15 ms` in every
arm). The proxy protocol's own bytes remain at most `0.9 ms`.

**There is no ack round trip in the ingress to remove.** The client writes the
upgrade preamble and the relay header back to back and reads nothing
(`common/src/proxy_runtime/client/stream.rs:147,153`), and the access server
replies with a `RouteResponse` only on the echo path
(`common/src/proxy_runtime/route_header/stream.rs:58`) — for a real ingress the
header exchange is one-way. So the only round trips a fresh ingress pays are
the birth's three, and those live in `rtp_mux`.

The raw run is `target/proxy_path_perf/it158_run1.log` (harness JSON beside it
in `report.json`), produced at `dev` = `499130fa75d6`.

**The chain's ingress stage and its extra relay leg are bounded, not
resolved.** Their contribution is the difference from the protocol-only arm,
which is a single sample per regime per run: run A gives +54 ms at `clean25`,
+47 at `jitter25` and −34 at `field100`, run B +126, −3 and −25 ms. The spread
(two runs, same revision, same seeds; ~1.3 base RTT at the 25 ms scales, and the
sign flips at 100 ms) is the run-to-run spread of the unwarmed first sample, so
the honest bound is: the chain's ingress plus its extra relay leg is at most a
two-base-RTT effect and never a large share of the charge, and this instrument
cannot resolve it further without more samples of the same arm.

**A fresh ingress during a running window does not birth a session, and does
not disturb the established flow (measured, not assumed).** The cell the
previous revision recorded as empty — "no arm opens a birth while an
established flow's window runs" — is now `ingress1`: an established depth-1
request/response flow whose window is already running, with a second client
connection to the access server opened halfway through it (2023–2148 ms into a
4 s window). Three runs, same host, adjacent arms, one-minute load 5.7–7.9 at
start and 1.9–5.8 at finish (`finished in` 427.65 / 427.79 / 429.86 s, all exit
0); the established flow's own samples before the ingress are the within-arm
control. The established flow's steady tail is unchanged by the ingress: over
the two runs that print the first-sample-excluded phase, `clean25` proxy chain
p99 is 47.9 → 49.5 ms (run B) and 51.0 → 48.7 ms (run C), `jitter25` 48.5 →
48.7 and 49.9 → 49.0, `field100` 197.5 → 197.0 and 195.2 → 195.2 — deltas of at
most 2.3 ms and of both signs. The single sample above 250 ms in each chain arm
is **index 0** in every run — the arm's *own* establishment, the same
start-of-window charge the plain `rr` arm shows (`proxy_chain/rr` max 252.8–268.9
ms, `first_idx=0`) — and the `after` phase of every arm contains zero.

The ingress itself is not a birth: across the three runs its own first echo is
**46.4–51.7 ms at `clean25`, 49.5–50.5 at `jitter25` and 198.1–199.1 at
`field100`**, against base RTTs of 40.7–41.4 and 191.1–192.4 ms — one base RTT
to within 10.6 ms (0.14–0.26 RTT at `clean25`, 0.03–0.04 at `field100`) — where
the *birth* charged to the same arm's first sample is 260–874 ms. The direct
arm's connector reports the mechanism directly: `mux_session_reused = true` on
the ingress dial at all three regimes in every run (`report.json`,
`ingress_reused`). The `rtp_mux` code path
agrees: `RtpMuxConnector::connect_with_lane_and_key` returns
`session.open_stream(lane)` when `live_session` has an entry for the address
(`rtp_mux/src/connector/mod.rs`'s `live_session` inside
`connect_with_lane_and_key`: `:362` at the pinned v0.0.31, `:353` at the v0.0.28
these ingress runs were measured on), and the proxy's chain uses one
process-wide connector instance (`protocol/src/stream_proto/connect.rs`'s
`build_rtp_mux_connector` at `:102-110`, whose one instance it hands to
`spawn_mux_connector`).

So the bracket that suggested otherwise — `proxy_chain/flows4` showing four
over-250 ms samples and `direct_transport/flows4` none — is not four births
interfering: it is **one** birth per address, deduplicated by the connector's
in-flight-dial waiters (`rtp_mux/src/connector/mod.rs`'s
`live_session`/`live_dial_waiters`/`in_flight_dials` dedup in the
`ConnectorCommand::Connect` arm: `:813-838` at the pinned v0.0.31, `:804-820`
at the v0.0.28 these runs were measured on), charged to each
of the four flows' first sample, because the chain's `connect()` is only a TCP
accept while the direct arm's `connect()` absorbs the pairing. The mid-window
ingress is the case that separates those readings, and it says the operator's
shape pays a fresh ingress about one base RTT plus 6–11 ms and leaves the
established flow's tail alone. What the arm cannot catch — an ingress to a
different upstream key, a birth forced by a session death, a disturbance shorter
than one cadence, and the wire denominator — is recorded in the
`gate-coverage-gaps` block below.

**Its guard has three clauses and every one is shown fail-able.**
`ingress_missing` reddens the two-dial clause, `ingress_unanswered` the
completed-round-trip clause and `ingress_at_edge` the strictly-inside-the-window
clause (each message in the vacuity table above). The first draft of the
completed-round-trip clause **could not fail**: `IngressReading`'s derived
`Default` gave `first_ms = 0.0`, which is finite, so a lost ingress read as a
completed zero-latency one and `ingress_unanswered` exited 0. The probe caught
it; the sentinel is now `f64::NAN` in a hand-written `Default`, so the clause
fails on exactly the condition it names.

**The remaining steps, each bounded or empty.** The pool is not a factor for
any arm *above*: those configs declare no pool, so `connect_with_pool`'s `pull`
is a keyed miss that returns immediately, on the access server's hop connect and
on the proxy server's upstream connect alike; both sides take the same fallback
dial. The upstream connect is a loopback TCP connect inside the proxy server,
and the protocol-only arm pays it too, so it is inside the one-RTT residue, not
in the charge. **The locus is `rtp_mux`'s dual-lane birth**, reached through
`rtp_mux::RtpMuxConnector::connect_stream_with_lane`; `proxy` does not own that
crate, so the finding is reported here with its evidence and no change is made
to it.

**The `[stream.pool]` mitigation, measured.** A deployment can move the charge
off the request path by pre-pairing the hop through the stream pool
(`[stream.pool]`), whose entries connect in the background at start-up. Three
arms per replication measure that, all on one clock: `proxy_chain_nopool` (the
same chain with no pool), `proxy_chain_pool_ready` (pooled, window opened the
moment the pool reports a ready entry) and `proxy_chain_pool` (pooled, window
opened 3 s after that readiness). Warm-ness is observed from *outside* the
binary, which is what the previous revision could not do: the pool now exports
`stream.pool.ready{key}` on the monitor listener — established-and-unpulled
connections per key, moved by the three events that push a connection into or
out of the queue — and each pooled arm asserts it observed at least one such
entry for its own hop key before opening its window, so an arm that merely
configured a pool cannot race its own first dial. The pool banked its full
queue (16 of 16) every time, after a wait that is **one pairing's worth**, not
dial×16: 314–393 ms at 25 ms OWD and 1088–1102 ms at 100 ms OWD. That is what
per-address session reuse would predict — the first entry pairs the session and
the rest open streams on it — but the instrument sees the queue depth, not which
entry paid for it, so the sharing is an inference and the wait is the
observation.

| regime | replication | control (no pool) | pooled, window at readiness | pooled, +3 s settle |
| --- | --- | --- | --- | --- |
| `clean25` (41.2 ms base) | A / B / C | 425.5 / 518.7 / 438.9 | 388.4 / 397.3 / 356.3 | **66.6 / 70.9 / 61.2** |
| `jitter25` (41.2 ms base) | A / B / C | 456.8 / 402.7 / 467.9 | 440.6 / 348.3 / 326.7 | **57.9 / 113.4 / 58.1** |
| `field100` (191.8 ms base) | A / B / C | 1321.6 / 1291.7 / 1420.8 | 386.6 / 481.0 / 702.2 | **206.8 / 206.6 / 201.9** |
| `clean25` median | | 438.9 | 388.4 | **66.6 (0.139×)** |
| `jitter25` median | | 456.8 | 348.3 | **58.1 (0.127×)** |
| `field100` median | | 1321.6 | 481.0 | **206.6 (0.156×)** |

**The pool removes the charge almost entirely — but only once the session has
settled, and that is not observable.** The settled arm's cold-connection total
is 0.13–0.16× the unpooled control's at every regime: 438.9 → 66.6 ms at
`clean25`, 456.8 → 58.1 at `jitter25`, 1321.6 → 206.6 at `field100`: from
10.7–11.1 base RTTs down to 1.4–1.6 at 25 ms OWD, and from 6.9 down to 1.1 at
100 ms OWD. That is better than the
direct transport's own cold path (386–387 ms, 1299–1320 ms), because the direct
arm pays the same pairing inside its `connect()`. The spread is small — six of
the nine settled replications lie within 5 ms of their regime's median, one
`jitter25` replication at 113.4 ms being the only outlier — so this is a
decisive positive, not a noise reading. Every number in the table is a reported
arm; the settle curve quoted just below is probe evidence instead (one
replication per point, kept because it is what the arm's 3 s constant is chosen
from).

What it does **not** fix is the window between readiness and usability. An arm
that opens its window the moment the pool reports a ready entry — which is what
"configure the pool and dial" amounts to, and what an arm without a readiness
probe would measure by accident — still pays most of the charge at `clean25`
(388.4 ms, 0.88× the control) and gets a wild reading at `field100` (386.6 /
481.0 / 702.2 ms, 0.29–0.53×). A probe on this revision measured the settle
curve directly: 0 / 1 / 3 s costs 369 / 65 / 61 ms at 25 ms OWD and
579 / 205 / 212 ms at 100 ms OWD. So a freshly born mux session is not usable
for about a second even though its pool has already banked sixteen streams on
it, and **the pool's exported warm-ness is necessary but not sufficient: nothing
observable distinguishes "banked" from "usable"**. A deployment that restarts
and takes traffic immediately therefore pays the full charge for its first flow
(or its first second), and the mitigation's value is realized only after that.
The remaining empty cells name what is not attributed here.

**Deployment decision (nightly): the pool stays empty.** The deployed access
config ships `[stream] pool = []`, and this section's benefit does not apply to
the traffic that deployment serves. The charge measured here is per **cold
connection**, and a cold connection is created per *client connection* to the
access server — so for a client that multiplexes its traffic over one
long-lived mux session it is paid **once per session**, not once per request.
Pre-pairing would save one establishment per session lifetime, in exchange for
a resident population of warm connections on both relays (see the readiness
gauge above), and steady state is unchanged either way. Revisit if the client
shape changes to many short-lived connections — one per request or per page
load — which is the pattern these arms model and the regime where the
0.13–0.16× applies.

**Run-to-run stability.** Both full runs are green on this revision's healthy
path and are the two columns of the cold table. The lane pairing reproduces
within 12 %; the chain's own unwarmed first sample does not (`clean25` 447 then
531 ms) and neither does the ingress residue, which is why the ingress bound
above is stated as a bound. The chain's totals do sit within the previous
revision's independently measured cold connection (404–494 ms at 41 ms base
RTT, 1416 ms at 192 ms), whose own spread is the same shape. The previous
revision's caveat stands: the control arms' per-arm p99 varies tens to ~200 ms
run to run, while the over-250 ms counts are stable. A third attempt at a load
average of 25 reproduced every calibration base (41.4/41.6, 41.4/41.2,
192.0/191.4 ms) but failed the pre-existing bulk-saturation instrument
assertion before the cold table printed: the direct arm carried 0.381 MiB/s
against the 0.477 MiB/s floor. That is the harness under host load, not the
change — the bulk arm's own goodput varies 0.28–0.99× between runs — so the bulk
cell is quoted, never gated.

**The pool run.** One further full run on the revision that adds the pool arms
(58 arms, 414 s, on a host also running three concurrent agent builds) is the
run the stream-pool table and the pool's readiness waits are quoted from. It
reproduced every calibration base (41.2/41.2, 41.4/41.1, 191.8/192.0 ms) and
the unwarmed arms' charge (the `clean25` chain `rr` arm still 511.6 ms, the
`field100` one 1305.9 ms, the `jitter25` one 418.9 ms), so the pool arms are
additive readings beside the existing matrix rather than a re-measurement of it.

**Vacuity.** `PROXY_PATH_PERF_FAULT=zero_samples` empties an arm,
`PROXY_PATH_PERF_FAULT=unanswered` issues a request that is never answered,
`PROXY_PATH_PERF_FAULT=warm_unanswered` leaves the warm arm's pre-window round
trip unanswered — the steady arm's own instrument path, rather than its load
shape — `PROXY_PATH_PERF_FAULT=undialed` discards an arm's dial record after
it ran, so an arm with samples reports no cold-connection reading, and
`PROXY_PATH_PERF_FAULT=pool_unwarmed` runs the pooled arm against a config that
declares no pool, so its readiness barrier must fail,
`PROXY_PATH_PERF_FAULT=ingress_missing` never opens the mid-window ingress, so
that arm dials once instead of twice, `ingress_unanswered` opens it but never
completes its round trip and does not book it as unanswered, so the guard's
"never completed" clause must fail instead, and `ingress_at_edge` records it at
established-sample index 0, so the guard's "strictly inside the window" clause
must fail. All eight must fail the
guard their own path shares with the healthy runs. Demonstrated on the
committed revision, each a separate run at exit 101:

| injection | failing arm and message |
| --- | --- |
| `zero_samples` | `INSTRUMENT: arm proxy_chain/rr measured zero samples` |
| `unanswered` | `INSTRUMENT: arm proxy_chain/rr left 1 request(s) unanswered` |
| `warm_unanswered` | `INSTRUMENT: arm proxy_chain/cadence_steady measured zero samples` (a warm-up that never completed produced no sample, so the zero-sample assertion is the one that fires) |
| `undialed` | `INSTRUMENT: arm proxy_chain/rr never dialed, so it measured no connection` |
| `pool_unwarmed` | `INSTRUMENT: the stream pool never banked 1 ready connection(s) for key rtpmux://127.0.0.1:60402 within 10 s, so this arm cannot tell a warm pool from a cold one and must not claim to have measured one (last error: None; pool samples seen: [])` |
| `ingress_missing` | `assertion \`left == right\` failed: INSTRUMENT: the mid-window-ingress arm proxy_chain/ingress1 dialed 1 connection(s), not 2 (the established flow plus the fresh ingress), so it did not measure the ingress it claims` |
| `ingress_unanswered` | `INSTRUMENT: the ingress of arm proxy_chain/ingress1 was issued 1033 ms into the window but never completed a round trip (first echo = NaN ms)` |
| `ingress_at_edge` | `INSTRUMENT: the ingress of arm proxy_chain/ingress1 landed at established-sample index 0 of 41 — it must be strictly inside the window, or there is no before/after to compare` |

The `pool_unwarmed` message is the vacuity that matters for the mitigation:
`last error: None` proves the monitor endpoint answered every poll, and
`pool samples seen: []` proves the barrier failed because the pool had nothing
to report rather than because the instrument could not ask. The barrier is the
same code path in the pooled runs, so an unwarmed pool cannot be reported as
warm there either.

The guard that `unanswered` exercises is real in healthy runs too: it is what
caught the cadence arm's own write-half teardown truncating in-flight echoes,
which is now fixed by holding the write half open across the drain.

## The config-reload contract

The `proxy` binary watches its config path(s) (`file_watcher_tokio`, one
detached watcher thread per path) and reloads the running process when one
changes. The process holds every session the operator's client has — the client
multiplexes its traffic over one long-lived mux session — so a reload that
drops a session costs a cold establishment the client cannot get back, and a
reload that crashes the process costs every session at once. The contract below
is what the running process does; every clause names the test that asserts it.

**A bad reload is refused and the live generation is retained.** A config the
process cannot read, parse or resolve is reported once (`Failed to prepare
reload; live config unchanged`) and nothing is committed: the listener keeps
its socket, its handler and its route, and every session in flight keeps being
served and keeps the destination it was opened against. The four shapes are
pinned by `server/tests/reload_safety.rs::
an_invalid_reload_is_refused_and_the_live_generation_keeps_serving` (bytes that
do not parse; a schema-invalid field; a missing required field; an address that
does not resolve). `server/tests/reload_partial_commit.rs` pins the one state
where a commit *does* partially fail — a listener that died between preparation
and commit — and which pieces of the new generation are live in it.

**A good reload costs a live session nothing.** A config that resolves is
committed in place: a listener whose key is unchanged adopts the new handler on
the socket it already owns, so no connection is ever refused, and a session
opened before the reload keeps serving and keeps the destination it was routed
to. `reload_safety.rs::
a_valid_reload_never_refuses_a_connection_and_keeps_the_live_session` hammers
the listener with fresh connections across the reload window and fails on a
single refusal; `server/tests/lifecycle_soak.rs` asserts the same property
under repeated reloads, including a listener retired by a reload while a
session on it stays in flight.

**A zero-byte config file is refused, not applied.** A writer that truncates a
file and then writes it leaves a zero-byte file on disk between the two
syscalls. Read then, the file parses as the default configuration, which has no
listeners at all: applying it retires every listener and drops every session on
them, and the write that follows restores a listener nobody is connected to.
The reader therefore refuses an empty file, naming the path
(`server/src/config/multi_file_config.rs`), on the reload path and at startup
alike; on a reload it is reported and the live generation is retained. Pinned
end to end by `reload_safety.rs::
a_truncated_config_file_is_refused_and_the_live_session_survives`, and at the
reader by `a_zero_byte_config_file_is_refused_and_named` with
`a_comment_only_config_file_is_accepted_as_an_empty_configuration` as its
control — a comment-only file is still a valid listenerless configuration, and
it is the idiom the lifecycle soak writes to retire a generation. At startup it
is `server/tests/binary.rs::
an_empty_config_file_is_refused_before_any_side_effect`: the refusal names the
path and precedes every side effect.

**A write storm is one reload of the last complete file.** Two writes in quick
succession collapse into a single reload that reads the second, so the first
write's destination serves nothing
(`reload_safety.rs::
a_reload_storm_collapses_to_the_last_write_and_never_applies_the_truncated_file`).
A truncate followed within the debounce window (1 s, `RELOAD_DEBOUNCE`) by a
write never applies the zero-byte state, because every watcher event restarts
the window. The window is what makes a *stalled* truncation — a writer that
holds the file empty for longer than the debounce — the one case the debounce
cannot cover, and is why the reader-level refusal above exists.

**The watcher's own path is part of the contract.** Deleting the config file,
replacing it with a directory, or making it unreadable does not stop the
service: each drives a refused reload with the live generation still serving,
and the watcher keeps watching the path so a later valid write is applied
(`reload_safety.rs::
the_watcher_survives_every_failure_mode_of_its_config_path`, whose cases open
with a barrier — a committed handler swap — that proves the watch is armed
before the path is broken, so the case is the armed-path one and not the
arming race below). Replacing the file atomically — write a sibling, rename it
over the watched path, the common deployment shape — is a normal successful
reload that keeps the socket and the live session (`reload_safety.rs::
an_atomically_replaced_config_file_is_applied_and_keeps_the_live_session`).

**A path that is absent when the watch is established is re-armed, not
reported.** `notify` cannot establish a watch on a path that is not there, and
`main` treats a failed root task as fatal; by the time the watcher thread runs,
a valid configuration has already been read and bound, so reporting the
absence would shut the process down and drop every live session over a path
that is about to come back. The watcher therefore retries while the path is
absent and reports only a failure a retry cannot fix
(`server/src/config/mod.rs::
run_watch_thread`; pinned by
`a_config_path_that_is_absent_at_arming_is_re_armed_not_reported_as_fatal`,
which requires no terminal exit while the path is absent and a delivered
change once it exists, and by
`every_configured_config_file_gets_its_own_watcher`, which places three paths
in three directories so a signal after a write to each can only come from that
path's own watcher). A config path missing at *startup* is still refused, by
`read_validated_config` before any side effect: `server/tests/binary.rs::
a_missing_config_file_is_refused_before_any_side_effect` and
`an_empty_config_file_is_refused_before_any_side_effect`, plus
`server/tests/config_watch.rs` for the change signal itself.

**A change landing during the initial generation is not lost.** The serve loop
subscribes to the config-change signal *before* it reads the initial config, so
a broadcast that lands while the first generation is being built is pending on
the subscription and drives a reload instead of being dropped
(`server/tests/reload_generation_liveness.rs::
a_change_during_the_initial_generation_is_not_lost`). Without the early
subscription the operator's edit is never applied at all — a reload that never
happens, rather than one that is refused.

**A listener generation is retired when the generation that replaces it is
committed.** `server/tests/reload_generation_liveness.rs::
a_reload_installs_a_live_generation_and_retires_the_one_it_replaces` reads both
directions from the same observable (the route-chain RTT probes each generation
owns): the reloaded generation dials its hop, and the superseded one stops.

**Not covered.** The reload path holds the whole binary, not the transport: a
reload's effect on the *stream pool* and on a live `rtp_mux` session's internals
is not measured here (see the `proxy-path@state=config-reload-and-suspend`
coverage gap below). The watcher's *terminal* failure path — the one that
reports a `Failed` root task when a retry cannot fix the watch — has no
end-to-end test, because its trigger (a watch that fails while the path exists)
cannot be produced deterministically on this host; the path that is
reachable — an absent path — is the one that must *not* be terminal, and it is
pinned above.

## The dual-mandate declaration (time and coverage)

`netem-tools check-gate` is the shared checker that enforces the
perf-test dual mandate of `AGENTS.md` ("The perf-test dual mandate — time and
coverage") from a crate's own `GATE.md`: `gate-perf-design` names each declared
scenario with its tier, its nominal cost, how it stands to a reference row and
the coverage cells it claims; `gate-budgets` states each tier's budget and the
reference rows; and `gate-coverage-gaps` records the cells the set does not
cover, with the reason. It reads three further blocks: `gate-manifest` (the
shared tier taxonomy, `target::test = tier`, for the scenario directory the
invocation is pointed at — the same set this file's `ignored-manifest` records
in `tools/check-ignored.py`'s vocabulary), `gate-asserting` (the asserting /
report-only split) and `gate-perf-guard-helpers` (the asserting helpers a
report-only `perf` scenario reaches — empty here, see below).

One invocation covers **one package and one scenario directory**, so the command
names the package that owns this workspace's perf scenario:

```sh
netem-tools check-gate --crate . server server/tests GATE.md
```

The three blocks it needs that this file did not have before are below. The
`gate-manifest` block is scoped to `server/tests` (the directory the invocation
is pointed at), and `gate-perf-guard-helpers` is empty because no scenario of
this package is in the report-only `perf` tier.

```gate-manifest
proxy_path_perf::proxy_path_matched_rtt_delta = full
```

```gate-asserting
proxy_path_perf::proxy_path_matched_rtt_delta
```

```gate-perf-guard-helpers
```

`tests`'s `perf_bulk_rtp_mux` (a `--lib` unit test of the package `tests`) and
`common`'s `basics` are outside this invocation; they stay recorded in
`ignored-manifest` and checked by `tools/check-ignored.py`.

### Two vocabularies share the word `perf`

This file's `ignored-manifest` calls `proxy_path_matched_rtt_delta` `perf`,
meaning *an asserting end-to-end performance scenario, kept opt-in because it is
slow*. The shared checker's `perf` tier means **report-only**: it scans the
scenario's own body for an assertion token and refuses a `perf` row that has
one, then scans every asserting helper the scenario reaches. This scenario
asserts its own instrument — one `assert!` in the body itself, plus its
`assert_sane` guard, `assert_matched_rtt`, `assert_proto_rtt_matched` and the
pooled arms' readiness barrier below it — so the shared taxonomy files it as
`full`. Both labels describe the same `#[ignore]`d opt-in scenario; only the
contract each one names differs, and nothing about the test changes.

### The declared rows, and why only two

The checker's row identity is a compiled test: a `gate-perf-design` row is
`<target>::<test>`, resolved from the compiled test binaries, and a family needs
at least two rows — its reference and a row stating a relation against it. Two
consequences fix the shape of this declaration:

- **Every arm of the diagnosis is inside one test.** The 71 arms the scenario
records are internal — the loops over regimes, shapes, controls and pool
replications in `server/tests/proxy_path_perf.rs` — not 65 tests, so no arm can
be a row. A row per arm needs the scenario split into 65 test functions (a
change to the perf scenario itself, which this declaration may not make) or a
grammar extension in the shared tooling, which this crate does not own. The
arm-level inventory, its cells and its attribution are therefore the prose and
the `gate-coverage-gaps` lines below, not rows.
- **The `server` package owns exactly one opt-in scenario**, so the reference
row cannot be a sibling measurement. It is the cheapest scenario in the same
directory that the diagnosis's instrument actually depends on:
`monitor::the_monitor_router_serves_health_metrics_and_both_session_tables`
serves and asserts the `/metrics` route the pooled arms' readiness barrier
polls (`wait_pool_ready` → `http_get` → `pool_ready_from_metrics`). The
diagnosis stands against it as a **composite**, which is the honest reading: it
varies five dimensions from that reference, and there is no sibling arm one
dimension away from it.

The `default` budget below covers only the rows declared here, not the
package's whole default tier (which this declaration does not enumerate).

```gate-perf-design
monitor::the_monitor_router_serves_health_metrics_and_both_session_tables = default | 0.2 | baseline | proxy-instrument@layer=monitor+route=metrics-and-sessions+metric=routes-served
proxy_path_perf::proxy_path_matched_rtt_delta = full | 429.9 | composite(hop,impairment,metric,scale,shape) | proxy-path@hop=rtpmux+impairment=iid2pct-and-lossless-and-shaped+scale=owd25-and-owd100+shape=rr-cadence-flows4-bulk-ingress1+metric=latency-and-cold-connection-and-goodput
```

```gate-budgets
default = 5
full = 480
baseline = monitor::the_monitor_router_serves_health_metrics_and_both_session_tables
drift = 0.5
drift_floor_s = 2.0
```

### The arm inventory the grammar cannot hold

The diagnosis records **71 arms**: 38 pair arms (a `proxy_chain` and a
`direct_transport` arm per shape and regime, plus the attribution ladder and
the two controls), 6 protocol-only arms and 27 stream-pool arms. Each line below
is an arm group, the dimension it varies from the group above it, and the
regimes it runs at — the one-dimension-per-arm rule applied to the scenario's
own structure rather than to a row set.

| arm group | arms | dimension varied | regimes |
| --- | --- | --- | --- |
| `rr` calibration pair (`proxy_chain/rr`, `direct_transport/rr`) | 6 | reference (256 B, depth 1, 4 s window) | clean25, jitter25, field100 |
| `cadence` pair (`proxy_chain/cadence`, `direct_transport/cadence`) | 6 | `shape`: rr → 5 ms cadence | all three |
| `direct_tcp_front/cadence` | 3 | `stage`: the client-side TCP front the access server interposes | all three |
| `direct_relay/cadence` | 2 | `stage`: the server-side byte relay, no protocol | clean25, jitter25 |
| `direct_front_relay/cadence` | 3 | **composite(`stage`)**: front + relay stacked at once | all three |
| `direct_front_relay_tout`, `direct_front_relay_timed` (cadence) | 4 | `relay-impl`: harness copy → `TimeoutStreamShared` → plus the limiter | clean25, jitter25 |
| `cadence_steady` pair | 4 | `window`: opens cold → after one warm round trip | clean25, jitter25 |
| `direct_proto` (`rr`, `cadence`) | 6 | `layer`: chain-minus-ingress, entered by the protocol client | all three |
| `flows4` pair | 2 | `flows`: 1 → 4 concurrent access flows | clean25 |
| `ingress1` pair | 6 | `state`: an established flow's running window → the same window with a **fresh ingress** opened halfway through it (one dimension from `rr`; the ingress runs in its own task, so the established flow's depth-1 cadence continues across it) | all three |
| `bulk` pair on `clean25_shaped` | 2 | **composite(`shape`,`rate`)**: bulk upload + 8 Mbps shaper | clean25_shaped |
| pool set (`proxy_chain_nopool`, `_pool_ready`, `_pool`) × 3 replications | 27 | `mitigation`: no pool → pooled; then `settle`: 0 s → 3 s | all three |
| (total) | **71** | | |

**Where the attribution costs something, and what it costs.** The ladder is
one dimension per step except in three places, all of them named in the prose
above and none of them a defect of the arms:

- `direct_front_relay` varies two stages at once by construction (it is the
  "both stages, no proxy protocol" control); its one-dimension relatives are
  `direct_front_relay_tout` and `direct_front_relay_timed`, so what it
  attributes is the relay *implementation*, not the two stages separately. The
  two stages separately are `direct_tcp_front` and `direct_relay`, which vary
  one each from `direct_transport`.
- The bulk pair varies shape **and** the shaper's rate against the cadence arm,
  and no arm in the set varies either alone (an unshaped bulk arm, or a shaped
  interactive arm), so the rate axis is unattributable here and the prose
  quotes the pair as a 0.28–0.99× range instead. This is the one arm group in
  the scenario with no one-dimension relative at all.
- `proxy_chain_nopool` re-measures `proxy_chain/rr` — the same configuration,
  on its own fresh process — so the pool step is read against a second
  realization of the reference rather than against the reference itself. That
  is deliberate (all three pool arms must share one clock and one host
  condition) and it is the only re-measurement in the set.

`direct_proto` is a single declared dimension (`layer`) even though it differs
from `direct_transport` in two implementation stages (the ingress stage and the
protocol preamble), because the arm pairs them by construction and its cells
claim one layer contrast; a reader who needs the two separated has
`direct_front_relay`'s relation instead.

### Cost, measured rather than cited

Neither row's cost is recorded in any document, and the shared checker refuses
a guessed number, so both were measured on this checkout's dependencies
(published tags: `rtp v0.0.97`, `rtp_mux v0.0.24`), on a warm release build, with
`/usr/bin/time -p` around a single-test invocation and libtest's own
`finished in` line as the per-test number (`proxy`'s toolchain is **stable**, so
libtest's `-Z unstable-options --report-time` stamp is unavailable and the
whole-binary total is the test's own time because the invocation selects one
test):

| row | command | measured |
| --- | --- | --- |
| `monitor::the_monitor_router_serves_health_metrics_and_both_session_tables` | `cargo test --release -p server --test monitor` | 0.20 s (`finished in 0.20s`; `/usr/bin/time` real 0.35 s) |
| `proxy_path_perf::proxy_path_matched_rtt_delta` | `cargo test --release -p server --test proxy_path_perf -- --ignored --nocapture` | 429.9 s (`finished in 429.86s`; two earlier runs at 427.65 s and 427.79 s, all exit 0) |

The diagnosis was measured on a host whose 1-minute load average was 5.7–7.9 at
start and 1.9–5.8 at finish (three runs on this revision:
`finished in 427.65s`, `427.79s` and `429.86s`, all exit 0, all recording the 71
arms); the earlier full run the
`Cost.` paragraph above cites as 414 s was on a host also running three
concurrent agent builds and recorded 65 arms — the same shape less the
mid-window-ingress pair. The same scenario measured 403.6 s on the host whose
1-minute load average was 11.6 at start, and 143.6–172.9 s on a quieter host at
the pre-pool revision. The spread is host load and the added arm group, not a
change in the existing arms, so the `full` budget **stays 480 s** rather than
moving to meet the new cost: it was derived as the previous revision's measured
403.6 s + 72.6 s (18 %), rounded up to a whole ten seconds, and the runs on
this revision sit inside it at 89–90 %. That budget covers the declared rows
only; the ruling figure is printed by the checker itself in its `gate-budgets:`
summary line.

```gate-coverage-gaps
arm-row@granularity=test-not-arm = a `gate-perf-design` row is a compiled test (`<target>::<test>`), and all 71 arms of the diagnosis are internal to one `#[ignore]`d test function, so no arm can be a row. The repair is one of two changes this declaration may not make: split the scenario into one test per arm (a change to the perf scenario itself), or extend the shared grammar with an arm-level row identity (tooling this crate does not own). What the arms do cover is recorded instead as the inventory table above and the lines below.
attribution@baseline-family=proxy-path = the diagnosis is declared as a `composite(hop,impairment,metric,scale,shape)` against the only row in the same package it can stand against, the monitor-route instrument test, so the declaration attributes nothing about the diagnosis: no sibling arm one declared dimension away exists in this package, and the arm-level structure that *is* one dimension per step (the `direct_tcp_front`/`direct_relay`/`direct_front_relay_tout` ladder, the `rr`→`cadence` and clean→jitter→field regime steps, the pool and settle steps) is not expressible as rows for the reason on the `arm-row` line. A second opt-in scenario in this package one dimension from the diagnosis would close the attribution half; a grammar change would close both.
proxy-path@impairment=GE-burst = the tri-mandate `hostile` arm's Gilbert-Elliot model is measured at the `rtp_mux` layer; this scenario's job is the level delta, which the iid-loss and lossless arms bracket, so no burst arm is claimed here.
proxy-path@topology=cross-host = every arm is loopback, so host-local CPU and loopback TCP are inside the measurement; a cross-host path would need a second host, which a single-process harness cannot supply.
proxy-path@layer=rtp-session-handshake = the `rtp` session handshake and the mux lane pairing are reported whole (`mux_dial_ms`), not split; separating them needs an arm against `rtp`'s own public session API, in a crate this workspace does not own.
proxy-path@metric=residual-retransmission-accounting = the per-segment wire multiple is reported (`wire_interactive_c2s_bytes / offered_bytes`); its decomposition into retransmissions and FEC parity is not, and belongs to the transport layer that owns those counters.
proxy-path@scale=pool-queue-depth-above-16 = every pool arm dials one flow, so what a burst of more than the pool's 16-entry queue depth pays, and whether the queue drains in time for a 17th, is outside the scenario.
proxy-path@state=config-reload-and-suspend = the pool's lifetime across a config reload or a system resume is not measured: the reload path replaces the pool wholesale and no arm reloads, and a real suspend cannot be produced in a test process (see `basics` above).
proxy-path@state=pool-warm-versus-usable = the readiness barrier observes the pool's exported gauge, which is *established and unpulled* — necessary but not sufficient for usability — and the 3 s settle the settled arm takes is a constant chosen from a probe's settle curve, not a measurement of what makes a fresh session unusable. The instrument shows the effect, not its cause; the candidates (the session's own path exploration settling, its send-window ramp, the second lane's lazy birth) remain candidates.
proxy-path@arm=relay-stack-at-owd100 = `direct_front_relay_tout` and `direct_front_relay_timed` are not run at 100 ms OWD: they exist to separate the relay implementation from the delta the 25 ms-OWD cadence carries, and the 100 ms-OWD direct arm is itself a harness queueing artifact, so a further control there would not attribute.
proxy-path@arm=protocol-only-cadence-at-owd100 = the protocol-only cadence arm at 100 ms OWD has the same queueing shape for the same reason: it is quoted in the prose, not attributed.
proxy-path@state=ingress-to-a-different-upstream-key = `ingress1`'s ingress reuses the one hop address's live session, so a fresh ingress that resolves to a *different* upstream key — which has no live session for that address and would birth one — is not covered, and neither is a birth forced by a session that died under the established flow. The rig dials a single upstream address, so the cell needs a second hop key.
proxy-path@state=ingress-under-a-deeper-window = `ingress1`'s established flow is depth 1 (the `rr` baseline), so a disturbance shorter than one request/response cadence — which a deeper in-flight window would expose — is not measured.
proxy-path@metric=ingress-wire-denominator = `ingress1`'s per-arm wire multiple is not comparable to the `rr` arm's: the ingress's own establishment bytes are in the numerator while its single message is not in the offered-byte denominator (measured 11.6–27.5 against `rr`'s 9.4–16.9).
framework@package=tests = the workspace's other perf scenario, `tests::perf_bulk_rtp_mux` (a `--lib` unit test of the package `tests` that pushes 32 MiB through a real chain and asserts byte-exact delivery), cannot be declared in this block: the checker takes one package and one scenario directory per invocation, and its `gate-manifest` block must equal the ignored set of the directory it is pointed at, so a block carrying both packages' rows fails in both invocations. The repair is a second declaration file for the `tests` package (or a gate that spans the workspace), neither of which this change may add; the scenario stays recorded in `ignored-manifest`, checked by `tools/check-ignored.py`.
framework@taxonomy=perf = the shared checker's `perf` tier means report-only and this workspace's `ignored-manifest` uses `perf` for an asserting opt-in benchmark, so the same test carries two labels that read as a contradiction until the difference is stated (see "Two vocabularies share the word `perf`"). The repair is a rename in one vocabulary, or a shared tier whose name does not collide; until then the two blocks must be read together.
framework@family=two-row-minimum = a family needs a reference row plus a row stated against it, and this package owns one opt-in scenario, so the reference row is a functional monitor-route test rather than a sibling measurement. The repair is a sibling arm one dimension from the diagnosis in the same package, or shared-tooling support for a single-row family.
```

## The env-scaled opt-in surface

Six names in this crate's scenario sources are read from the process
environment rather than fixed by the `#[ignore]` set, so no `gate-manifest`
tier, no `gate-perf-design` row and no `ignored-manifest` line can see them.
They are the scale of the **lifecycle soak**, the fault and role controls of
the **deployed-path diagnosis** and the **config-watcher teardown
regression**, and the **diagnosis's evidence sink** — the instruments of the
deployed shape, whose numbers an operator's deployment decision rested on.
They are declared in the `gate-env-tier` block below, which is what makes each
of them visible to the checker: a name this crate's sources read and no
declared surface names is an error, and a declared name the sources never read
is a stale declaration.

All three rows are **scriptless** (`-`). The checker's `_crate_scripts` finds
this crate's own scripts (`tools/check-ignored.py`, `tools/check-clock-seam.py`;
the local `local/` helpers are untracked and not in the checkout), and none of
them names any of the six — these surfaces are set by whoever invokes the test,
not by a script of this crate, so the runner field can only record `-`.

### The lifecycle soak's scale: `PROXY_SOAK_INSTANCES`, `PROXY_SOAK_CYCLES`, `PROXY_SOAK_BURST`

`server/tests/lifecycle_soak.rs` drives one real `proxy` process per instance
through repeated reload cycles and asserts, every cycle, the lifecycle facts a
single scripted sequence can miss: a committed generation's probe hop is
dialed, a new listener is bound, a live listener adopts a new handler without
moving its port, a config that deserializes but cannot resolve installs
nothing, sessions in flight across a reload keep the destination they were
opened against, and a retired listener's socket closes. It closes with an
accounting check — the session table must settle to exactly the sessions still
open — and every relayed token is checked byte-exact against its echo. All
three variables are read in `Knobs::from_env` (`:144`), through a local `knob`
helper that hands its name to `std::env::var`:

- `PROXY_SOAK_CYCLES` (default 2, `:154`) is the **cost key**: the cycle count
each instance runs. The cycle is the trial unit — each is a full six-phase
reload protocol on a fresh generation — and the run's detection limit is the
rule-of-three bound `3/cycles` per cycle, which the test's own summary prints.
- `PROXY_SOAK_INSTANCES` (default 4, `:153`) is the **concurrency**: that many
real `proxy` processes are driven in parallel, so it multiplies the cycle
count without multiplying the wall clock. It is the surface's second cost key.
- `PROXY_SOAK_BURST` (default 6, `:155`) is a **volume knob**: the burst of
concurrent sessions each of the spawn, replace and refused-preparation phases
opens, and, halved and floored at 2, the spanning set
(`spanning()`, `:160`). A larger burst relays more sessions per cycle, not a
longer cycle, so it sizes the run's volume and not its duration — recorded in
the load as a shape value, like `MUX_FAIR_STREAMS`, and not a factor of the
total.

The load records the **default shape**, which is the shape an ordinary
`cargo test -p server` pays and the one the test's own summary prints. Its
`total=PROXY_SOAK_INSTANCES*PROXY_SOAK_CYCLES` is **derived** — arithmetic over
the surface's own two cost keys, and over no measured quantity — and its `wall`
is measured: one `--test-threads=1 --nocapture` run of the target at the
default shape reported `instances=4 cycles/instance=2 burst=6 spanning=3 =>
8 cycles, 48 reloads, 156 sessions in 17.585580958s` and libtest's own
`finished in 17.59s` (real 17.73 s), exit 0, four `ok` instance lines. The
row's `bound=3.75e-1/cycle` is the rule of three at 8 cycles (3/8), the value
that same summary line states.

A deepened run of the same target shows the arithmetic holds and the bound
tightens: `PROXY_SOAK_INSTANCES=4 PROXY_SOAK_CYCLES=10 PROXY_SOAK_BURST=6`
reported `40 cycles, 208 reloads, 764 sessions in 58.620149875s`, exit 0, four
`ok` instance lines, with the rule-of-three bound `0.0750` per cycle — the same
test at four times the cycles on the same shape. Raising the variables is the
whole mechanism; nothing in the sources is retuned to deepen the soak.

### The red-proof controls: `PROXY_PATH_PERF_FAULT` and `PROXY_CONFIG_WATCH_TEARDOWN_CHILD`

Two names select which failure a test demonstrates rather than measuring
anything. Both are **unset in every real run**.

- `PROXY_PATH_PERF_FAULT` (`server/tests/proxy_path_perf.rs:2139`) selects one
of eight perturbations of the deployed-path diagnosis's own input, each of
which must fail the guard its healthy path shares: `zero_samples` empties an
arm's samples, `unanswered` drops responses, `warm_unanswered` leaves the
steady arm's pre-window round trip unanswered, `undialed` discards an arm's
dial record after it ran, and `pool_unwarmed` runs the pooled arm against a
config with no pool so its readiness barrier must fail. The scenario's own
module doc at the top of the scenario (`:143-155`) names each injection, and
the section above records
each one's failing message. It perturbs an input, so a load over it would be
invented arithmetic.
- `PROXY_CONFIG_WATCH_TEARDOWN_CHILD`
(`server/tests/config_watch_teardown.rs:22`, read at `:29`) selects the
**re-executed child role** of the config-watcher teardown regression. The test
re-execs itself with the name set and runs the teardown body in the child, so
the `file_watcher_tokio` teardown abort it guards against surfaces as a
non-zero child exit instead of killing the harness — it is the mechanism that
makes the regression *fail-able*, not an input the product is given. Like the
injections it sizes nothing.

These two share **one load-free row**, the way `rtp_mux`'s
`vacuity-fault-selectors` row carries its four injections: they are the same
kind of thing — an input or a role selected only for a red proof — and the
row's cells name each one's target. Neither names a count, so the grammar has
no honest `total` for them and the load is refused rather than invented.

### The diagnosis's evidence sink: `PROXY_PATH_PERF_OUT`

`PROXY_PATH_PERF_OUT` (`server/tests/proxy_path_perf.rs:2742`, in `out_path()`)
names the file the diagnosis writes its `report.json` to, overriding the
default `$CARGO_TARGET_DIR/proxy_path_perf/report.json`. It is a **diagnostic
output path**: it decides where an arm's evidence lands, and the arm counts
quoted above are read from the artifact it writes. It sizes nothing — no
window, count or cadence depends on it — so its load is refused for the same
reason as the injections', and it carries a row of its own because a sink is
not a fault: a reader asking where a run's evidence went must find that here,
not folded into a red-proof row.

```gate-env-tier
lifecycle-soak-scale = PROXY_SOAK_INSTANCES,PROXY_SOAK_CYCLES,PROXY_SOAK_BURST | - | the lifecycle soak's own scale: PROXY_SOAK_CYCLES is the per-instance cycle count, the trial unit whose rule-of-three detection limit the run's own summary prints, PROXY_SOAK_INSTANCES is the number of real proxy processes driven in parallel, and PROXY_SOAK_BURST is the concurrent sessions each spawn, replace and refused-preparation burst opens plus, halved and floored at 2, the spanning set; the soak asserts per cycle that a committed generation's probe hop is dialed, a new listener binds, a live listener adopts a new handler without moving its port, an unresolvable config installs nothing, sessions in flight keep their destination across a reload, a retired listener's socket closes, every relayed token is echoed byte-exact, and the session table settles to exactly the sessions still open | proxy-lifecycle@phases=probe-spawn-replace-refused-retire+metric=reload-effect, session-accounting@metric=table-settles-to-open-set, relay-integrity@metric=token-echo-byte-exact, live-session@metric=route-stable-across-reload, proxy-lifecycle-rate@metric=rule-of-three+unit=cycle | PROXY_SOAK_INSTANCES=4,PROXY_SOAK_CYCLES=2,PROXY_SOAK_BURST=6,total=PROXY_SOAK_INSTANCES*PROXY_SOAK_CYCLES,wall=17.59s,bound=3.75e-1/cycle
red-proof-controls = PROXY_PATH_PERF_FAULT,PROXY_CONFIG_WATCH_TEARDOWN_CHILD | - | the red-proof selector controls, not measurements: PROXY_PATH_PERF_FAULT selects one of eight perturbations of the deployed-path diagnosis's own input (an emptied arm, a dropped response, an unanswered warm-up round, a discarded dial record, the pooled arm run against a pool-less config, the mid-window ingress suppressed, the ingress's round trip left incomplete without being booked unanswered, or the ingress recorded at index 0), each of which must fail the guard its healthy path shares, and PROXY_CONFIG_WATCH_TEARDOWN_CHILD selects the re-executed child role in which the config-watcher teardown body runs so an abort surfaces as a non-zero child exit; both are unset in every real run, neither sizes anything, and no arithmetic derives from them, so their load is refused rather than invented | path-perf-vacuity@fault=PROXY_PATH_PERF_FAULT+targets=zero-samples-unanswered-warm-unanswered-undialed-pool-unwarmed-ingress-missing-ingress-unanswered-ingress-at-edge, config-watch-vacuity@fault=PROXY_CONFIG_WATCH_TEARDOWN_CHILD+targets=file-watcher-teardown-abort
path-perf-evidence-sink = PROXY_PATH_PERF_OUT | - | the deployed-path diagnosis's evidence sink: names the file the scenario writes its per-arm report.json to, overriding the default under CARGO_TARGET_DIR, and decides where a run's evidence lands rather than measuring anything; it sizes no window, count or cadence, so its load is refused rather than invented | path-perf-evidence@artifact=report-json+sink=PROXY_PATH_PERF_OUT
```

### The ingress deadline guard, and what it cannot catch

`common::birth_path_deadlines` (unit tests in `common/src/lib.rs`) pins the two
proxy-side deadlines a fresh ingress can reach against the operator's field
numbers: the path measures a 190 ms floor with maxima of 1063 ms and 3205 ms,
and a deadline that expires inside that range fails a live-but-slow ingress —
worse than the spike, because the reconnect it forces pays the cold
establishment above.

| test | deadline | value | fires on |
| --- | --- | --- | --- |
| `stream_io_timeout_outlasts_the_fields_worst_round_trip` | `common::STREAM_IO_TIMEOUT` | 60 s | idle read/write, header read, upstream connect |
| `validator_time_frame_outlasts_the_fields_worst_round_trip` | `common::anti_replay::VALIDATOR_TIME_FRAME` | 5 s | a relay header older than the window (or further in the future) |

**Tier and cost.** `default`, measured `0.00 s` for both tests on a warm
release build (`cargo test --release -p common birth_path_deadlines`) — the
pair is arithmetic over two constants, not a measurement, so it adds no arm and
no window.

**Coverage cell.** `proxy-ingress@metric=deadline-vs-field-spike+timers=stream-io-and-header-age`
— one dimension (which deadline constant) varied from the field's worst
recorded round trip as the stated baseline, which both must exceed.

**Vacuity.** Lowering `STREAM_IO_TIMEOUT` to 2 s reddens the first test and
leaves the second green; lowering `VALIDATOR_TIME_FRAME` to 3 s reddens the
second and leaves the first green — and each reddened run names its own
constant and the 3.205 s bound in its panic message.

**What it cannot catch.** It is a tripwire on two constants, not a measurement:
it cannot see a call site that passes a literal shorter than the constant, and
it does not cover the birth's own timers. Those live in `rtp_mux`
(`BIRTH_LIVENESS_DEADLINE`, 4 s plus a 250 ms grace that bounds the whole
birth's liveness race) and `rtp` (`OPENING_LEG_TIMEOUT`, 4 s per handshake
leg), and are guarded by those crates' own tests. Neither covers the prober's
`RTT_TIMEOUT` (5 s) or the degradation recycle, and neither needs to: a probe
timeout only lowers a score and slows the cadence, and a recycle needs five
consecutive probes at 3x the best `srtt` behind a 600 s pacer, so neither
fires on the field's transient spike.

## The route-selector dead-chain exclusion

A chain whose probe fails `DEAD_CONSECUTIVE_FAILURES` (5, the existing
prober constant that also selects the dead probe cadence) times in a row is
now `RttSlot::Unreachable` in production, not only in test builds.
`probe_task` records each outcome in `RttStats`: failures increment the
consecutive-failure streak, a successful sample clears it, and
`GaugedRouteChain::rtt_slot` reports `Unreachable` at the threshold. The
eligibility gate already drops `Unreachable` chains and `chain_score` gives
them zero; the selector now also invalidates its cached score snapshot when
any chain's reachability changes, and its zero-total-score fallback prefers
reachable chains over unreachable ones (falling back to the old uniform
choice only when every candidate is unreachable, so no-selector panic and the
existing all-dead test are preserved).

The default-tier assertions are:

- `common::route::rtt_stats::tests::consecutive_probe_failures_mark_unreachable_and_success_clears_it`
  — pins the threshold boundary and the success reset.
- `common::route::prober::tests::consecutive_failed_probes_mark_unreachable_and_a_success_clears_it`
  — drives the real `probe_task` through the threshold and a recovery.
- `common::route::route_selector::tests::a_chain_with_dead_probe_failures_is_excluded_by_the_gate`
  — a dead chain loses to a healthy slower one even with stale fast gauges.
- `common::route::route_selector::tests::zero_sum_fallback_avoids_unreachable_chains_when_a_reachable_one_exists`
  — the zero-sum fallback does not reinstate an unreachable chain.
- `common::route::route_selector::tests::cached_scores_refresh_when_a_chain_becomes_unreachable`
  — cached scores are refreshed as soon as a chain turns unreachable, rather
  than waiting out the 30 s score TTL.

No threshold, arm, window or tier of the tri-mandate battery is changed; this
is proxy-side route selection only, and the existing `rtt_stats` boundary tests
remain unchanged.

## Protocol-owned configuration blocks

Configuration is split by protocol, clean-break: the protocol block key is the
sole protocol selector and the block owns its complete endpoint, keys, and
options. Unrelated protocols reject foreign keys at deserialization.

- `ConnectorConfig` keeps only shared `bind`; no protocol-specific connector
  settings exist. Every connector receives only `ConnectorBindReader`.
- A hop in `[stream.upstream]` / `[udp.upstream]` is one block keyed by the
  protocol (`udp`, `tcp`, `tcp_mux`, `kcp`, `mptcp`, `rtp`, `rtp_mux`,
  `revtun_tcp`, `revtun_rtp`). The block owns `address` in protocol-local
  form with no scheme, plus `header_key`/`payload_key` and protocol options.
  Only `rtp` and `rtp_mux` carry `zero_nonce_prefix`, and only `rtp_mux`
  carries explicit `ports = { interactive, bulk }`. Top-level `address` and
  scheme-prefixed block-local addresses are deserialization errors.
- Every stream/UDP proxy listener config owns a protocol block holding its
  listen field and protocol options: `listen_addr` for connection-oriented and
  UDP protocols, host-only `listen_host` plus `ports` for `rtp_mux`. Shared
  `allow_loopback` and `speed_limit` stay on the listener. Reverse-tunnel
  responder/initiator blocks own `listen_addr`/`responder_addr` respectively,
  with no scheme and with `rtp_mux` using host-only addresses plus explicit
  `ports`.

The default-tier tests pinning this are in `protocol::route`,
`stream_proto::streams::{rtp,rtp_mux,tcp,tcp_mux,kcp,mptcp}`,
`udp_proto::{mod,proxy_server}`, `reverse_tunnel::tests`,
`server::tests` (`checked_in_example_config_parses_with_protocol_blocks` and
`old_top_level_endpoint_addresses_are_rejected_by_server_config`), and
`protocol/tests/loader_kinds_commit_scope`. No tri-mandate bound is touched.

## Locality cleanup: mux boundary and module-owned composition

The shared mux layer is transport-agnostic and lives in the neutral `mux_contract` module: it has
no concrete `rtp_mux` dependency (the `rtp_mux::SocketAddrPair` conversion
lives in `streams::rtp_mux::server`), and `MuxProxyHandler`/
`MuxProxyConnHandler` carry a non-optional `MuxUdpFlowHandler` — dispatch has
no missing-handler branch. Proxy and access listener composition uses
module-owned `ProxyServerConfigKind`/`AccessServerConfigKind` registration
rows: protocol configs own listen schemas, validation and builders, while the
central modules only compose loaders. The dead
`access_server.udp.route_table` schema surface was removed and is rejected by
the UDP access config; `HopConfigBuildError::MisplacedOption` was removed and
`rtp_mux::hop_config` returns `RtpMuxHopBuildError`. Generic UDP datagram
transport/runtime primitives in `common` are intentionally accepted as the
shared datagram contract (lossy, truncatable, limited-size packets, analogous
to raw IP), not a protocol-specific locality violation.

Default-tier tests pinning this include
`protocol::udp_proto::access_server::tests::udp_access_schema_rejects_route_table_and_accepts_conn_selector`,
`protocol::access_server::tests::a_conn_selector_key_may_not_shadow_the_direct_or_block_actions`,
the mux stream/UDP dispatch tests in `protocol` and `tests` (including
`tests::udp` and `tests::stream`), and the proxy/access loader-kind commit
tests. No tri-mandate bound is touched.

## Process CC hub ownership

The process-scoped rtp congestion-signalling hub is owned and constructed by
the rtp_mux module (`protocol/src/stream_proto/streams/rtp_mux.rs::process_cc_hub`).
Every rtp_mux proxy server, connector, and reverse-tunnel path uses the same
process-scoped hub; generic server/protocol composition (`ProxyServerConfigKind`,
`StreamConnectorBuilder`, `build_concrete_stream_connector_table`,
`ServeContext`, `prepare_reload`) carries no `Option<rtp::cc::CcSignalHub>` and
no protocol-specific CC parameter. Only the adapter boundary to the upstream
`rtp_mux` crate converts the shared hub to that crate's optional field.

Default-tier tests pinning this include
`protocol::stream_proto::streams::rtp_mux::hop_tests::proxy_server_builder_carries_the_process_cc_hub`
and
`protocol::stream_proto::streams::rtp_mux::reverse_tunnel::tests::reverse_tunnel_rtp_mux_paths_use_the_process_cc_hub`.
No tri-mandate bound is touched.

Verification (v0.0.110): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 94 lib + integration suites passed; server 31 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed. Logs are under `perf/isp-udp-cap/battery/proxy-*-v0.0.110*.log`.
Pre-existing must-run battery reds (`cc_link_ab`,
`ibfq_nic_ab_against_the_untouched_dual_lane`, `M4-tcp_interactive_tail`,
SER headless browser) remain disclosed and are not claimed as passes.

## Reverse-tunnel identity and explicit stream connector capability

The generic reverse-tunnel transport traits expose no rtp_mux port hooks:
`ReverseTunnelResponderTransport::responder_identity` is supplied by each
transport module and generic `reverse_tunnel::loading` uses that identity
directly instead of appending a bulk-port suffix. rtp_mux identity is its
own route display (`rtpmux://host:interactive/bulk`) with each port present
exactly once, and different port pairs remain distinct. The generic stream
connector registry uses the explicit `StreamProtocolConnector` enum
(`StreamOnly` / `StreamAndUdpMux`) instead of an `Option<UdpMuxDialer>`
capability; `connect.rs` matches the enum and has no `if let Some(dialer)`
selector.

Default-tier tests pinning this include
`protocol::stream_proto::streams::rtp_mux::reverse_tunnel::tests::reverse_tunnel_rtp_mux_responder_identity_has_each_port_once`,
`protocol::reverse_tunnel::tests::reverse_tunnel_ports_are_explicit_and_host_only`,
and
`protocol::stream_proto::protos::tests::stream_protocol_rows_declare_their_udp_mux_capability_explicitly`.
No tri-mandate bound is touched.

Verification (v0.0.111): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 96 lib + integration suites passed; server 31 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed. Logs are under `perf/isp-udp-cap/battery/proxy-*-v0.0.111*.log`.
Pre-existing must-run battery reds remain disclosed and are not claimed as passes.

## Cross-protocol UDP seams and datagram access ownership

The UDP protocol module owns the shared seams mux protocols and SOCKS5 consume:
`udp_proto::assemble_mux_proxy_handler` assembles the `MuxProxyHandler` for
`tcp_mux`/`rtp_mux` (their build errors carry a string, not `MuxUdpBuildError`),
and `udp_proto::access_server::access_upstream` builds the routed upstream for
SOCKS5 UDP and UDP access. The `[access_server.udp]` section config, tracer,
selector resolution, and UDP registries are prepared by
`udp_proto::access_server::UdpDatagramModule`; generic `access_server` only
composes it through the `AccessDatagramModule`/
`AccessDatagramContext` contract and carries no `AccessServerUdp` field,
`udp_conn_selector`, `udp_registries`, or `UdpTracer` construction.
Registration tables (`PROTOCOL_SPECS`, `STREAM_PROTOS`, `TRANSPORT_SPECS`,
server-kind rows) remain intentional single-point composition, not behavior
switches.

Default-tier tests pinning this include
`protocol::access_server::tests::udp_access_section_keeps_its_config_key_and_rejects_route_table`,
`protocol::udp_proto::access_server::tests::udp_access_schema_rejects_route_table_and_accepts_conn_selector`,
and
`protocol::udp_proto::access_server::tests::a_routed_access_packet_carries_the_configured_destination_as_its_upstream`.
No tri-mandate bound is touched.

Verification (v0.0.112): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 97 lib + integration suites passed; server 31 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed; ax gate 0 findings. Logs are under
`perf/isp-udp-cap/battery/proxy-*-v0.0.112*.log`. Pre-existing must-run
battery reds remain disclosed and are not claimed as passes.

## Neutral shared mux contract, split reverse-tunnel TCP adapter, and datagram access parameter

The shared mux contract lives in the neutral `protocol::mux_contract` module
(`protocol/src/mux_contract.rs`) outside the concrete stream-protocol tree;
`reverse_tunnel` and the TCP reverse-tunnel adapter import it instead of
`stream_proto::streams::mux`. The reverse-tunnel TCP adapter lives in
`protocol::reverse_tunnel::tcp`; `protocol::transport::tcp` owns only the
shared raw-TCP listener, stream wrapper, `TCP_PROTOCOL` constant, and route
constructor (no reverse-tunnel imports). Generic `access_server::prepare`
and server reload name the datagram connection map `datagram_conn`; the UDP
section config, tracer, selector and registries remain in `udp_proto`.

Default-tier tests pinning this include the moved mux contract tests,
`server::tests::the_access_server_udp_section_keeps_its_schema_key`, and
the reverse-tunnel TCP/RTP adapter tests. No tri-mandate bound is touched.

Verification (v0.0.113): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 97 lib + integration suites passed; server 32 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed; ax gate 0 findings. Logs under
`perf/isp-udp-cap/battery/proxy-*-v0.0.113*.log`. Pre-existing must-run
battery reds remain disclosed and are not claimed as passes.

## Neutral stream connector capability and stream access row

`StreamProtocolConnector` moved from `stream_proto::protos` into the neutral
`protocol::mux_contract`; `mux_contract.rs` has no `stream_proto` reference.
`stream_proto::protos`, `connect.rs`, `spawn_mux_connector`, and every
`STREAM_SPEC` builder use the neutral enum. The `[access_server.stream]`
section config (`StreamAccessSection`), stream tracer, selector/table
preparation, and stream registries live in
`protocol::stream_access::StreamAccessModule`; generic `access_server`
composes the stream and datagram sections through rows, with no
`AccessServerStream`, `stream_conn_selector`, `stream_route_tables`, or
`stream_registries` fields in `access_server.rs`. The `[access_server.stream]`
schema, merge and reload behavior are unchanged.

Default-tier tests pinning this include the moved mux contract tests,
`access_server::tests::stream_access_section_keeps_its_config_key`, and
`server::tests::the_access_server_udp_section_keeps_its_schema_key`.
No tri-mandate bound is touched.

Verification (v0.0.114): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 98 lib + integration suites passed; server 32 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed; ax gate 0 findings. Logs under
`perf/isp-udp-cap/battery/proxy-*-v0.0.114*.log`. Pre-existing must-run
battery reds remain disclosed and are not claimed as passes.

## Mux/SOCKS5 UDP composition seams

`tcp_mux`/`rtp_mux` no longer reference `crate::udp_proto`; they call
`protocol::mux_udp::assemble_mux_proxy_handler`, a composition row over the
`mux_contract::MuxUdpProxyAssembler` trait implemented once by
`udp_proto::UdpMuxProxyAssembler`. SOCKS5 UDP no longer references
`crate::udp_proto`; its routed upstream constructor comes from
`AccessDatagramContext::upstream_route`, implemented by the UDP datagram
module. A mechanical test in `protocol/src/mux_contract.rs`
(`mux_contract_does_not_reference_stream_proto`) also pins that the neutral
mux contract contains no `stream_proto` reference in production code.

Verification (v0.0.115): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 99 lib + integration suites passed; server 32 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed; ax gate 0 findings. Logs under
`perf/isp-udp-cap/battery/proxy-*-v0.0.115*.log`. Pre-existing must-run
battery reds remain disclosed and are not claimed as passes.

## Strong-type hardening

Top-level server config sections are typed owners (`sections::StreamSection`,
`sections::DatagramSection`) composed by `server_config_sections!`; schema
`[stream.upstream]`, `[stream.pool]`, `[udp.upstream]` is unchanged and
`ServerConfig::section::<S>()` / `Runtime::section::<S>()` give typed section
access. `ServeContext.monitor` is `MonitorState::{Disabled,
Enabled(SessionTables)}` (no half-configured pair of `Option`s).
`RouteSelectorBuilder` uses `ProbeRttSetting` and constructs
`ProbeMode::{Disabled, Probed(tracer)}`; `GaugedRouteChain::new` and
`RouteSelector::new` take `ProbeMode` with no `Option` tracer branch.
`ReplaceConnHandlerTx/Rx` use a typed `HandlerSlot` and
`HandlerChannelClosed` error (no `Ok(None)` sentinel/`Err(())`).
`MuxUdpProxyAssembler` returns typed `MuxUdpAssemblyError` (carried as a typed
variant by each mux protocol's build error, not re-erased to String) and seam
traits are sealed through the crate-private `sealed::Sealed` module; responder
loader keys are typed `ResponderLoaderKind`.

Default-tier tests pinning this include
`server::tests::typed_top_level_sections_expose_their_own_upstreams`,
the moved mux contract boundary test, and existing schema/reload/route/channel
tests. No tri-mandate bound is touched.

Verification (v0.0.116): fmt passed; clippy exited 0; common 250 passed/1
ignored; protocol 99 lib + integration suites passed; server 33 lib +
integration suites passed; tests 43 passed/1 ignored; check-ignored and
check-clock-seam passed; ax gate 0 findings. Logs under
`perf/isp-udp-cap/battery/proxy-*-v0.0.116*.log`. Pre-existing must-run
battery reds remain disclosed and are not claimed as passes.

Verification (v0.0.117 audit rework): crate-private seal and typed mux build
error; fmt passed; clippy exited 0; common 250 passed/1 ignored; protocol 99
lib + integration suites passed; server 33 lib + integration suites passed;
tests 43 passed/1 ignored; check-ignored/check-clock-seam passed; ax gate 0
findings. Logs under `battery/proxy-*-v0.0.117*.log`.

## Explicit rtp_mux ports and protocol-local hop behavior

`rtp_mux` no longer allocates an adjacent interactive/bulk pair by default and
no longer accepts ports inside its address. Every rtp_mux hop, listener, and
reverse-tunnel endpoint uses a host-only block-local address and an explicit
`ports = { interactive, bulk }` block; both ports are non-zero and differ.
The two ports are part of the route identity: `RouteAddr` carries
protocol-owned opaque `RouteAddrParams`/display (`rtpmux://host:interactive/bulk`),
and the rtp_mux codec encodes both ports (plus `zero_nonce_prefix`) there, so
two host-only configurations with different port pairs are distinct pool
keys, listener identities, and reverse-tunnel responder keys.

The protocol boundary is local: `common` owns only the opaque `RouteAddr`
identity, `RouteAddrParams`, `StreamObfuscation` (key + opaque params), the
`RouteHop` trait, and generic routing/pool plumbing. Each protocol module owns
its hop parser (`HopProtocolSpec`), address display, dial-parameter codec, and
stream obfuscation construction; `protocol::route` is only the generic
container and spec table. `HopConfig` deserialization flattens one protocol
block and dispatches by block name to the owning module, and `HopConfig`
carries only generic fields (`address`, `auth`, `stream_obfuscation`); there
is no central protocol enum and no protocol-specific error variant. No
protocol-specific parsing, parameter, or error logic lives in `common` or in
a central match.

Default-tier tests pinning this:

- `stream_proto::streams::rtp_mux::hop_tests::rtp_mux_hop_owns_its_ports_and_other_protocols_reject_them`
- `stream_proto::streams::rtp_mux::hop_tests::rtp_mux_hop_rejects_old_and_malformed_port_forms`
- `stream_proto::streams::rtp_mux::hop_tests::zero_nonce_prefix_is_opt_in_and_carried_in_the_route_params`
- `stream_proto::streams::rtp_mux::hop_tests::host_only_forms_with_different_port_pairs_are_distinct_route_keys`
- `stream_proto::streams::rtp::hop_tests::zero_nonce_prefix_is_opt_in_and_carried_in_the_route_params`
- `reverse_tunnel::hop_tests::reverse_tunnel_hops_keep_their_virtual_name`
- `route::tests::old_top_level_addresses_and_bad_block_shapes_are_rejected`
- `route::tests::hop_block_owns_its_address_and_keys`
- `tests::stream::tests::rtp_mux_listener_and_hop_use_their_own_non_adjacent_bulk_port`
- `reverse_tunnel::tests::reverse_tunnel_ports_are_explicit_and_host_only`

No tri-mandate bound is touched.

## Residual limitations

The checker is regex-and-brace-counting, the same tool level as the netem_test
and rtp gates: it sees a `#[ignore]` attribute followed by a `fn` in the same
file, and an assertion token only inside the fn's brace-balanced body. An
assertion hidden behind a macro alias, a trait object, or a function pointer
is invisible to it. Nothing here substitutes for running the perf benchmark
when the bulk throughput it measures is in scope — the manifest guarantees the
classification and the set, not the measurements.