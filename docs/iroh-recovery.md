# Connection recovery with crates.io Iroh

The desktop and mobile workspaces resolve the same exact registry release of
Iroh. Each workspace applies the independent [NOQ patch](../vendor/noq-proto/VOYTTY.md).
The standalone [Iroh fork](../vendor/iroh/VOYTTY.md) remains available for
comparison during migration. Its tests describe the old implementation.
Use workspace tests to judge the product.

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
