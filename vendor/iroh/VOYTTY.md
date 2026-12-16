# Local Iroh 1.7.0 endpoint lifecycle fixes

This is the crates.io `iroh` 1.7.0 source, with its MIT / Apache-2.0 licenses.
Upstream: <https://github.com/n0-computer/iroh>, revision
`21eba9a79aacee3542db5ca2e820c8414e36f26f` (`iroh/`). Published crate SHA-256:
`1a77268a1eee8cc08d4379f5ec1fb141ed801e8d3b002cd2eaa339505dcb0359`.
The registry installation marker is omitted. The standalone workspace uses the
same patched NOQ as the product. The exact `noq-proto` requirement prevents
a newer registry version from silently superseding the local patch during a
Cargo update. Android's vendor source inputs cover this crate.

The CI owner `just ci-iroh` runs the complete upstream library test suite with
the patched transport features, including the three real TLS relay regressions.
Same-host unit-test endpoints advertise loopback alongside active LAN/VPN
interfaces. The standalone lockfile is checked by `just ci-dependencies`.
The postcard metrics round-trip uses its std feature without the optional
heapless default, which would otherwise pull in unmaintained atomic-polyfill.

The concurrent lookup regression waits for the stalled lookup to start and
uses wall time for the real UDP exchange. Paused time could expire the original
one-second deadline while the kernel was delivering the response.

## Explicit direct-path upgrade

`Endpoint::request_direct_path` lets an application ask an existing relayed peer
to run the same `trigger_holepunching` used by the 60-second periodic check.
The request uses the existing bounded actor inbox without waiting, creating a
connection, rebinding sockets or reporting a fictitious network change. The
actor rechecks that the selected path is Relay and retains the five-second
same-candidate throttle and scheduled retry. The current path continues carrying
traffic while normal path validation and selection decide whether to upgrade.

The shared controller requests this when opening a terminal attachment over a
relayed connection; ordinary queries and uploads do not request it. The finite
detail log's `direct_path_upgrade_requested` event reports inbox acceptance or
failure, not NAT traversal success. Existing route observations report selection.
Remove this local API when upstream provides an equivalent bounded trigger,
retaining the upgrade and connection-reuse regressions.

## Persistent stateless reset

`Builder::persistent_stateless_reset(true)` is an explicit opt-in for endpoints
whose secret identity has one active owner. The default remains a random reset
key and NOQ's hashed CID generator. The opt-in derives a separate BLAKE3 key using
the fixed context `iroh voytty persistent stateless reset v1` and the secret
identity, and uses random 16-byte CIDs. TLS identity, ticket keys, handshake
tokens, deadlines and QUIC reset rate/size limits are unchanged.

Previously a complete restart changed both the reset key and the hashed CID
generator's validation key. Old CIDs were rejected before reset generation; even
without that rejection, the new reset token was not recognized. Changing only
one component does not restore the first cached query. Reusing the hashed
generator with a stable key would also retain its small 24-bit random CID nonce;
the new policy uses 128 fresh random bits instead.

The persistent key follows identity rotation and is not stored or logged
separately. Its context must remain stable across releases while the identity
remains usable. A migration from the old default cannot repair old tokens that
were issued with a random key; recovery applies to connections established with
the new policy before restart.

