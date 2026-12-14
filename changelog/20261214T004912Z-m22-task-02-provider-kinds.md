# M22 Task 2: provider kinds in the runner config (issue #1318)

## Added

- `ProviderConfig` (`claude_cli`, `openai_compatible_flatrate`), `ClaudeCliConfig`, `FlatrateConfig`, `MeteredLimits` and `LoopSettings` in `src/investigator/config.rs`. A `[provider]` table picks the kind; `RunnerConfig::claude()` and `metered()` read kind-specific settings.
- `provider_url`: HTTPS only, no credentials, query or fragment.
- `Secrets::from_env(&ProviderConfig)` reads only the named kind's key variable (`ANTHROPIC_API_KEY` or `OKF_MAINTENANCE_PROVIDER_KEY`); `Secrets::provider_key()`.
- Config tests for the legacy and table forms, flat-rate defaults, refused forms, per-kind consent and per-kind secrets.

## Changed

- The legacy flat Claude keys still load, as `claude_cli`. Mixing them with `[provider]`, unknown kinds or keys, and a `[loop]` table in a run-once config are refused.
- Consent is per kind: a flat-rate provider needs only `allow_model_upload`.
- The Claude adapter and `preflight_cli_with_cancel` read settings through `config.claude()`; preflight is a no-op for other kinds.
- The supervisor reads spending limits through a private `limits()` helper (replaced by the billing policy in Task 4).
- `Secrets::anthropic_api_key()` is now `provider_key()`.

## Notes

- Plan corrected in the same PR (Task 2, Step 7 note).
- No provider key is logged or put in Debug output; `Secrets` stays non-Debug.
