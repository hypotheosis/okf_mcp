# Issue #699: the docs say mail delivery is at-least-once, not "two workers never send the same mail"

## Cause

`docs/operations.md` (the Replicas list and the Mail section) said two
workers never send the same mail, and the module doc of `src/mail/queue.rs`
said two workers never take the same job. `FOR UPDATE SKIP LOCKED` only keeps
two workers from fetching one job in normal operation. A try whose acceptance
was unconfirmed (a provider timeout after it took the mail) or unrecorded
(the job was sent but not marked done) is sent again: a timeout is retried,
possibly on another replica, and a job held by a worker that is gone is taken
back by another replica after the orphan timeout. PR #697 corrected the same
sentence for feedback.

## Change

- `docs/operations.md`: the mail worker bullet in the Replicas list says
  replicas "do not normally" send the same mail at once and that delivery is
  at-least-once; the Mail section gains a "Delivery is at-least-once"
  paragraph in the wording of the Feedback section.
- `src/mail/queue.rs`: step 2 of the module doc says the same. No code
  changed.

## What the code does and does not do

None of the three providers (Postmark, SES, SMTP) sets an idempotency key
or a stable de-duplication header or Message-ID: the request bodies carry the message
(`src/mail/postmark.rs`, `ses.rs`, `smtp.rs`), and a try builds each request
anew. Unlike feedback (which sends its row id as `feedback_id`), a duplicate
mail has nothing fixed the provider could de-duplicate on. The docs say so and
no more.
