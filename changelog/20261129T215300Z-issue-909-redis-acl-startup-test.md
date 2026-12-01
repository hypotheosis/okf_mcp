# Issue #909: test the start-up Redis ACL check end to end

## Cause

PR #908 (issue #832) added `shared::limits::check`, which `App::load_with_metrics`
runs right after it connects to Redis. Its unit tests call `check` directly, and
the `/healthz` test sets the degraded flag by hand. The `it` test servers hand
the app an already connected `Redis` (`App::load_with_redis`), so none of them
ran the start-up call. Removing it would have left every test green.

## Change

- `tests/redis_acl_startup.rs` (a `[[test]]` target of its own, because
  `App::load_with_metrics` reads the Redis URL from the process environment):
  1. creates a Redis user with the production ACL string (no `+time`) and loads
     the app through `App::load_with_metrics`;
  2. asserts the start-up error is logged (captured with a thread-local
     `tracing` subscriber around the load) and that `/healthz` is 200 with
     `"rate_limits": "degraded"`;
  3. grants `+time` to that user, sends `POST /signin/forgot` (a request through
     a shared limiter) and asserts `/healthz` now reports `"shared"`. The flag is
     set by the limiter call itself, so no waiting is needed.
- `tests/support/redis.rs`: `PRODUCTION_ACL` moved here from the `limits.rs` test
  module, so both use one copy; new `TestRedis::grant` adds ACL rules to a user.
- `README.md` and `tests/it.rs` name the new binary beside the other three.

## Checks

Mutation: removing the `shared::limits::check` call from `App::load_with_metrics`
turns the new test red; see the PR for the evidence.
