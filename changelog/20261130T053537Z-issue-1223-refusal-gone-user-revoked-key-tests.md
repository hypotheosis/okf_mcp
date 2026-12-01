# Tests for the okf.refusal reasons of a gone user and a dead API key (#1223)

## Added
- `refusals()` in `src/http/telemetry_tests.rs` gains two cases, a revoked
  API key and an expired API key, both expected as `unknown` (the credential
  cache's load answers only "not live" for either). They run through
  `a_401_records_why_the_credential_was_refused` (DELETE `/mcp` and GET
  `/api/v1/whoami`, at the `info` and `trace` span filters),
  `every_refusal_answers_with_the_same_bytes` and
  `a_refused_credential_never_reaches_a_span_a_log_or_a_body`, which now also
  hides the two keys' ids.
- `a_session_whose_user_is_gone_is_unknown`: a console session whose user row
  is removed (foreign-key triggers off for one transaction, because deleting a
  user deletes its sessions) answers a bare 401 on `GET /api/v1/session`,
  sets no cookie, records `okf.refusal=unknown` at both filters, exports
  neither the session id nor the CSRF token, and still has its session row
  stored (so the dead-session branch did not answer instead).

## Changed
- Nothing outside tests.

## Notes
- A revoked or expired key and a dead cookie share one reason (`unknown`) by
  design (`AuthFailure`'s docs); a gone user is the console's second `unknown`.
  The tests pin those values so a change that sends one to another reason, or
  records none, fails.
- Each path was mutated to a wrong reason and to no reason while the tests
  were written; see the PR description for what failed.
