# Architecture boundaries

## Protocol ownership

Each protocol module owns its own facts and behavior:

- Protocol wire names, config block names, and route tags are single named constants in the owning module.
- A protocol's hop schema, address parsing, dial-parameter codec, display text, and build errors live next to that protocol.
- A protocol's listener, connector, and adapter implementations live in that protocol's module and are registered by composition rather than referenced by another protocol's behavior.
- Shared routing, loading, relay, and pool code carries only opaque facts and generic contracts.

| boundary | owner | shared contract |
| --- | --- | --- |
| Hop config parsing | each protocol module (`HopProtocolSpec`) | `protocol::route::{HopConfig, HopProtocolSpec}`; block key selects protocol and owns the scheme-free endpoint address |
| Route identity | `common::proxy_runtime::addr` | opaque `RouteAddr`, `RouteAddrParams`, `RouteAddrKind`; protocol-owned tag/params |
| Stream connector registration | each stream protocol module | `STREAM_PROTOS` rows carry module-owned names and connector builders |
| Reverse-tunnel physical transport | transport adapter in the owning transport module | `reverse_tunnel::transport` traits for endpoint config, initiator session, responder server |
| Mux UDP flow handling | `udp_proto` adapter | `mux::MuxUdpFlowHandler` trait; shared mux has no concrete `rtp_mux` dependency and requires a non-optional UDP flow handler |
| Shared mux contract | `protocol::mux_contract` | neutral flow-kind framing, `SocketAddrPair`, `MuxProxyHandler`/`MuxUdpFlowHandler`, mux configs and connector/server plumbing; no concrete protocol module dependency |
| Plain TCP ingress / TCP destination route | `protocol::transport::tcp` | shared raw-TCP listener, stream wrapper, `TCP_PROTOCOL` constant, route constructor |
| Reverse-tunnel TCP adapter | `protocol::reverse_tunnel::tcp` | reverse-tunnel TCP transport spec, initiator/responder adapters and session handling; shared `transport::tcp` has no reverse-tunnel dependency |
| Datagram access parameter | generic `access_server` + `udp_proto` | `datagram_conn` is a neutral connection-map parameter; UDP section config/tracer/registries stay in `udp_proto` |
| Stream connector capability | `protocol::mux_contract` | `StreamProtocolConnector::{StreamOnly, StreamAndUdpMux}` is neutral; `stream_proto::protos` and builders consume it |
| Stream access section | `protocol::stream_access::StreamAccessModule` | `[access_server.stream]` config, tracer, selectors, route tables and registries are module-owned; generic `access_server` composes the row |
| Mux UDP handler assembly row | `protocol::mux_udp` | `mux_contract::MuxUdpProxyAssembler` implemented once by `udp_proto`; tcp_mux/rtp_mux call the row, not udp_proto |
| Top-level server sections | `server::sections::{StreamSection, DatagramSection}` | typed section-owned config schema/merge/pool/upstream; `ServerConfig` composed by `server_config_sections!`; typed `ServerConfig::section::<S>()` and `Runtime::section::<S>()` |
| Strong state types | common/server/protocol | `MonitorState`, `ProbeMode`/`ProbeRttSetting`, typed handler channel + `HandlerChannelClosed`, `MuxUdpAssemblyError`, `ResponderLoaderKind`; seam traits sealed |
| SOCKS5 UDP upstream route | `AccessDatagramContext::upstream_route` | access datagram context supplies the route constructor; socks5 UDP imports no udp_proto module |
| Stream protocol registry | `protocol::stream_proto::protos` | registration table over module-owned protocol descriptors; each row returns explicit `StreamProtocolConnector::{StreamOnly, StreamAndUdpMux}`, never `Option<UdpMuxDialer>` |
| Server config composition | each protocol config type | `ProxyServerConfigKind`/`AccessServerConfigKind` registration rows; configs own listen schema, validation, builder and preparation; central files only compose loaders |
| Generic UDP datagram transport | `common::udp_runtime`, `common::proxy_runtime::*udp*` | accepted shared datagram contract (lossy, truncatable, limited-size packets, analogous to raw IP); not protocol-specific proxy behavior |
| Generic hop errors | `protocol::route` | generic error enum only; protocol option errors live in the owning module (`RtpMuxHopBuildError`) |
| Process CC signal hub | `rtp_mux` module | process-scoped `process_cc_hub()` shared by rtp_mux proxy servers, connectors, and reverse-tunnel paths; generic server/protocol composition carries no `Option<rtp::cc::CcSignalHub>` |
| Reverse-tunnel responder identity | each reverse-tunnel transport | `responder_identity()` on `ReverseTunnelResponderTransport`; generic loading keys by it and exposes no interactive/bulk port hooks |
| Mux UDP flow handler assembly | `udp_proto` | `udp_proto::assemble_mux_proxy_handler` builds the `MuxProxyHandler`; tcp_mux/rtp_mux do not construct the UDP handler or embed its error type |
| Datagram access section | `udp_proto::access_server::UdpDatagramModule` | `AccessDatagramModule` / `AccessDatagramContext` contract; generic `access_server` composes the section by row and owns no UDP tracer, selector, or registries |
| Registration tables | protocol modules + central composition files | `PROTOCOL_SPECS`, `STREAM_PROTOS`, `TRANSPORT_SPECS`, server-kind rows: intentional one-point composition, not behavior switches |

