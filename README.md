# Proxy

## Transport boundary

Proxy may select TCP or RTP as the transport beneath mux, but transport-independent proxy and mux behavior should depend only on their common reliable-stream contract. Keep RTP-specific setup and exceptional behavior in the RTP-facing adapter so switching the transport does not require another mux state machine.

## Architecture

<div style="background-color: white">
  
  ![arch](img/arch.drawio.png)
</div>

- Access Server:
  - as an access point, it:
    - implements TCP/UDP listeners, so that it can direct traffic from a process that does not understand the proxy protocol to the proxy
    - pre-defines the proxy chain, so that the downstream process does not need to know the proxy chain
- Proxy Client:
  - as a start of the proxy chain, it:
    - implements the proxy protocol, so that it can direct traffic to the proxy
    - defines the proxy chain, so that the client user can dynamically change the proxy chain without re-configuring those proxies
- Proxy Server:
  - as an traffic proxy, it:
    - is only responsible to a fragment of the stream (TCP) or a datagram (UDP), so that those responsibilities can be stacked and form a proxy chain

## Configuration layout

Config fields are owned by the protocol that consumes them; no protocol accepts another protocol's options.

- `[connector]` carries only the shared dial `bind`; it has no protocol-specific settings.
- Each `[stream.upstream]` / `[udp.upstream]` hop is one protocol block whose key is the sole protocol selector: `tcp`, `tcp_mux`, `kcp`, `mptcp`, `rtp`, `rtp_mux`, `udp`, `revtun_tcp`, or `revtun_rtp`. The block owns the complete endpoint: `address` (protocol-local, with **no** scheme), `header_key`/`payload_key`, and protocol options. Only `rtp` and `rtp_mux` accept `zero_nonce_prefix`; an `rtp_mux` block uses a host-only `address = "host"` and requires explicit `ports = { interactive, bulk }`; ports are never written in the address. A reverse-tunnel hop block uses `address = "name"` with no virtual scheme.
- Each `[[proxy_server.*_server]]` listener owns a protocol block of the same name (`tcp`, `tcp_mux`, `udp`, `kcp`, `mptcp`, `rtp`, `rtp_mux`). The block owns its listen field: `listen_addr` for the connection-oriented/UDP protocols, or host-only `listen_host` plus `ports` for `rtp_mux`; shared `allow_loopback`/`speed_limit` remain on the listener.
- Reverse-tunnel `responder` and `initiator` entries likewise carry `tcp` or `rtp_mux` blocks. The responder block owns `listen_addr` (host-only for `rtp_mux`, with explicit `ports`); the initiator block owns `responder_addr`; both block-local addresses carry no scheme.
- Protocol-owned hop parsing, dial-parameter encoding, and address display live in each protocol module under `protocol/src`; `common` carries only the opaque `RouteAddr` identity, `RouteAddrParams`, and the generic `RouteHop` trait. Old top-level `address` / `listen_addr` / `listen_host` / `responder_addr` fields, schemes inside block-local addresses, and the old flat keys (`header_key`/`payload_key` on the hop or listener, `rtp_mux_bulk_port`, `bulk_port`, `bulk_listen_addr`, `[connector.rtp_mux]`, or ports inside an address) are rejected. See `server/config.toml` for examples.

## Locality boundaries

