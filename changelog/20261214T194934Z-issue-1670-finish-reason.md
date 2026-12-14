# Issue 1670: say why a flat-rate reply was `truncated`

## Added
- `openai::PROVIDER_LOG_TARGET` (`okf_maintenance::provider`): when a flat-rate reply's
  `finish_reason` is not `stop`, the adapter logs one warn line, `provider reply not finished`,
  with `finish_reason` (a fixed code: `length`, `content_filter`, `tool_calls`,
  `function_call`, `other` or `missing`) and `completion_tokens` (0 when the reply had no
  usage). The item still fails as `truncated`.
- Tests: each finish code and the token count appear, provider text never does; a reply
  without usage logs 0; a finished reply logs no such line.

## Changed
- `okf-maintenance`'s fixed log filter passes the new target at warn, beside the rejection
  and loop targets. The filter is now one function, `log_filter`, which the binary's log
  tests install too, and a test checks that exactly those three targets (at their levels)
  pass.
- `docs/operations.md` describes the line and what `length` near `max_output_tokens` means.

## Notes
- The 2026-12-14 staging live check failed with `truncated` and nothing more, so the
  cause (out of output tokens, or something else) could only be guessed. With this line,
  `kubectl logs` on the runner pod answers it.
- The journal still records `failure: "truncated"` with zero usage; recording the
  reply's usage for a failed call is left out of this change.
