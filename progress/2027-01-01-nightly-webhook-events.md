# 2027-01-01: nightly maintenance (odd signed webhook events)

- Done: queue empty; 524 tests passed three times, no flaky test. Added one test: signed but odd Stripe events change nothing, and a partial refund is capped at what was paid.
- Next: merge the open fix PRs; drop the RUSTSEC-2026-0459 audit ignore by 2027-01-11.