## Lifetime and ownership scopes

Scopes are lifetime boundaries owned by runtime resources, not protocols or
modules. The full definitions and grounded ownership table live in
`README.md` ("Lifetime and ownership scopes"); the summary:

| scope | lifetime / owner |
| --- | --- |
| Process | whole proxy process: `Runtime` (`StreamRuntime`/`UdpRuntime`), connector tables/drivers, named registries, validators, rtp_mux-owned CC hub, session admission, retention actor, live server loaders |
| Config generation | one config read/prepare/commit: `PreparedReload`, bound `PreparedOps`, unspawned `ProbeFutures`, generation `CancellationToken` |
| Listener | one bound listener or loader-served initiator actor across handler reloads, keyed by `ReloadIdentity` |
| Connector | one per-protocol connector instance/driver for process lifetime, shared by sessions; shared config cell updated per generation, mux sessions reset only on system resume |
| Route graph | resolved route chain/selector/table state owned by config-generation handlers and retained by in-flight session clones; selector gauges and score cache live here |
| Pool entry | one `StreamConnPool` entry keyed by full `RouteAddr`, owned by the installed pool generation until pulled into a session/flow or dropped by heartbeat failure |
| Probe | one probe task per gauged chain, started only at commit into `server_tasks`, stopped by its config-generation cancellation token |
| Session | one admitted stream/UDP/outer-mux/reverse-tunnel session task in the process session scope; owns accepted stream, handler clone, relay tasks and flow state |
| Flow / request | one stream request, UDP flow, mux substream or probe round inside its session/probe task |
| Dial / call | one connect attempt/header write/timeout future; no state survives the call |
| Reverse-tunnel registration | session-scoped named registry entry `(virtual_protocol, name)` guarded by `ReverseTunnelRegistrationGuard`; cleanup is generation-checked |
| Reverse-tunnel initiator actor | loader-served reconnect loop keyed by `{virtual_protocol}://{name}`; handler replacement per config generation, current session may retain old handler |

Ownership rules:

- A listener socket/serve loop survives config reloads; its handler is replaced
  at generation boundaries, while admitted sessions continue independently.
- Connector state is process-global per protocol and shared by sessions; config
  reload changes the shared config cell and pool, system resume resets stale
  mux sessions.
- A prepared generation owns all bound sockets, built handlers, pool and
  unspawned probe futures until commit; drop releases them without touching live
  state.
- Resolved route graphs live with handler clones (and in-flight sessions that
  captured them); their probes stop at the next commit's cancellation token.
- Registration guards are generation-checked so dropping an old tunnel session
  cannot remove a newer registration for the same name.
