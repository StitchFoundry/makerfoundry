# 2026-12-08 nightly sweep

- Done: `cargo xtask ci` green on main; cargo audit flagged serde_json 1.0.154 (RUSTSEC-2026-0649, -0650: stack overflow on deeply nested untrusted JSON); Cargo.lock bumped to 1.0.157, audit clean, CI green. GitHub API unreachable from the sweep (repo moved to StitchFoundry/makerfoundry), so no triage, issues or PR this run.
- Next: open the PR for this branch; re-point the nightly sweep at StitchFoundry/makerfoundry; check the yanked pin-project-lite 0.2.17.
