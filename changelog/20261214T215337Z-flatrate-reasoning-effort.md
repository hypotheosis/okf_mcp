# Flat-rate provider: optional `reasoning_effort`, and reasoning tokens in the unfinished-reply line

## Added
- `[provider] reasoning_effort` for `openai_compatible_flatrate`: optional `low`, `medium` or
  `high` (`config::ReasoningEffort`), sent as the request body's `reasoning_effort`. Absent
  (the default) sends no such field, so existing configs send exactly what they did.
- The `provider reply not finished` warn line (`okf_maintenance::provider`) gains
  `reasoning_tokens`, read from `usage.completion_tokens_details.reasoning_tokens` (0 when the
  provider does not report it).
- Tests: the three values parse and anything else is refused; the field is sent only when set;
  the reasoning-token count is logged, including when the details are missing.

## Changed
- `OpenAiCompatibleAdapter::build` takes the `FlatrateConfig` instead of its fields (it stays
  under five parameters); test constructor `loopback_config` builds from a full config.
- `docs/operations.md` (provider table and the unfinished-reply line) and
  `examples/maintenance/config-flatrate.toml` (a commented example) describe the key.

## Notes
- Staging live check 3 (okf-maintenance 0.42.2, glm-5.3 through a flat-rate gateway) failed with
  `finish_reason="length" completion_tokens=32000` on a packet of about 21k characters. Toy
  probes showed the gateway honors `reasoning_effort: "low"` (14 reasoning tokens against 191
  without it). The next check runs with `reasoning_effort = "low"`, and the new count says
  whether reasoning was what used up the budget.
