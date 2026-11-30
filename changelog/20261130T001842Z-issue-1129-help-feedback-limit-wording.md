# Issue #1129: the Help page feedback test mocks the console's limit wording

## Changed

- `tests/ui_e2e/help.rs`: the mocked 422 for the Help page's feedback form now
  says "you have sent 10 feedback messages in the last hour", the wording the
  console endpoint has used since #798 (`Caller::User` in
  `src/mail/feedback.rs`). The assertion expects "Not sent: you have sent 10",
  and a new assertion checks the status does not contain "this credential".
- Nothing in production code.

## Notes

- The mock keeps a literal string. `Caller::subject()` is private, and
  exposing it only for a test would widen the production API, so a comment
  names `Caller::User` as the source.
- Mutation check: restoring the old "this credential has sent 10 ..." mock
  (assertions unchanged) makes the test fail; restored afterwards.