- **Generic UDP datagram transport stays in `common`.** `common/src/udp_runtime`, `common/src/proxy_runtime/connect/udp.rs`, the UDP connection/route-header/client/relay modules, and their metrics/logs are the shared datagram contract: UDP is a lossy, truncatable, limited-size packet transport, the same boundary as raw IP packets. They are not a protocol-specific violation.
- **Shared mux is transport-agnostic.** `protocol/src/mux_contract.rs` (module `protocol::mux_contract`) defines the common flow-kind framing and dispatch outside the concrete stream-protocol tree, has no concrete `rtp_mux` type dependency or conversion (the `rtp_mux` address conversion lives in `streams/rtp_mux/server.rs`), and requires a real `MuxUdpFlowHandler` on `MuxProxyHandler`/`MuxProxyConnHandler` rather than an optional capability selector.
- **Composition is a registration table over module-owned kinds.** `protocol/src/proxy_server.rs` and `protocol/src/access_server.rs` contain `ProxyServerConfigKind`/`AccessServerConfigKind` rows; each protocol config owns its listen schema, validation, builder, and preparation. Dead protocol-specific schema such as `access_server.udp.route_table` is rejected by the owning UDP access config, not by generic access-server validation.
- **Generic route errors stay generic.** Protocol-specific option errors (for example `rtp_mux`'s port option checks) are returned by the owning protocol module's error type, not by `protocol::route::HopConfigBuildError`.
- **The process CC hub is rtp_mux-owned.** `protocol/src/stream_proto/streams/rtp_mux.rs::process_cc_hub` constructs the process-scoped `Arc<rtp::cc::CcSignalHub>` shared by rtp_mux proxy servers, connectors, and reverse-tunnel paths. Generic server/protocol composition (`ProxyServerConfigKind`, `StreamConnectorBuilder`, `ServeContext`, `prepare_reload`) carries no `Option<rtp::cc::CcSignalHub>`; only the rtp_mux adapter converts the shared hub to the upstream crate's optional field.
- **Reverse-tunnel responder identity is protocol-owned.** `ReverseTunnelResponderTransport::responder_identity` is supplied by each transport module; generic `reverse_tunnel::loading` keys responders by that identity and has no interactive/bulk port hooks. rtp_mux identity is its own route display (`rtpmux://host:interactive/bulk`), with both ports exactly once.
- **Stream connector capability is explicit.** `StreamProtocolConnector` distinguishes `StreamOnly` from `StreamAndUdpMux`; the generic stream connector table matches that enum and carries no `Option<UdpMuxDialer>` selector.
- **Cross-protocol UDP seams are owned by the UDP module.** `tcp_mux`/`rtp_mux` call `udp_proto::assemble_mux_proxy_handler` instead of constructing the UDP handler or naming its error type; SOCKS5 UDP uses `udp_proto::access_server::access_upstream` for its routed destination. The `[access_server.udp]` section, tracer, selector resolution, and UDP registries are prepared by `udp_proto::access_server::UdpDatagramModule`; generic `access_server` only composes that module through a `AccessDatagramModule` row.
- **Registration tables are intentional composition.** `PROTOCOL_SPECS`, `STREAM_PROTOS`, `TRANSPORT_SPECS`, and the access/proxy server kind rows name concrete protocol modules as the one composition point; they are not behavior switches.
- **Shared mux contract is neutral.** `protocol::mux_contract` (not `stream_proto::streams::mux`) owns the shared mux framing, `SocketAddrPair`, handler traits, and connector/server plumbing; generic `reverse_tunnel` and the TCP reverse-tunnel adapter import it, not a concrete stream protocol module.
- **Reverse-tunnel TCP adapter is separate from shared transport.** `protocol/src/reverse_tunnel/tcp.rs` owns the reverse-tunnel TCP transport spec, initiator/responder adapters and session handling; `protocol::transport::tcp` owns only the shared raw-TCP listener, stream wrapper, constant and route constructor used by HTTP tunnel/SOCKS5.
- **Generic access-server datagram parameter is neutral.** `access_server::prepare` and server reload name the datagram connection map `datagram_conn`; the datagram section config, tracer, selector and registries stay in `udp_proto`.
- **Strong types enforce server sections and runtime states.** Top-level server config sections are owned types composed by `server_config_sections!` (`sections::{StreamSection, DatagramSection}`) with typed access via `ServerConfig::section::<S>()`; `Runtime` exposes typed section access (`RuntimeSection`/`StreamRuntimeSection`/`DatagramRuntimeSection`). `ServeContext.monitor` is a typed `MonitorState::{Disabled, Enabled(SessionTables)}`; `RouteSelectorBuilder` uses typed `ProbeRttSetting` and probe construction passes `ProbeMode::{Disabled, Probed(tracer)}`; `ReplaceConnHandlerTx/Rx` use a typed slot and `HandlerChannelClosed` error; `MuxUdpProxyAssembler` returns typed `MuxUdpAssemblyError` and seam traits are sealed; reverse-tunnel responder loaders use typed `ResponderLoaderKind`.
- **Mux/SOCKS5 UDP helper assembly is a composition seam.** `tcp_mux`/`rtp_mux` call `protocol::mux_udp::assemble_mux_proxy_handler`, a composition row over `mux_contract::MuxUdpProxyAssembler` implemented once by `udp_proto`. SOCKS5 UDP obtains its upstream route constructor from the access datagram context (`AccessDatagramContext::upstream_route`), not by naming `udp_proto`. Neither mux protocols nor SOCKS5 UDP import `crate::udp_proto` directly.
- **Stream connector capability and access stream section are module-owned.** `StreamProtocolConnector` lives in the neutral `protocol::mux_contract` (not `stream_proto`); the `[access_server.stream]` section config, stream tracer/selector/route-table/registry preparation live in `protocol::stream_access::StreamAccessModule`. Generic `access_server` composes both stream and datagram sections as rows and hardcodes neither `AccessServerStream` nor UDP fields.

## Lifetime and ownership scopes

A *scope* is a lifetime boundary owned by one runtime resource; it is not a
protocol or module boundary. A protocol can have state in several scopes (for
example a connector in process scope, a handler in listener scope, and a flow
in session scope), and one scope can hold state owned by several protocols.
State follows the lifetime of its owning resource, never the protocol name.

| scope | owner and lifetime | code anchors |
| --- | --- | --- |
| **Process** | Created once by `main`/`serve` and shared by clones until process shutdown: runtimes, connector tables and drivers, named connector registries, validators, rtp_mux-owned CC hub, session admission, retention actor, live loader handles. | `server/src/lib.rs::serve`, `protocol/src/stream_proto/streams/rtp_mux.rs::process_cc_hub`, `common/src/proxy_runtime/context.rs` (`Runtime`, `StreamRuntime`, `UdpRuntime`), `common/src/session.rs::SessionSpawner`, `common/src/lifecycle/retention.rs::RetentionActor` |
| **Config generation** | One `ReadConfig` result through `prepare_reload` and `commit_reload`. `PreparedReload` owns the generation cancellation token, resolved pool, `ConnectorConfig`, bound-but-unspawned servers/handlers in `Prepared*`, and unspawned `ProbeFutures`. Dropping an uncommitted prepare cancels the token and releases bound sockets/futures without mutating live state; a successful commit transfers the parts, and the next commit replaces the cancellation guard (cancelling the previous generation's probes). | `server/src/reload.rs` (`PreparedReload`, `PreparedReloadParts`, `prepare_reload`, `commit_reload`), `common/src/loading.rs` (`LoaderSnapshot`, `PreparedOps`) |
| **Listener** | One bound listener actor/socket tracked by a loader key (`ReloadIdentity`). Bound during prepare, spawned into `server_tasks` at commit; survives config reloads while its key remains, receiving a new handler over `ReplaceConnHandlerTx`/`Rx`. Removing its key closes the receiver, so the listener stops accepting; already-admitted sessions continue in session scope. A reverse-tunnel initiator reconnect actor is loader-served the same way, keyed by virtual protocol and name. | `protocol/src/access_server.rs`, `protocol/src/proxy_server.rs`, `protocol/src/reverse_tunnel/{loading.rs,initiator.rs}`, `common/src/loading.rs::Loader`, `common/src/lifecycle/serve_loop.rs` |
| **Connector** | One per-protocol connector instance and driver, created once when `build_concrete_stream_connector_table` builds the stream table and UDP connector, and spawned into `server_tasks` for the process lifetime. Shared by all sessions; its `ConnectorConfigReader` cell is replaced per config generation through the shared updater, and mux/connector sessions are invalidated by the system-resume `ConnectorResetSignal` rather than by config reload. | `protocol/src/stream_proto/connect.rs`, `protocol/src/stream_proto/streams/rtp_mux/connector.rs`, `common/src/proxy_runtime/connect/{stream.rs,udp.rs}`, `common/src/connect.rs` |
| **Route graph** | Resolved route objects (`WeightedRouteChain`, `GaugedRouteChain`, `RouteSelector`, `RouteTable`, route actions) built from config-generation builders during prepare and cloned into listener handlers. They live in the handler generation and remain reachable through any in-flight session that captured the old handler clone; selector score/RTT/loss gauges are the shared `Arc` state inside these objects. | `common/src/route/{route_chain.rs,route_selector.rs,route_table.rs}`, `protocol/src/stream_proto/streams/tcp/access_server.rs`, `protocol/src/stream_proto/streams/http_tunnel/mod.rs` |
| **Pool entry** | Entries of `StreamConnPool` (`ConnPool<RouteAddr, Box<dyn IoConnection>>`) are keyed by the full `RouteAddr` (protocol, address, protocol-owned params). `PoolBuilder` resolves them at prepare; `commit_reload` installs the new pool with `Swap::replaced_by`. Each warm connection is owned by its pool entry until pulled by `connect_with_pool` into a session/flow, or dropped when its 30 s heartbeat fails; the old pool is released after the swap when existing borrows/pulls end. Entries never cross generations. | `common/src/stream_runtime/pool.rs`, `server/src/reload.rs`, `common/src/proxy_runtime/context.rs` |
| **Probe** | One probe task per gauged route chain and tracer. Its future is created during prepare into `ProbeFutures` (never spawned there), then spawned into the server-owned `server_tasks` JoinSet at commit. It holds the chain clone, RTT/loss gauge `Arc`s and the config-generation cancellation token; it stops when that token is cancelled (next commit or shutdown) or propagates a panic through `server_tasks`. A probe round's epilog is owned by the probe task's own `JoinSet`, which aborts/reaps it when the task ends. | `common/src/route/mod.rs::ProbeFutures`, `common/src/route/route_chain.rs::GaugedRouteChain::new`, `common/src/route/prober.rs::probe_task`, `protocol/src/access_server.rs::commit` |
| **Session** | One accepted stream/UDP session, outer mux session, reverse-tunnel responder tunnel session, or spawned tunnel flow. Admitted through the process-scoped `SessionSpawner` and spawned into the serve loop's bounded session `JoinSet`; owns the accepted stream, handler `Arc`, relay/copy tasks and flow state. Ends when the session finishes or process shutdown aborts/reaps it; teardown guards can be retained by the process retention actor for their configured duration. | `common/src/session.rs::SessionSpawner`, `server/src/lib.rs::serve`, `common/src/proxy_runtime/relay/stream.rs`, `common/src/lifecycle/retention.rs` |
| **Flow / request** | One stream request, UDP flow, mux substream, or probe round inside its session/probe task: request/response header framing, per-flow header/payload crypto layers, UDP conntrack entry or flow-kind mux substream, and probe outcome. Lives only for that request/flow/round and is dropped when it completes or its session ends. | `common/src/proxy_runtime/client/{stream.rs,udp.rs}`, `common/src/proxy_runtime/route_header`, `common/src/udp_runtime`, `protocol/src/udp_proto`, `protocol/src/mux_contract.rs` |
| **Dial / call** | One connect attempt, header write, or timeout future: transient resolved socket addresses, `StreamObfuscation` argument, route-header encoding buffer and connect future. Owned by the call future; no state survives the call. | `common/src/stream_runtime/pool.rs::connect_with_pool`, `common/src/route/route_chain.rs::convert_proxies_to_header_crypto_pairs`, `common/src/route/prober.rs` |
| **Reverse-tunnel registration** | A named connector entry `(virtual_protocol, name)` inserted into the process-scoped named stream/UDP registries by the responder tunnel session and guarded by `ReverseTunnelRegistrationGuard`. The entry lives exactly as long as that tunnel session task; dropping the guard removes the entry only if its generation still matches (a newer registration for the same key is not removed) and updates the active-session gauge. `connect()` waits on the registry's change signal while the name is absent. | `protocol/src/reverse_tunnel/responder.rs::register_session`, `protocol/src/reverse_tunnel/transport.rs::ReverseTunnelRegistrationGuard`, `common/src/proxy_runtime/connect/{stream.rs,udp.rs}` named registries |
| **Reverse-tunnel initiator actor** | A loader-served reconnect loop keyed by `{virtual_protocol}://{name}` in `ReverseTunnelLoader::initiator`. It persists across config reloads like a listener, receiving a new `ReverseTunnelInitiatorHandler` through the loader; a current tunnel session may hold the old handler until it reconnects/ends, and accepted tunnel flows are spawned into the process session scope. | `protocol/src/reverse_tunnel/initiator.rs` (`ReverseTunnelInitiator`, `serve_initiator_session_loop`), `protocol/src/reverse_tunnel/loading.rs` |

Ownership rules:

- A listener socket and its serve loop are listener-scope and survive handler reloads; only removing the listener key closes its receiver and stops new accepts, while admitted sessions remain session-scope.
- Connector state is connector-scope (process-global per protocol, shared by sessions). Config reload replaces the shared `ConnectorConfig` cell and swaps the pool; it does not reset connectors or existing sessions. System resume is the separate authority that fires `ConnectorResetSignal` to invalidate stale mux sessions.
- A prepared generation cannot leak live state: every bound server, handler, pool and probe future is owned by `PreparedReload` until commit; dropping it cancels the generation token and releases those resources without touching live state.
- Route graph objects are config-generation resources retained by handler clones, so an old generation can stay reachable by an in-flight session until that session ends, while its probes stop at the generation-token cancellation on the next commit.
- Probe futures are never spawned during prepare; spawning happens only in the access-server commit, so a failed or abandoned prepare leaves no running probe task behind.
- Process-scoped registries store only session-scoped bounded connectors/registrations guarded by RAII (`NamedStreamRegistration`, `NamedUdpRegistration`, `ReverseTunnelRegistrationGuard`); registration cleanup is generation-checked so an old session cannot remove a newer session's entry.
- The full `RouteAddr` identity (including protocol-owned params such as rtp_mux ports) is part of pool keys, listener identities and reverse-tunnel responder keys, so different generation identities stay distinct.

See `ARCHITECTURE.md` for the boundary summary and `perf/isp-udp-cap/REPORT.md` for the follow-up evidence.

## Named reverse tunnels

A private-side initiator can establish an outbound tunnel to a public-side responder and register it under a name. Neither endpoint has a destination: the destination still comes from the normal proxy-chain request header. The public side can use the registered tunnel as either a stream or UDP hop; one mux substream carries each UDP flow and preserves its datagram boundaries.

- The same `revtuntcp://name` and `revtunrtp://name` addresses work in stream and UDP chains. The initiator and responder use the same `header_key` to authenticate tunnel registration. A chain entry for the virtual hop uses that key for its normal proxy request header as well. See `server/config.toml` for configuration examples.
- Every hop in a stream or UDP proxy chain may define its own `payload_key`, while preserving the existing payload-key termination/layering bullet.
- Optional payload encryption terminates at the public proxy-chain entry and the private initiator, which must share the exact same `payload_key`. The virtual chain entry (`revtuntcp://name` / `revtunrtp://name`) carries that key as its payload key; the responder is transport-only and intentionally accepts no `payload_key`.
- The access client nests those payload layers in chain order, and each matching proxy server removes exactly its own layer before forwarding traffic to the next hop. A hop's upstream entry and its proxy server must use the same key.

## Mux proxy UDP flows

The `tcpmux` and `rtpmux` proxy servers accept both stream and UDP flows over a single mux connection. Every mux substream starts with a flow-kind byte, and a UDP flow is framed exactly like a reverse-tunnel UDP flow, so the wire format on a stream is the same in both cases:

```
0: [kind=0 | proxy protocol]                          # stream flow
1: [kind=1 | u16 datagram length | payload]...        # UDP flow (udp_mux framing)
```

A `tcpmux://host:port` / `rtpmux://host:port` address therefore works as a hop in a UDP proxy chain: the client dials the mux proxy, opens a UDP-flow substream, and each datagram carries the same routed/compact request framing as any other UDP hop. The proxy server dispatches the flow to its UDP proxy handler, which shares the listener's `header_key`/`payload_key`.

RTP-mux owns a fixed, lane-aware FEC policy: the interactive lane enables FEC by default (with optional interactive tuning), while the bulk lane always remains FEC-free — no proxy-facing switch or protocol alias can override either lane's mode.

## Checking tools

The clock seam (`common/src/clock.rs`) is machine-checked: decision code —
anything that compares a stored instant/timestamp against "now" or measures a
duration against a threshold — takes a `Clock` instead of calling
`Instant::now()` / `SystemTime::now()` directly. Run

```sh
python3 tools/check-clock-seam.py
```

from the repo root. It scans `common/src`, `protocol/src`, and `server/src`
(test modules excluded) and fails on any direct time read not listed in its
allowlist, naming the file, line, and rule. Legitimate non-decision uses
(logging/metrics timestamps, session start/end stamps, pure duration
measurements, tokio timer primitives) are allowlisted with a reason; an
unmigrated decision site is allowlisted as `unmigrated: needs <X>`. The
`common/clippy.toml` disallowed-methods list is the other in-repo checker.

## Protocol

### TCP variant

<div style="background-color: white">
  
  ![protocol](img/protocol.tcp.drawio.png)
</div>

- Request header includes the address to the next hop, so that the Proxy Server can connect to the next hop on the fly
- Response header includes the ok/error message from the proxy that creates this response
- Steps to fill the stream:
  1. Proxy Client writes all the request headers to the stream
  1. Each Proxy Server consumes the responsible request header and writes the response header to the stream
  1. Proxy Client consumes all the response headers
  1. If no error, Proxy Client reads/writes the payload from/to the stream

### UDP variant

UDP client treats each UDP datagram as a stream. Each datagram carries a wire kind and a 128-bit flow ID that select the request form:

```
0: [kind | 128-bit flow ID | encrypted route header | payload]   # routed request
1: [kind | the same flow ID | payload]                           # compact request
```

- Kind 0 (routed request) carries the encrypted route header; kind 1 (compact request) omits it and reuses the flow ID.
- Each nested proxy layer uses the same flow ID and independently consumes exactly one kind/ID/header layer, so a chain of N proxies nests N layers and each proxy strips one.
- A normal UDP proxy listener keys its conntrack state exactly by (downstream address, wire flow ID); the authenticated upstream route is relay metadata learned from the first routed packet of the flow, not part of the conntrack key. The flow ID is the listener's actual conntrack identity.
- Access-server and SOCKS5 UDP have no wire flow ID: they remain route-keyed by (downstream address, destination), so one client can address multiple destinations.
- Compact form is used only after the client successfully decodes every proxy response layer (route confirmation). A compact packet can address an existing flow but cannot create route state: if it arrives after the flow timed out, the new unrouted flow is silently dropped so a later full routed request recreates it.
- Compact mode stays fresh only while both the monotonic clock (`Instant`) and wall clock (`SystemTime`) elapsed times are below `UDP_FLOW_TIMEOUT`; wall-clock rollback also forces a return to the full routed form. Expiration of either clock restores full routed requests.
- Inside a reverse tunnel's length-delimited UDP mux flow, each mux datagram carries the same kind/ID/header framing, and the first datagram of a mux flow must be a routed request.
