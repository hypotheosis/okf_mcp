# M22 Task 7: choose the adapter by provider kind (issue #1323)

## Changed

- New `src/investigator/adapter.rs`: `ProviderAdapter`, an enum over `ClaudeAdapter` and `OpenAiCompatibleAdapter` that implements `Inference` (including `deadline()`). An enum, because `infer` returns `impl Future` and cannot be called through a trait object.
- `ProviderAdapter::new` matches the configured provider kind and builds only that adapter. The other kind's constructor is never called and its credential never read.
- `okf-maintenance`: `Production::Model` is `ProviderAdapter`; the `Preflight` help text now says "provider readiness". Preflight for a flat-rate config needs no Claude binary (`preflight_cli_with_cancel` already returns early for it).

## Tests

- `adapter.rs`: `a_wrong_kind_never_builds_the_other_adapter` (both directions), a bad key failing only through the chosen adapter, and `deadline()` following the chosen adapter.

## Notes

- Plan corrected in the same PR (Task 7 note).