As required by [RFC 9000 §10.3.2](https://www.rfc-editor.org/rfc/rfc9000.html#section-10.3.2)
and [§21.11](https://www.rfc-editor.org/rfc/rfc9000.html#section-21.11), do not share
this identity between independently routed live endpoints. The daemon's lifetime
lock and single supervisor retain ownership until endpoint shutdown; Android's
Application retains one NativeRuntime whose OnceCell serializes initialization.
The production daemon and mobile profiles enable the policy. Cloned identities
and concurrent replicas are not supported by this opt-in API.

`just ci-iroh` checks opt-in defaults, stable identity-scoped/domain-separated
keys, independent ephemeral keys, and 8192 CID samples from two generators. Its
real QUIC/TLS regression opens a nonzero path, retires path zero at both ends,
suppresses close notifications, fully rebuilds the peer Endpoint, and requires a
recognized reset on the remaining path. The test gate uses only in-memory
transports and is compiled only with test utilities/custom transports.

The three `endpoint_restart` product tests exercise the shared controller and
both daemon infrastructure profiles through real TLS, Hello/Welcome and Session
queries. They require the very first query on an apparently open stale cache to
recover within the unchanged five-second deadline, with one fresh connection
and one delivered query. No mutation is replayed or recovery Session replaced.
Evidence is under `target/verification/multi-device/checks/ordered-fixes/endpoint-restart-fix/`.
These controlled tests do not establish the cause of every public-network timeout.

Remove the local API and patch when upstream exposes equivalent reset-key/CID
configuration, after porting these tests and running the multi-device matrix.

## Close cancellation and ownership

The upstream close path treated "closing started" as "shutdown finished". A
cancelled close made subsequent calls return immediately, concurrent calls could
report completion early, and Drop skipped aborting the remaining runtime tasks.
The actor handle now lives behind an async mutex held through shutdown. Cancelled
calls release that mutex while retaining the handle; the next caller resumes
the existing close. The last owner aborts unfinished shutdown even if closing
already started. The actor is joined before normal completion, including after
its existing 100 ms grace period expires.

QUIC close notifications, close codes, the protocol's close timer, and the
daemon's five-second deadline are unchanged. In a controlled real TLS link with
about two seconds of RTT, a responsive peer closes in about two seconds. With
close responses suppressed, the five-second caller deadline still fails while
`wait_all_draining` waits; a baseline observation reached the protocol close
timer at 11.565 seconds. The ownership fix does not turn that timeout into
successful graceful shutdown or prove the cause of the historical relay failure.

`just ci-iroh` also runs the in-memory `voytty_close_` regressions: cancelled and
concurrent callers, last-owner task cancellation, actor-handle retention, close
code delivery on a slow link, and a truthful five-second deadline failure when
the slow peer cannot respond. The original three ownership cases fail before
the repair. Evidence is under
`target/verification/multi-device/checks/ordered-fixes/endpoint-close-fix/`.
Retain these regressions when updating or replacing the vendored Iroh source.

## Relay startup queue expiry

The relay actor previously cleared its entire pending datagram channel every
three seconds while dialing. This could discard a just-queued QUIC Initial
retransmission. If the relay connected immediately afterwards, no Initial was
left to send until the next exponentially backed-off probe timeout.

Each datagram now retains its original enqueue time through routing and retry.
Cleanup removes only expired packets. Delivery checks age again after backoff,
preserves FIFO ordering and batching, and uses the existing bounded channel plus
one lookahead item. There are no per-packet tasks or unbounded reconnect buffers.
The three-second packet lifetime, relay connect timeout, production QUIC timers,
and five-second product request deadline are unchanged.

Three socket-free `voytty_cold_relay_` regressions cover a fresh packet crossing
the cleanup tick, mixed-age FIFO delivery, and a lookahead packet expiring during
backoff. The full Linux library also runs
`cold_relay_tls_first_request_survives_slow_relay_connect`: a real relay and TLS
connection behind a 3.3-second TCP forwarding delay. Its fixture uses a 300 ms
initial RTT to place a retransmit before cleanup; production RTT configuration
is unchanged. Before the fix the first request exceeded five seconds; afterwards
it completed in about 3.41 seconds. These controlled results establish the queue
defect, not the unique cause of every historical public-relay timeout.

Evidence: `target/verification/multi-device/checks/ordered-fixes/cold-start-fix/`.

## Discovery during an initial connection

An Initial already sent to a stale cached route used to wait for QUIC's next
probe timeout before reaching a newly discovered address. That also deferred
starting a new relay's TLS connection. The remote actor now extends the existing
Initial fanout when an exact-peer lookup adds a new, nonlocal address. Duplicate
addresses do not cause another send to existing paths. It retains only QUIC v1
Initial transmits while lookup is pending, at most 16 transmits / 64 KiB for
three seconds. Lookup completion, an added connection and expiry clear the cache; outgoing tasks retain the existing bound of 16 and their original
deadline. Normal QUIC timers, connection identity and application requests are
unchanged. This forwards the same encrypted packets with the same packet numbers;
it does not retry an application mutation or open another connection.

The socket-free `voytty_fresh_discovery_` regression supplies a usable route at
100 ms: the first real QUIC request took 1.018 s before and about 123 ms after.
Six `voytty_initial_fanout_` tests exercise identity, duplicate/local address,
expiry, selection/completion, capacity and packet-type boundaries. The Linux-only
`fresh_discovery_slow_tls_relay_first_request_keeps_original_deadline` uses a
real TLS relay and 4.1 s of controlled TCP startup delay. With default QUIC timers
and the same five-second request deadline, the original dial started at 1.007 s
and the request timed out; the repaired dial starts at about 109 ms and the first
request completes at 4.371 s. Keep these regressions when adopting an upstream
equivalent. They do not explain all historical public-network I/O delays.

Evidence: `target/verification/multi-device/checks/ordered-fixes/fresh-route-initial/`.

## New connections beside another connection's selected path

The remote actor keeps a preferred path for each peer. Upstream sent every
mixed-address datagram, which carries only a new outgoing connection's
handshake, to that path alone. It also skipped address lookup and the Initial
fanout above while a path was selected. If the peer restarted on another relay
or port without a close reaching this endpoint, the old connection kept its dead
path selected until its idle timeout: 30 seconds on a relay path, longer than
the product's 15-second startup budget. Every new dial to that peer stalled,
even when the caller supplied the correct new relay.

Handshake datagrams now go to the selected path first and then to every other
known nonlocal path, which is what upstream already did with no selected path.
A new connection starts an address lookup unless one is already running, and
its Initials are replayed to paths that lookup adds. Established connections,
path selection, holepunching, QUIC timers and product deadlines are unchanged.
Upstream `main` still pins these datagrams, so there is nothing to adopt yet;
reported as <https://github.com/n0-computer/iroh/issues/4600>. Remove this
patch once upstream ships an equivalent fix, after porting these tests.

Three `voytty_new_handshake_` / `voytty_new_connection_` /
`voytty_initial_fanout_survives_` tests fail before the repair and pass after it.
The product's `moved_host_` tests kill a relay-only host without a QUIC close,
restart its identity on another relay and dial with the same 15-second budget.
With the old connection still open, both the correct-hint and the
stale-lookup-first variants previously failed at 15.0 seconds and now succeed
in about 0.31 to 0.33 seconds. The closed-connection control succeeded in about
0.33 seconds both before and after. These tests establish the pinning defect,
not which historical R02 timeouts it caused.

## Path selection during handover

After a restarted peer completes its handshake, the old connection can still
hold the preferred direct path. A connection that lacks that path now runs the
same selector over its own established paths. The client makes the replacement
available before pruning redundant IP paths and keeps one live IP path when it
selects a relay or custom transport. Closing paths are excluded from selection.
When the old connection closes, the actor selects again. Each connection's
path watcher reports its selected path by ID and wakes when the selection clears.

This backports [upstream PR #4717](https://github.com/n0-computer/iroh/pull/4717)
(`3a09947`) for the established-connection handover reported in
[#4695](https://github.com/n0-computer/iroh/issues/4695), related to the
handshake issue [#4600](https://github.com/n0-computer/iroh/issues/4600).
Five actor regressions cover continued IP traffic, reselection after close,
an empty selection, duplicate IP paths and a custom transport with an IP
backup. A sixth uses a real relay and verifies that the server selects the
restarted peer's new direct port while its old connection remains open.
Remove this backport when the pinned Iroh release includes an equivalent fix
and passes all six regressions.

## Hedged relay dial

A relay dial made one `connect()` attempt bounded by the 10-second
`CONNECT_TIMEOUT`. Behind a transparent proxy, that attempt's TLS handshake can
receive nothing while a fresh connection to the same relay completes in well under
a second. Every new connection that needed the relay then waited for the dead
attempt's deadline before a retry could even start. Upstream `main` dials the
same way.

If an attempt has not connected after `DIAL_HEDGE_DELAY` (3 s), one concurrent
attempt to the same relay starts. The first success wins and drops the other; a
failure waits for the remaining attempt; an error before the hedge is returned as
before. The original attempt is never cancelled for being slow. `CONNECT_TIMEOUT`
still bounds both attempts, and backoff, datagram expiry and QUIC timers are
unchanged. Each attempt has its own `relay_dial` span for diagnostics.

A losing attempt that already authenticated briefly registers the same endpoint
ID. The pinned iroh-relay 1.7.0 server keeps the newer connection active, demotes
the older one, and promotes it back with a `Healthy` notice when the newer one
disconnects; the client only logs relay health notices.

Five socket-free `voytty_relay_dial_` tests on a paused clock cover a stalled first
attempt, no hedge for a fast attempt, an early error without a hedge, a slow but
progressing first attempt that still wins, and one failed attempt waiting for the
other. The socket-based `stalled_first_relay_tls_is_hedged_before_the_dial_deadline`
proxies a real TLS relay but leaves the first TCP connection unforwarded. Its first
request took 10.09 s with the single attempt and 3.15–3.16 s with the hedge over
four runs. On the rebuilt three-device lab, two of eight cold Linux connections had
exactly this pattern: the needed relay's first TLS handshake made no progress until
`dial_deadline` at 10 s, then the redial connected in about 0.47 s, for 12.3 s and
12.6 s in total. Evidence:
`$VOYTTY_MULTI_DEVICE_ROOT/checks/ordered-fixes/hedged-relay-dial/` and
`checks/lab-rebuild/relay-dials-cold-02.json`.

## Fair scheduling of connected relay traffic

The connected actor used a biased select with outbound datagrams ahead of
received relay messages. A continuously ready send queue and writable TCP sink
could keep already-ready QUIC datagrams and pongs unread across every batch.
The send sub-loop only reads while a write is pending, so it did not provide
fairness when writes completed immediately.

Ready send/receive directions now alternate below the existing shutdown,
priority/control inboxes and liveness checks. An idle direction does not block
the other. The send sub-loop retains its behavior under backpressure. This adds
no task or queue and does not change batching, FIFO order, queue expiry, QUIC or
relay timers, terminal synchronization, or application request deadlines.

The socket-free `voytty_relay_backlog_` tests drive the actual connected actor
with typed relay messages, a ten-batch send backlog and immediately ready I/O.
Previously no incoming datagram or matching health-check pong was consumed
before the backlog completed; both checks fail before the repair and pass
afterwards. The fixtures also reject an always-receive-first replacement, and
`voytty_relay_cancel_preempts_ready_traffic` preserves shutdown priority.

These establish a relay scheduling defect, not the unique cause of the two
historical R03 public-network stalls. Those windows did not record whether both
I/O directions were continuously ready. Keep these regressions when adopting
an upstream equivalent. Evidence is under
`target/verification/multi-device/checks/ordered-fixes/r03-relay-backpressure/`.

## Finite relay timing diagnostics

`transport_trace` emits numeric metadata under `iroh::voytty_transport` only when
the application's finite detail window enables that target. Relay and peer tags
use a fresh process-local keyed hash. Encrypted datagram fingerprints correlate
queueing, writes and receipts across endpoints, independently of batching; they
are diagnostic hints, not protocol identifiers. No address, key, payload or
arbitrary dependency message is forwarded. A successful flush is not proof of
peer delivery. Monotonic timings are local to a process, not synchronized clocks.

An anonymous `relay_dial` span also lets the application's diagnostics adapter
map six exact literal markers from pinned iroh-relay 1.7.0 to TCP, TLS, upgrade
and authentication phases. It ignores all accompanying fields and unknown
messages, and bounds matching storage. Upgrades must verify those source markers
or replace them with a typed upstream observer. Tests cover dynamic enable/disable,
allowlisting, unrelated subscriber isolation and per-dial correlation. Remove
this instrumentation when an equivalent content-free upstream observer exists.

These markers describe the local connector's observations. In particular,
`relay_tcp_ready` may acknowledge a transparent proxy's local TCP leg before
the proxy has connected its outer socket. The HTTP-upgrade marker precedes
the relay protocol's authentication confirmation; measure those waits separately.
The pinned actor's `CONNECT_TIMEOUT` is 10 seconds, so elapsed time near five
seconds cannot establish that this timer fired. A later R02 capture and
outbound-only TUN/physical-interface probes
document these boundaries in
`target/verification/multi-device/checks/ordered-fixes/relay-tls-io/`.

For R03, the actor reports a closed numeric failure category at its existing
retry boundary. Dial failures distinguish the actor deadline, connector timeout,
TCP/DNS/proxy, TLS, upgrade and authentication. Run failures distinguish send and
ping timeouts, local address changes, server close, stream I/O and protocol errors.
Separate phases identify failures before and after the first successful relay
ping. No error text or source address is formatted or forwarded. Tests cover
the phase/category mapping and the application's rejection of unknown codes.
These observations identify the local failure, not its upstream network cause.

This is diagnostic support for R02/R03, not a handshake behavior fix. It changes
no connection, queue, retry or request deadline. Evidence is under
`target/verification/multi-device/checks/ordered-fixes/relay-handshake-fix/`
and `target/verification/multi-device/checks/ordered-fixes/r03-relay-cause/`.
