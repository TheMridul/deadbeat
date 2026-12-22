# Hardening progress

Branch `burn/hardening`, started from `main` at afee5b4 on 22 Dec 2026. Never pushed. Times are IST.

## Done

1. Unit tests for every module in `src/`. The crate is now a library plus a thin `main.rs`, and `clock.rs` holds a `Clock` trait, so tests can move the time.
2. `tests/jobs.rs` starts real jobs and checks stall, finish and fail detection with a fake clock, plus ssh, EC2, git and Kaggle through stand-in tools. `tests/cli.rs` drives the real binary.
3. Property tests (proptest) for the parsers, the store, overlapping checks, quoting and stall timing.
4. Clippy pedantic notes worth fixing.
5. Fuzz target: not done, because `cargo-fuzz` is not installed. `cargo-llvm-cov` is not installed either, so coverage comes from `-C instrument-coverage` and the system `llvm-cov`: 98.98% of lines, inline tests included.
6. Mutation check: about 490 one-line breaks by hand across `src/`. Each survivor that changes real behaviour got a test; the rest change nothing visible or cannot be tested here.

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
| 25 | An ssh job stayed unknown (exit 127) when the remote login shell is fish | 426a68a | 91024a4 |
| 26 | A remote process that had ended but was not reaped (a zombie) counted as running | 716fd9d | 5410463 |
| 27 | A remote progress bar with no newlines was sent whole at every check | 89918e0 | 56687db |
| 28 | A long line cut inside a character began with junk | fdf10d7 | a37420c |
| 29 | A local log dated 1970 counted as running forever (the local side of 6) | 586a97b | 604fcda |
| 30 | A probe that ignored TERM and was killed read "Exited with code 255", not "Timed out" | 733240e | 2d6b293 |
| 31 | `--pid 0` and negative pids were accepted, and the pid was never checked | d4b34cb | 2214a06 |
| 32 | An empty `--branch` or `--region` was accepted | 4b96d72 | 1201e7c |
| 33 | Extra words were ignored: `remove A B` removed only A, `run --name my job` named it "my" | 3be6926 | edda0c5 |
| 34 | `kill PID` right after `deadbeat run` could be lost and the command ran on (17 of 900 kills before, 0 of 900 after) | 6d5d3d0 | e8bf504 |

Fragile tests fixed on the way: one waited forever on a full disk (a32acdc), two failed when a script ran the suite with `&` (a495d97, b9c7057), and two could leave a loop running (1b8eea5).

## Last check

23 Dec 2026, 04:14: 153 unit, 37 CLI and 22 real-job tests pass in debug and release, with none ignored. 10 debug and 10 release runs of the suite showed no flakes. The 8 panel tests pass.

## Next

- Install `cargo-fuzz` (it also needs a nightly toolchain) if a fuzz target is wanted. Good first targets: `probe::evaluate` and `probe::last_line`.
- macOS hosts over ssh probably never worked: the probe uses `stat -c`, which BSD `stat` lacks. Falling back to `stat -L -f %m` should fix it. Needs a Mac to check.
- `kill -9 PID` still leaves the command running until it ends by itself, because SIGKILL cannot be passed on. `kill -9 -- -PID` stops everything.
- Nothing here ran under dash, busybox, zsh or csh. The kill fix was measured with bash as `sh`.
- `cargo fmt --check` is not clean, and was not on `main`: there is no `rustfmt.toml`. The code is close to `max_width = 120, use_small_heuristics = "Max"`. Committing that file and one formatting pass would make the check useful.
- Extra words after `help` and `version`, and options that do not apply to a command (`run --host h`), are still accepted.
