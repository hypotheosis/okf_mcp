# Issue 1455: cite the AWS source for the ElastiCache Serverless TLS statement

Date: 2026-12-10T04:05:00Z

README.md and docs/operations.md say ElastiCache Serverless needs TLS (use a
`rediss://` URL). The claims audit (CLM-3208) could not check that from the
repository. This change adds a link to the AWS page that states it. No wording
changed; only the link was added.

Source: https://docs.aws.amazon.com/AmazonElastiCache/latest/dg/WhatIs.corecomponents.html
("How ElastiCache works"), fetched 2026-12-10:

- "ElastiCache Serverless runs Valkey, Memcached, or Redis OSS in cluster mode
  and is only compatible with clients that support TLS."
- "Security: Serverless always encrypts data in transit and at rest."

Where the link was added:

- README.md, the `mode = "cluster"` sentence.
- docs/operations.md, the `mode = "cluster"` bullet in the Redis settings.
- docs/operations.md, "TLS and AUTH", first bullet.

The README's "accepts only TLS" is a paraphrase of AWS's "only compatible with
clients that support TLS"; it is left as written. No code changed.
