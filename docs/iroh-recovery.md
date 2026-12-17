# Connection recovery with crates.io Iroh and NOQ

Desktop and mobile resolve the same registry versions of Iroh, NOQ and
noq-proto. The standalone [Iroh](../vendor/iroh/VOYTTY.md) and
[NOQ](../vendor/noq-proto/VOYTTY.md) suites retain the old implementations
for [comparison](verification/noq-1.7.0-comparison.md) during migration.

## An established connection stops responding

The mobile controller starts one [watcher](../crates/client/src/connection_health.rs)
after Welcome. Each daemon connection actor polls the same watcher. A weak
handle ties it to the exact transport. Closing a connection ends its watcher.
Pairing and speculative dials retain their own deadlines.

Once per second, the watcher samples ACK and PATH_ACK totals. A new
acknowledgement restarts observation. A gap of more than five seconds between
samples also restarts it so that suspended timers cannot force a disconnect
on wake. Local path probes and received keep-alives cannot confirm the uplink.

After 15 and 22 seconds without confirmation the watcher tries to send a
three-byte `VT1` QUIC DATAGRAM. Normal connections reserve datagrams for
these probes. [QUIC acknowledges receipt](https://www.rfc-editor.org/rfc/rfc9221.html#section-5.2)
even when the peer application ignores them. The watcher discards at most two
buffered datagrams per sample. Probe traffic never opens a stream, sends
terminal input or establishes the outcome of an operation.

After eight more seconds, the watcher rechecks for acknowledgements and
closes the connection only if both probes were transmitted or no packets
arrived throughout observation. This also covers a completely silent transport
with no usable route. If datagrams are unavailable and inbound packets keep
arriving, the watcher defers to normal transport and request handling.
The existing terminal reconnect logic resumes the same session and view
when available. Input at the loss boundary may be lost and is never replayed.

## Delayed handshake copies

The daemon normally admits concurrent handshakes immediately. When at most
a quarter of the shared pre-authentication permits remain, it sends
[QUIC Retry](https://www.rfc-editor.org/rfc/rfc9000.html#section-8.1.2)
to an unvalidated address before acquiring a permit. Validated connections
still need the normal permits, TLS, protocol and authorization checks.

This bounds the impact of delayed copies without identifying retired Initial
packets. Under light load a copy can still occupy one slot until timeout.
Stock NOQ can also ignore an active-path reset or accept a stale reset. A
missed reset falls back to liveness checks. A spurious closure can still
interrupt service and require a fresh authenticated connection.

## A device restarts or changes relay

- The shared unary client owns the deadline and retry count. A request with
  no transport acknowledgement can start a speculative connection and look
  for a new relay. It sends no Hello or service request on that connection
  until the old connection has been retired. A live peer can acknowledge a
  request and then take time to answer.
- Discovery skips known relays while looking for an alternative for the exact
  device. Verified and ticket routes remain fallbacks. When discovery missed
  a publication, a fresh lookup can race the prepared connection after Iroh
  processes the old connection's closure. Both use the existing time limits.
- Only a read-only query can take the earlier two-second decision on a slow
  path. It requires a new relay, no received bytes and exclusive use of the
  connection. Mutations retain their acknowledgement window and exact-byte
  retry rules. A stateful lease request gets one attempt.
- The shared controller can supersede an unclaimed transport before Hello
  when it discovers a different relay. Adoption and supersession use the
  same lock. The controller holds only a bounded set of weak references.
- After an authenticated peer restart replaces a direct connection, the
  daemon checks the new connection after five seconds. A mixed IP and relay
  connection can have no selected path even while a stream still works.
  Only if the connection stays idle and the broker can reserve every stream
  and handler permit may it close that candidate. The next independent
  request reconnects. A silent terminal or upload retains its permit.

## Verification and removal

Run the workspace endpoint restart tests, client restart and route tests,
broker and remote session tests, then run `just check-changes origin/main`
in both workspaces with the app pinned to the matching public revision.
Check the actual app on representative devices across different networks.
Exercise restart with and without a relay change, a stale first lookup,
cold relay setup, direct-path recovery, active and idle terminals, upload
under load and shutdown. Confirm the first query's deadline, one mutation
per operation and continued service on a healthy slow connection.

Iroh handles direct upgrades automatically. The previous explicit trigger,
persistent reset keys, internal relay scheduling and dial changes, shutdown
changes and fork-specific diagnostic events are outside the application
recovery logic. Validate those behaviors separately. Keep the comparison
sources, lockfile checks and standalone tests until device and network
acceptance is complete. Remove them together once the product passes.
