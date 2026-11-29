# Issue 1213: the tls `verify_full_*` tests wait for the server over TLS

`verify_full_connects_encrypted_to_a_server_its_ca_signed` and
`verify_full_refuses_a_server_another_ca_signed` (`tests/tls.rs`) failed
intermittently in the full `gate.sh test` run and passed alone, even after
#1083 made `start_with_retry` retry transient Docker start errors.

## Cause

`start_with_retry` covers a container that fails to start. It does not cover a
container that started and then cannot be reached on its first connection. The
tests connected over TLS the moment `start_with_retry` returned, trusting the
container's "database system is ready to accept connections" log line (the
`testcontainers-modules` Postgres readiness condition) to mean "the published
port accepts a TLS handshake now". The tests made a single first connection to a freshly started container, so
a published port that refused or reset for a moment under the full gate's load
failed them with no retry line in the log.

No failing log was available to confirm which connect error it was (the
issue's runs were not kept), and the failure did not reproduce in the narrowed
runs here, so this is the reading of the code, not an observed failure. The
fix is correct for any "server not reachable over TLS yet" error, and its
failure message now records the last error if the flake persists.

## Fix

- `wait_until_accepting_tls` (`tests/tls.rs`) probes the server with
  `sslmode=require` until a session reports `pg_stat_ssl.ssl` true, within 30 s
  (each probe capped at 5 s and at the time left, 100 ms
  apart; no probe starts and no pause runs past the deadline, so the wait ends
  at the deadline plus scheduling slack only). On timeout it fails naming the
  port, the mode, the deadline, the number of probes and the last error.
- Both tests call it after the start and before their own `verify-full`
  connect. The probe does not verify the certificate, and the `verify-full`
  connect still runs exactly once, so a real certificate error is never
  retried or hidden: with the refusal test's root swapped for the right CA, it
  fails with "connected to a server the CA did not sign".
- Tests: `the_tls_readiness_wait_gives_up_with_a_specific_message` checks the
  wait names what it waited for against a closed port; `a_stalled_tls_probe_does_not_outlast_the_deadline`
  uses a listener that accepts and never answers and asserts the wait returns
  within the deadline plus 250 ms.
- No nextest test group: nothing showed container-start contention here, and
  #1083's retry already covers port allocation.
