# Issue #1098: tests for a bad token at the OIDC reauth callback

## Added

- `a_reauthentication_token_failing_a_basic_check_is_refused_and_proves_nothing`
  (`src/http/oidc.rs`): a table of five spoiled ID tokens sent through the
  re-authentication callback: signed with an unknown key, the wrong `aud`,
  the wrong `iss`, the wrong `nonce` and an expired `exp`. Each token is
  otherwise right (the linked subject, a fresh `auth_time`). For each case it
  asserts:
  - the generic 400 `REAUTH_RETRY` page and no session cookie;
  - no proof of any kind stored (the read-only status call answers `none`);
  - the next `DELETE /api/v1/me` answers 410 (not `ReauthStale`) and the
    account is kept.

  It also asserts that the five refusal pages are identical and name no
  reason, and ends with a control run: the same flow with a good token
  deletes the account.
- `MockIdp::will_sign_with_unknown_key` (`src/oidc/testing.rs`): signs the
  next ID tokens with a key the client does not hold.

## Changed

- Nothing in production code. `claims.json` gains the claims from the audit of this change.

## Notes

- Test-only: no production code changed. The reauth callback already refuses
  all five; these tests keep a refactor from dropping that.
- The shared ID-token path (`identify_checked` in `src/oidc.rs`) was mutated
  to skip the signature check, and then the audience check; the new test failed
  each time (see the PR).
