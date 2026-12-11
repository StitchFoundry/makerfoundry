# 2026-12-11 nightly sweep

- Done: `cargo xtask ci` green on main (DB tests not run, no local Postgres). `cargo audit` flagged serde_json 1.0.154 (RUSTSEC-2026-0649, -0650, -0659); Cargo.lock bumped to 1.0.157, app tests green, audit clean apart from the known dev-only rustix warning. Issues weren't triaged: the GitHub API no longer reaches SiteSentrix/makerfoundry (the repo now lives at StitchFoundry/makerfoundry).
- Next: 1) open the PR for this branch; 2) point the nightly sweep at StitchFoundry/makerfoundry; 3) run the triage and findings parts there.
