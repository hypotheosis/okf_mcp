# M23 task 2: signed attachment tokens (issue #1370)

## Added
- `src/attachments/token.rs`: stateless transfer tokens, `base64url(claims || tag)`, where `claims` is compact JSON with a signed `purpose` (`upload` or `download`), the grant fields and `exp`, and `tag` is HMAC-SHA256 (`ring::hmac`) of the claims bytes. The tag is checked (in constant time) before the claims are parsed.
- `SigningKey` (`load`, `from_bytes`, `mint`, `verify_upload`, `verify_download`), `Grant`, `UploadGrant`, `DownloadGrant`, `TokenRejected`, and the `UPLOAD_LIFETIME` (10 minutes) and `DOWNLOAD_LIFETIME` (5 minutes) constants.
- Tests: `tokens_round_trip_before_expiry`, `any_byte_change_is_rejected`, `rejected_from_expiry_on`, `wrong_purpose_is_rejected`, `foreign_key_is_rejected`, `short_keys_are_refused`, `rejection_never_logs_the_token`.

## Changed
- `src/attachments/mod.rs` declares `pub mod token`.
- The plan's Task 2 carries a dated correction note for the shipped API shape.

## Notes
- Nothing calls the module yet (Task 8 mints upload tokens, Task 10 redeems and mints download tokens), and nothing reads `token_signing_key_file` at startup yet, so behaviour with `[attachments]` absent or disabled is unchanged.
- Every failure is one `TokenRejected`; the reason (a fixed phrase) is logged at DEBUG and never includes the token.
- A short key (under 32 bytes) is refused with a message naming `attachments.token_signing_key_file` and suggesting `openssl rand 32`.
