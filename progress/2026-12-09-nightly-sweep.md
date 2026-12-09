# 2026-12-09 nightly sweep

- `cargo xtask ci` green on main; cargo audit flagged serde_json 1.0.154 (RUSTSEC-2026-0649, -0650, -0659, published 2026-12-06); bumped to 1.0.157 in Cargo.lock only, gate green again. Repo has moved to StitchFoundry/makerfoundry, so no issues, PR or triage could be done from this session.
- Next: open the PR for this branch on the new repo; point the nightly sweep's source at StitchFoundry/makerfoundry; triage any needs-triage issues there.
