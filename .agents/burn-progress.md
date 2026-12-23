# Hardening progress

Branch `burn/hardening`, started from `main` at afee5b4 on 22 Dec 2026. The first two rounds reached `main` in #14. The third (bugs 35 to 68, 24 Dec) started from `main` at 6a34cab and is not pushed. Times are IST.

## Done

1. Unit tests for every module in `src/`. The crate is now a library plus a thin `main.rs`, and `clock.rs` holds a `Clock` trait, so tests can move the time.
2. `tests/jobs.rs` starts real jobs and checks stall, finish and fail detection with a fake clock, plus ssh, EC2, git and Kaggle through stand-in tools. `tests/cli.rs` drives the real binary.
3. Property tests (proptest) for the parsers, the store, overlapping checks, quoting and stall timing.
4. Clippy pedantic notes worth fixing.
5. Fuzz target: not done, because `cargo-fuzz` is not installed. `cargo-llvm-cov` is not installed either, so coverage comes from `-C instrument-coverage` and the system `llvm-cov`: 98.60% of lines, inline tests included (97.79% at the start of the third round).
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
| 35 | Pressing Enter on an ssh job in the panel failed when the remote login shell is fish | 1695b9e | 020f704 |
| 36 | The panel could not follow an ssh log whose name starts with a dash | 2204408 | dd97069 |
| 37 | A job started with a script of many lines filled the panel | 666b9c5 | dcc239c |
| 38 | After 200 jobs the panel never showed new ones, even stalled | d5de6af | 7dfc6cb |
| 39 | The panel cut long paths, hosts and ids, then used them: another file opened, or a job could not be removed | 4531acd | 59a90af |
| 40 | Opening a branch with half a surrogate pair in its name threw | 5548fe7 | 4d7ddf5 |
| 41 | The panel cut a label inside an emoji | 070c704 | 13bc6eb |
| 42 | A save that succeeded could report an error, and `run` then stopped the job it had saved | 6577f24 | 22336d9 |
| 43 | With a shared ssh connection, an expired AWS login read "Connection closed" | 426c3ff | c01e68e |
| 44 | A `RemoteCommand` in the ssh config failed every check | 1fe4c8b | d4aaaef |
| 45 | A check opened the tunnels in the ssh config, and could fail because of them | 63f0eb5 | 5e8e936 |
| 46 | An expired password or account on an ssh host read "run aws login" | 999efe4 | 4111114 |
| 47 | An ssh log whose name starts with a dash was always unknown | 382acf8 | edb4921 |
| 48 | The columns of a tab-separated log line ran together (from f729d15) | ebbb949 | cedde03 |
| 49 | A lone bell on the last line emptied the detail | 2161ae1 | cedde03 |
| 50 | Git, Kaggle and EC2 details kept escape codes, and some had no length limit | 94aeccd | cf52901 |
| 51 | Terminal titles, links and cut escapes left junk in the detail | ff40e9f | 6d520a9 |
| 52 | A progress bar that clears itself left no detail | f3e57a3 | 1662bab |
| 53 | The suspend clock wavered by a second and each rise added up, so stalls came late | 8d390ee | 7add252 |
| 54 | Out-of-range numbers in jobs.json crashed a check in debug builds | 3b43491 | c3bd90b |
| 55 | A process a probe left behind, holding its output, held up the whole check | fb6d781 | 83783d7 |
| 56 | An interrupted read ended a probe's output early | 60dfd2a | 4fddeed |
| 57 | After 64 KiB of stderr the real error was lost (from f729d15) | 6ac3505 | 3202f4e |
| 58 | Any probe that exited 127 read "ssh not found" | f3367f0 | dfd9407 |
| 59 | With stderr closed or full, a check panicked and lost the notifications it had claimed | 6cb6161 | 2051eb8 |
| 60 | Under a parent that ignores SIGCHLD, remote jobs stayed unknown | 200aad5 | 49a66d8 |
| 61 | In listings, a broken escape hid the text after it, and bidi overrides reordered it | a674916 | eacbb3f |
| 62 | Names and errors were printed with raw escape codes | 591ca3d | fa294ce |
| 63 | A Kaggle message with a NUL was never announced, and retried forever | 591ca3d | fa294ce |
| 64 | Options a command ignores were accepted: `run --host box` ran locally | f40ff9c | ff447ca |
| 65 | A command that ignores TERM ran on unwatched when its job could not be saved | 989b5e2 | d9c45f6 |
| 66 | A `kaggle` file on PATH that cannot run was chosen | cbb5416 | 2b12970 |
| 67 | A deleted or rotated log made its job stall early, counted from the job's start | 209e161 | 246be79 |
| 68 | Tabs and new lines were dropped from listings, joining words (from f729d15) | 3543aad | 8ecd4e8 |

Fragile tests fixed on the way: one waited forever on a full disk (a32acdc), two failed when a script ran the suite with `&` (a495d97, b9c7057), and two could leave a loop running (1b8eea5).

Expectations changed in the third round: the exact ssh options and the panel's ssh command; `terminal_text` now turns a tab or new line into a space; and the property for a job without a log, which had pinned bug 67. `add ec2 --stall` and `add kaggle --stall` are now refused, because those kinds never stall.

## Last check

24 Dec 2026, 04:00: 189 unit, 46 CLI and 34 real-job tests pass in debug and release, with none ignored, and the 18 panel tests pass. 200 runs of the test binaries, five at a time, showed no flakes. Each failing test of the third round was run at its own commit and failed there.

One CLI test failed once in the first coverage run of the third round, just after `/tmp` had hit its disk quota. Its name was not kept, and it never came back. The quota is the likely cause, but that is unproven.

## Next

- A check killed between claiming a notification and sending it loses that notification (reproduced with `kill -9`). Marking each alert unsent when it is claimed, and clearing it once shown, would fix it, but overlapping checks could then send one twice. Needs a decision.
- Install `cargo-fuzz` (it also needs a nightly toolchain) if a fuzz target is wanted. Good first targets: `probe::evaluate` and `probe::last_line`.
- macOS hosts over ssh probably never worked: the probe uses `stat -c`, which BSD `stat` lacks. Falling back to `stat -L -f %m` should fix it. Needs a Mac to check.
- Nothing here ran under dash, busybox, zsh or csh. The kill fix was measured with bash as `sh`.
- From reading only, not tested: over 64 KiB of login text before the ssh marker loses the answer; `record` skips the Kaggle download when marking a notification unsent fails; a `<` in a log line may be read as markup by some notification daemons; an ssh client older than 7.6 may reject `RemoteCommand=none`.
- A log dated in the future delays a stall until the clock catches up. A test pins that it does stall in the end.
- `cargo fmt --check` is not clean, and was not on `main`: there is no `rustfmt.toml`. The code is close to `max_width = 120, use_small_heuristics = "Max"`. Committing that file and one formatting pass would make the check useful.
