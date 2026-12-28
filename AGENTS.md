# dots

[README.md](README.md) describes the manager and its commands, and [the contract](docs/contract.md) what 0.6 promises.

Run all the Rust tests with `cargo test --locked -- --test-threads 1`, since the library tests' terminal and signal fixtures must not overlap, or a focused set with `cargo test --locked FILTER -- --test-threads 1`, using the Rust toolchain that `mise.toml` pins (`mise exec -- cargo ...` when mise is not activated).
`dots test` is different: it runs a configuration's own `tests/run`, not this repository's tests.

## Waiting for CI

Wait on an event or the run's status instead of fetching the job list repeatedly, and read job details only when a run has failed or finished.
GitHub sometimes cancels macOS jobs before giving them a runner.
The `ci` summary marks those jobs "no runner assigned" and links to them.
When nothing else failed, `.github/workflows/rerun-unassigned.yml` reruns the failed jobs of a `CI` run, at most three times, so wait for that first.
It leaves `Release` runs, outdated pull request commits and real failures alone.
If you rerun by hand, wait for the attempt to finish and rerun only its failed jobs, so that successful ones are kept.
Before rerunning a release, check what it already published.

## Code Review Rules

When reviewing a pull request, read [REVIEW.md](REVIEW.md) first and follow it.
