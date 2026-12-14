# M22 Task 6: the OpenAI-compatible adapter (issue #1322)

## Changed

- New `src/investigator/openai.rs`: `OpenAiCompatibleAdapter`, an `Inference` for `openai_compatible_flatrate`. One `chat/completions` POST per item with a Bearer key and strict `json_schema` output.
- Only the validated HTTPS base URL from the config is used (`provider_url`); redirects, proxies and client retries are off. The reply body is capped at 1 MiB, the prompt at 128 KiB, and every request has a connect and a total timeout.
- 429 and 5xx retry up to 3 attempts (2 s, 4 s, or `Retry-After` capped at 60 s); then `ProviderBusy`. Other non-200 statuses and redirects map to `ProviderHttp`, `finish_reason` other than `stop` to `Truncated`, an oversize, non-JSON or empty reply to `ProviderReply`.
- Cancellation wins at the lock, the request and each retry wait. `deadline()` covers every attempt and wait.
- `PROCESS_LOCK` in `claude.rs` is now `pub(crate) static INFERENCE_LOCK`, shared by both adapters.
- The adapter is not `Debug`; no key, prompt or reply body reaches an error or log line.

## Tests

- `openai_tests.rs`: strict request and usage mapping, failure codes, busy retries on paused time, cancellation, deadline. All against a local axum stub; no real provider.

## Notes

- Plan corrected in the same PR (Task 6 note, lock name).
