# Hardening progress

Branch `burn/hardening`, started from `main` at afee5b4 on 22 Dec 2026. Never pushed. Times are IST.

## Done

1. Unit tests for every module in `src/`. The crate is now a library plus a thin `main.rs`, and `clock.rs` holds a `Clock` trait, so tests can move the time.
2. `tests/jobs.rs` starts real jobs and checks stall, finish and fail detection with a fake clock, plus ssh, EC2, git and Kaggle through stand-in tools. `tests/cli.rs` drives the real binary.
3. Property tests (proptest) for the parsers, the store, overlapping checks, quoting and stall timing.
4. Clippy pedantic notes worth fixing.
5. Fuzz target: not done, because `cargo-fuzz` is not installed. Coverage: not measured, because `cargo-llvm-cov` is not installed.

Clippy pedantic notes left on purpose: `must_use_candidate` and `missing_errors_doc` (the library is not a public API), casts of seconds to `i64` (cannot overflow in practice), `evaluate` two lines over the length limit, `needless_pass_by_value` on two small helpers, `similar_names` in one test.

## Bugs found and fixed

Each has a failing test in its own commit, then the fix.

| # | Bug | Test | Fix |
|---|---|---|---|
| 1 | A log with NUL bytes (truncated while the job writes) never got its notification | 0502054 | 259f894 |
| 2 | Colon-style colours and `tput sgr0` left junk in the detail | 90fa120 | f24b4d6 |
| 3 | An ssh job stayed unknown when `.bashrc` prints text without a newline | 7f8e9b6 | 0240f12 |
| 4 | A branch name with `#` or `%` was requested wrongly from GitHub | 481befb | e56f1e3 |
| 5 | Backslashes in commit subjects were doubled | 9378a24 | afa0305 |
| 6 | A remote log dated 1970 counted as running forever | 7da8dfd | eff4cf9 |
| 7 | Sleep from before a clock correction still counted after a new write | acc18d4 | 1f14895 |
| 8 | An absurd remote time overflowed (a panic in debug builds) | b073e43 | 135185a |
| 9 | Each failed save, as on a full disk, left a temporary file behind | b9fa5f1 | 71e894e |
| 10 | After the clock was set back, jobs went silent until it caught up | bb2ad85 | 7987781 |
| 11 | A quick job checked with a slow host could be announced twice | 6cd8903 | 00fd7db |
| 12 | A notification that failed during an overlapping failed check was never retried | 6af444b | cc967c6 |
| 13 | A job that ended between two checks in one second was announced twice | 0455849 | 930aa15 |
| 14 | A command with `log` or `exitf` in its environment saw deadbeat's values | a536e92 | 96d4d27 |
| 15 | With a relative `DEADBEAT_STATE_DIR`, Kaggle output was never downloaded | bbfdfcd, ea3c0e6 | 3b7f7e8 |
| 16 | An empty `DEADBEAT_SKILL_DIR` installed the skill into the current directory | 3a61993 | ca1ef44 |
| 17 | Paths that are not UTF-8 panicked, or were saved wrong | 4ad296a | c00c480 |
| 18 | `run --name ""` made a job with no name | 0db8b3e | e7e922b |
| 19 | `add git` accepted a URL, which can never be checked | edd252a | a63a532 |
| 20 | Output to a closed pipe or full disk panicked | a227da7 | 0a618d3 |
| 21 | An argument that is not UTF-8 panicked | b41bbeb | 87c3a5f |
| 22 | An empty `HOME` meant the current directory | b41bbeb | e3c91c6 |
| 23 | A job checked as it ended could show an old last line | afed52e | 96f2bbf |
| 24 | `kill PID`, with the pid `deadbeat run` prints, left the command running unwatched | 332821e | d934b80 |

## Last check

22 Dec 2026, 22:53: 131 unit, 31 CLI and 17 real-job tests pass in debug and release, with none ignored. 10 debug and 10 release runs of the suite showed no flakes. The 8 panel tests pass.

## Next

- Install `cargo-fuzz` and `cargo-llvm-cov` if a fuzz target and a coverage figure are wanted. Good first fuzz targets: `probe::evaluate` and `probe::last_line`.
- `kill PID` within a few milliseconds of `deadbeat run` can be lost on dash (5 of 900 tries by the worker); the job then keeps running and stays watched. `kill -9 PID` still leaves the command running.
- The ssh probe's script fails (exit 127) when the remote login shell is fish. Running it through `sh -c` would fix it.
- A probe that ignores TERM and is killed after 70 s probably reads "Exited with code 255" rather than "Timed out" (from reading the code, not run).
- `--pid 0`, negative pids, `--branch ""`, `--region ""` and extra words after `remove ID` are accepted without a word.
- Remote zombie processes count as alive, and a remote log that uses only carriage returns is sent whole at each check.
