# Deadbeat

Catches your deadbeat jobs.

![Deadbeat's panel in the Omarchy bar](docs/screenshot.png)

You (or an agent) start a training run, an export or a loop, walk away, and
come back hours later to ask "is it stuck?". Deadbeat answers before you ask.
It sends a desktop notification when a job **stalls** (its log or branch goes
quiet), finishes, fails or ends, and a small panel in the
[Omarchy](https://omarchy.org) bar shows every job at a glance.

It's two parts in one repository:

- **`deadbeat`**, a small Rust command-line tool, and a user timer that runs
  `deadbeat check` every five minutes. This part does all the watching and
  notifying, with or without a desktop.
- **The bar plugin** (`manifest.json`, `Panel.qml`), which shows the jobs. It
  reads what the tool writes and never probes anything itself.

## What it watches

| Kind | Started with | Stalled when |
|---|---|---|
| A local command | `deadbeat run --name N -- COMMAND...` | its log is quiet for `--stall` minutes (20) |
| A log on an ssh host | `deadbeat add ssh --name N --host H --log PATH [--pid PID]` | the log is quiet for `--stall` minutes (20) |
| An EC2 instance | `deadbeat add ec2 --name N --instance ID [--region R]` | never; it ends when the instance stops |
| A branch a loop pushes to | `deadbeat add git --name N --repo OWNER/REPO --branch B` | no new commit for `--stall` minutes (180), counted from when you add it at the earliest |
| A Kaggle kernel run | `deadbeat add kaggle --name N --kernel OWNER/SLUG [--output DIR]` | never; it is done on complete, failed on error or cancel |

`deadbeat run` starts the command in its own session, so it survives the
terminal or agent that started it, and records the exit code beside its log
in `~/.local/state/deadbeat/logs/`. Time the machine spends suspended does not count
towards a local job's stall, since the job is frozen too. Remote checks use your own `ssh`, `aws`,
`gh` and `kaggle`, each with a 60-second limit.

An EC2 instance that terminates stays `ended` after AWS forgets it, about an
hour later. A Kaggle kernel counts as running while it is queued or running.
With `--output DIR`, deadbeat fetches the kernel's output into `DIR` once the
run completes or fails (a failed run's output holds its log), as a job of its
own, so you hear when the download finishes too. If that job cannot start, say
because `DIR` is on a disk that is not mounted, each later check tries again
while the run stays complete or failed. Deadbeat finds the `kaggle`
CLI on the PATH or in `./.venv/bin/` when you add the job, or takes
`--kaggle PATH`, and uses the sign-in that CLI already has.
The downloader does not pass Kaggle's forced-overwrite option, so existing
files with matching names in `DIR` are left alone or reported as conflicts.

Notifications go through `notify-send`, so Do Not Disturb silences them like
any other app's. When one cannot be shown, say before the desktop has started,
each later check tries it again for as long as the job stays in that state.
You are also told once when a job could not be checked for 30 minutes (its host
is gone, or a sign-in has expired), and when `jobs.json` is damaged, since then
nothing is watched.

A finished local or ssh job is final and is not checked again, so you can delete
its log or switch off its host. An instance that starts again or a kernel that
runs again is followed as before.

The timer's journal (`journalctl --user -u deadbeat`) logs each one it sends
or fails to send.

## Install

Build and install the tool as an Arch package, then start its timer. The steps
check out the release by its full commit, since a tag can be moved, and build
nothing if that fails. To update, run the same steps for the new version:

```sh
git clone https://github.com/TheMridul/deadbeat deadbeat-0.4.3 &&
cd deadbeat-0.4.3 && git checkout --detach 40cf7e636603c8af777e8e9bd242f48b3007a39b &&
test "$(git rev-parse HEAD)" = 40cf7e636603c8af777e8e9bd242f48b3007a39b &&
cd pkgbuild && makepkg -si
systemctl --user enable --now deadbeat.timer
deadbeat skill install    # teaches coding agents to use it
```

Then add the bar plugin on Omarchy:

```sh
omarchy plugin add https://github.com/TheMridul/deadbeat.git --enable
```

The plugin needs `deadbeat` 0.4.3 or newer; without it, the panel shows no
jobs, only how to install it. By default the icon hides when there are no jobs.

## Remove

```sh
omarchy plugin remove io.github.themridul.deadbeat
systemctl --user disable --now deadbeat.timer
sudo pacman -R deadbeat
rm -r ~/.local/state/deadbeat ~/.agents/skills/deadbeat    # jobs, logs and the skill
```

Removing stops the watching only; jobs that `deadbeat run` started keep
running.

## Commands

Every command takes `--json`, exits 0 or 1, and writes errors to stderr.

```sh
deadbeat run --name "stage 3" --stall 30 -- python3 train.py --stage 3
deadbeat add git --name "agent loop" --repo me/lab --branch agent-loop
deadbeat add kaggle --name "T4 training" --kernel me/train --output kaggle_out/train
deadbeat check --json     # probe everything now and notify
deadbeat list --json      # last known state, no probing
deadbeat remove ID        # stop watching; the job keeps running
```

To stop a local job, use the pid printed or saved with it:

```sh
kill PID        # asks the job to stop and lets it save and exit
kill -9 -- -PID # stops the whole process group, including descendants
```

`kill -9 PID` cannot propagate SIGKILL to a command that the printed timeout
process started: it often leaves the command running unwatched. Use
`kill -9 -- -PID` to signal the whole process group. `kill PID` stays the
graceful option and lets the command save and exit.

Process-group killing also works on macOS. Descendants need to belong to the
job's session for `-- -PID` to reach them.

## The panel

Click the bar icon, or bind `omarchy-shell deadbeat toggle` to a key. It
shows a count while jobs run, and turns red when one stalls or fails.
Click **Clear finished** to dismiss all done, failed and ended jobs, including
those beyond the ten visible rows. **Undo (U)** restores them for four seconds.
Running, stalled and unknown jobs stay in the list; clearing keeps job logs.

| Key | Action |
|---|---|
| Space | Check every job now |
| J / K or Down / Up | Select a job |
| Enter or click | Follow its log in a terminal, or open its GitHub, AWS or Kaggle page |
| X / Delete | Stop watching it (U undoes, for a few seconds) |
| Esc | Close |

When [`aws-session`](https://github.com/TheMridul/dotfiles) is on the PATH,
the panel also shows how long the `aws login` session has left, because hosts
behind SSM and every AWS check stop working when it ends.

## Agents

`deadbeat skill install` puts a skill in `~/.agents/skills/deadbeat/` that
tells coding agents to start long jobs with `deadbeat run` instead of `nohup`,
and to read `deadbeat check --json` instead of polling.

## Develop

```sh
cargo test               # the tool
node --test tests/       # the plugin's model
omarchy plugin validate .
```

Needs Rust 1.89 or newer. The plugin follows Omarchy's theme and language
(English and Hindi so far; add a file to `i18n/` for more).
