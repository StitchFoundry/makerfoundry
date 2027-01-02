# 2027-01-02: nightly maintenance (full refund after a partial refund)

- Done: queue empty; 525 tests passed, then three more times, no flaky test. Added DB tests: an admin's full refund of a sale already partly refunded in the Dashboard, untaxed and taxed, takes back only the rest. Tests only.
- Next: merge the open fix PRs (#227, #213, #244); drop the RUSTSEC-2026-0459 audit ignore by 2027-01-11 (#245).
