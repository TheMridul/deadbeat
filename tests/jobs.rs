//! Real background jobs, checked with a clock that only the tests move.
//!
//! Each job is a small shell that does what its test tells it to, so nothing
//! here waits for time to pass: the clock is moved instead, and a line the job
//! writes is dated by that clock.

use std::cell::Cell;
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use deadbeat::check;
use deadbeat::cli;
use deadbeat::clock::{Clock, System};
use deadbeat::probe;
use deadbeat::store::{Job, Store};
use proptest::prelude::*;
use serde_json::Value;

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// What a worker runs: each line it is sent is an order, or else a line for
/// its log. When the test process goes away, however it goes, so does the
/// other end of the pipe, and the worker exits.
const WORKER: &str = r#"
while read -r order; do
  case $order in
    "exit "*) exit "${order#exit }" ;;
    "die "*) kill -s "${order#die }" $$ ;;
    *) printf '%s\n' "$order" ;;
  esac
done <"$0"
"#;

/// Stand-ins for every program deadbeat calls, so no test can reach a real
/// host, account or desktop. The remote ones answer only the question they
/// expect, from files the test writes to replies/, and fail like the real
/// ones where there is no such file.
const TOOLS: [(&str, &str); 5] = [
    ("notify-send", r#"IFS='|'; printf '%s\n' "$*" >>"$replies/notified""#),
    // The host is a directory, and its shell is ours.
    (
        "ssh",
        r#"while [ "$1" != -- ]; do shift; done
if [ -d "$replies/$2" ]; then HOME="$replies/$2" exec sh -c "$3"; fi
echo "ssh: connect to host $2 port 22: Connection refused" >&2; exit 255"#,
    ),
    (
        "aws",
        r#"case "$*" in
  "ec2 describe-instances --instance-ids i-0abc "*" --region ap-south-1") cat "$replies/aws" && exit ;;
esac
echo "Your session has expired. Please reauthenticate using 'aws login'." >&2; exit 255"#,
    ),
    // The reply file holds when the commit was made, in epoch seconds, and its message.
    (
        "gh",
        r#"case "$*" in "api repos/me/lab/commits/agent-loop "*)
  read -r at message <"$replies/gh" && printf '%s\t%s\n' "$(date -u -d "@$at" +%FT%TZ)" "$message" && exit ;;
esac
echo "gh: Not Found (HTTP 404)" >&2; exit 1"#,
    ),
    (
        "kaggle",
        r#"case "$*" in
  "kernels status me/train") cat "$replies/kaggle" && exit ;;
  "kernels output me/train -p "*) echo "to $5 from $PWD" && exit ;;
esac
echo "Connection reset by peer" >&2; exit 1"#,
    ),
];

struct FakeClock {
    now: AtomicI64,
    asleep: AtomicI64,
}

impl FakeClock {
    fn pass(&self, seconds: i64) {
        self.now.fetch_add(seconds, Relaxed);
    }

    /// The lid is closed: time passes, and the machine misses it.
    fn suspend(&self, seconds: i64) {
        self.pass(seconds);
        self.asleep.fetch_add(seconds, Relaxed);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> i64 {
        self.now.load(Relaxed)
    }

    fn asleep(&self) -> i64 {
        self.asleep.load(Relaxed)
    }
}

/// A machine of its own for one test: a state directory, a clock, and the
/// stand-in tools.
struct Machine {
    dir: tempfile::TempDir,
    store: Store,
    clock: FakeClock,
    /// how many notifications `deadbeat_check` has already returned
    seen: Cell<usize>,
}

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("bin")).unwrap();
        fs::create_dir(dir.path().join("replies")).unwrap();
        for (name, body) in TOOLS {
            // Written by another process. If this one held the script open for
            // writing while a second test's thread forked, that child would
            // hold it too, and running the script would fail with "Text file busy".
            let mut writer = Command::new("sh")
                .args(["-c", r#"cat >"$0" && chmod +x "$0""#])
                .arg(dir.path().join("bin").join(name))
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            // Each also notes its stdin and its library path.
            let script = format!(
                r#"#!/bin/sh
replies=$(dirname "$0")/../replies
echo "$(readlink /proc/self/fd/0) $LD_LIBRARY_PATH" >"$replies/{name}.given"
{body}
"#
            );
            writer.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
            assert!(writer.wait().unwrap().success());
        }
        Machine {
            store: Store::new(dir.path().join("state")),
            // It has slept before any job started, which must never matter.
            clock: FakeClock { now: System.now().into(), asleep: (7 * HOUR).into() },
            seen: Cell::new(0),
            dir,
        }
    }

    /// Starts a worker as a job that stalls after 20 minutes.
    fn start(&self, name: &str) -> Worker<'_> {
        self.start_with_stall(name, 20)
    }

    fn start_with_stall(&self, name: &str, stall: i64) -> Worker<'_> {
        let (orders, command) = self.worker_command(name);
        let worker = self.launch(name, stall, &command, Some(orders));
        worker.wait_for_log();
        worker.date_log(self.clock.now());
        worker
    }

    /// Starts any command as a job.
    fn launch(&self, name: &str, stall: i64, command: &[String], orders: Option<File>) -> Worker<'_> {
        let job = cli::start(&self.store, name, command, self.dir.path(), stall, &self.clock).unwrap();
        Worker { machine: self, job, orders }
    }

    /// Starts a worker the way a user does, with the real `deadbeat run`. That
    /// this returns at all shows the job does not hold on to the output of the
    /// command that started it.
    fn deadbeat_run(&self, name: &str) -> Worker<'_> {
        let (orders, command) = self.worker_command(name);
        let mut args = vec!["run", "--name", name, "--json", "--"];
        args.extend(command.iter().map(String::as_str));
        let job = serde_json::from_value(self.deadbeat(&args)).unwrap();
        let worker = Worker { machine: self, job, orders: Some(orders) };
        worker.wait_for_log();
        worker
    }

    /// The command for a new worker, and the pipe that takes its orders.
    fn worker_command(&self, name: &str) -> (File, Vec<String>) {
        let pipe = self.dir.path().join(format!("{name}.orders"));
        let path = CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo only reads the path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        // Open for reading too, or this would wait for the worker to open it.
        let orders = File::options().read(true).write(true).open(&pipe).unwrap();
        (orders, ["sh", "-c", WORKER, pipe.to_str().unwrap()].map(String::from).to_vec())
    }

    /// Checks every job, all but the notifying, and returns what it would
    /// announce, as "name state".
    fn check(&self) -> Vec<String> {
        let results = check::probe_all(self.store.read().unwrap(), &self.clock);
        self.save(&results)
    }

    fn save(&self, results: &[Job]) -> Vec<String> {
        let announce = |stored: &mut Vec<Job>| {
            check::merge(stored, results, self.clock.now());
            let owed = stored.iter_mut().filter(|job| check::is_owed(job));
            owed.map(|job| format!("{} {}", job.name, std::mem::take(&mut job.unsent))).collect()
        };
        self.store.update(announce).unwrap()
    }

    fn job(&self, name: &str) -> Job {
        self.store.read().unwrap().into_iter().find(|job| job.name == name).unwrap()
    }

    fn state(&self, name: &str) -> String {
        self.job(name).state
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_deadbeat"));
        command
            .args(args)
            .current_dir(self.dir.path())
            .env_clear()
            .env("HOME", self.dir.path())
            .env("DEADBEAT_STATE_DIR", self.dir.path().join("state"))
            .env("PATH", format!("{}:/usr/bin:/bin", self.dir.path().join("bin").display()))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .stdin(Stdio::null());
        command
    }

    fn deadbeat(&self, args: &[&str]) -> Value {
        let output = self.command(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Runs the real `deadbeat check` and returns the notifications it sent.
    fn deadbeat_check(&self) -> Vec<String> {
        self.deadbeat(&["check", "--json"]);
        self.new_notifications()
    }

    fn new_notifications(&self) -> Vec<String> {
        let all = fs::read_to_string(self.reply("notified")).unwrap_or_default();
        let new: Vec<String> = all.lines().skip(self.seen.get()).map(String::from).collect();
        self.seen.set(self.seen.get() + new.len());
        new
    }

    fn reply(&self, name: &str) -> PathBuf {
        self.dir.path().join("replies").join(name)
    }

    fn set_reply(&self, name: &str, text: &str) {
        fs::write(self.reply(name), text).unwrap();
    }
}

/// How the stand-in notify-send logs a call.
fn notification(urgency: &str, title: &str, detail: &str) -> String {
    format!("-a|Deadbeat|-i|deadbeat|-u|{urgency}|--|{title}|{detail}")
}

/// A running job that does what it is told. Dropping it kills the job, also
/// when its test fails.
struct Worker<'a> {
    machine: &'a Machine,
    job: Job,
    orders: Option<File>,
}

impl Worker<'_> {
    fn order(&self, line: &str) {
        self.orders.as_ref().unwrap().write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    /// Writes a line to its log, at the time the clock shows.
    fn says(&self, line: &str) {
        let size = || fs::metadata(self.job.text("log")).unwrap().len();
        let expected = size() + line.len() as u64 + 1;
        self.order(line);
        wait_until("the worker writes its line", || size() >= expected);
        self.date_log(self.machine.clock.now());
    }

    fn exits(&self, code: u8) {
        self.order(&format!("exit {code}"));
        self.wait_for_end();
    }

    fn dies_from(&self, signal: &str) {
        self.order(&format!("die {signal}"));
        self.wait_for_end();
    }

    fn is_killed_from_outside(&self) {
        self.signal_session(libc::SIGKILL);
        self.wait_for_end();
    }

    fn state(&self) -> String {
        self.machine.state(&self.job.name)
    }

    fn detail(&self) -> String {
        self.machine.job(&self.job.name).detail
    }

    fn log_mtime(&self) -> i64 {
        probe::mtime(self.job.text("log")).unwrap()
    }

    fn date_log(&self, at: i64) {
        date_file(self.job.text("log"), at);
    }

    fn wait_for_log(&self) {
        wait_until("the job creates its log", || probe::mtime(self.job.text("log")).is_some());
    }

    fn is_alive(&self) -> bool {
        let ticks = probe::start_ticks(self.job.number("pid"));
        !ticks.is_empty() && ticks == self.job.text("ticks")
    }

    fn wait_for_end(&self) {
        wait_until("the job ends", || !self.is_alive());
    }

    fn signal_session(&self, signal: i32) {
        signal_group(self.job.number("pid"), signal);
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        let pid = self.job.number("pid");
        // Unless the pid is someone else's by now. When only the job's shell
        // is gone, its group still holds whatever it left running.
        if self.is_alive() || probe::start_ticks(pid).is_empty() {
            self.signal_session(libc::SIGKILL);
        }
        if self.is_alive() {
            // Should a job ever share its starter's session, it has no group
            // of its own to kill, and the wait below would never end.
            // SAFETY: kill has no memory effects.
            unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), libc::SIGKILL) };
        }
        // Reaps a job this process started; for any other it returns at once.
        // SAFETY: a null status pointer is allowed.
        unsafe { libc::waitpid(libc::pid_t::try_from(pid).unwrap(), std::ptr::null_mut(), 0) };
    }
}

/// A plain child process, killed when dropped.
struct Process(Child);

impl Process {
    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.end();
    }
}

fn signal_group(leader: i64, signal: i32) {
    // 0 and 1 would signal this test's own group, or everything.
    assert!(leader > 1);
    // SAFETY: kill has no memory effects.
    unsafe { libc::kill(-libc::pid_t::try_from(leader).unwrap(), signal) };
}

fn date_file(path: impl AsRef<std::path::Path>, at: i64) {
    let time = UNIX_EPOCH + Duration::from_secs(at.try_into().unwrap());
    File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
}

/// Waits for a real process to do something it is already doing.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "gave up waiting until {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

const NOTHING: [&str; 0] = [];

#[test]
fn a_quiet_job_stalls_just_after_its_stall_time_and_is_announced_once_per_stall() {
    let machine = Machine::new();
    let train = machine.start("train");
    train.says("epoch 1");
    assert_eq!(machine.check(), NOTHING);

    machine.clock.pass(20 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");
    machine.clock.pass(1);
    assert_eq!(machine.check(), ["train stalled"]);
    assert_eq!((train.state(), train.detail()), ("stalled".into(), "epoch 1".into()));

    // Still the same stall an hour and a day later.
    machine.clock.pass(HOUR);
    assert_eq!(machine.check(), NOTHING);
    machine.clock.pass(DAY);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "stalled");

    train.says("epoch 2");
    assert_eq!(machine.check(), NOTHING);
    assert_eq!((train.state(), train.detail()), ("running".into(), "epoch 2".into()));
    machine.clock.pass(20 * MINUTE + 1);
    assert_eq!(machine.check(), ["train stalled"]);
}

#[test]
fn a_job_that_keeps_writing_never_stalls() {
    let machine = Machine::new();
    let train = machine.start("train");
    for epoch in 0..100 {
        train.says(&format!("epoch {epoch}"));
        machine.clock.pass(20 * MINUTE);
        assert_eq!(machine.check(), NOTHING);
        assert_eq!(train.state(), "running");
    }
    // Nor when nobody checked for a year, as long as it wrote just before.
    machine.clock.pass(365 * DAY);
    train.says("epoch 100");
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");
}

#[test]
fn a_job_that_never_writes_stalls_counted_from_its_start() {
    let machine = Machine::new();
    let (orders, command) = machine.worker_command("silent");
    let silent = machine.launch("silent", 20, &command, Some(orders));
    silent.wait_for_log();
    // The log's own date this time: the shell creates it as the job starts.
    let started = silent.log_mtime();
    assert!((0..=20).contains(&(started - silent.job.created)), "{started} {}", silent.job.created);

    machine.clock.now.store(started + 20 * MINUTE, Relaxed);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!((silent.state(), silent.detail()), ("running".into(), String::new()));
    machine.clock.pass(1);
    assert_eq!(machine.check(), ["silent stalled"]);
}

#[test]
fn how_a_command_ends_decides_between_done_and_failed() {
    let machine = Machine::new();
    let ends = |name: &str, end: &dyn Fn(&Worker)| {
        let worker = machine.start(name);
        worker.says("step 1");
        worker.says("step 2");
        end(&worker);
        let announced = machine.check();
        assert_eq!(announced, [format!("{name} {}", worker.state())]);
        assert_eq!(machine.check(), NOTHING);
        (worker.state(), worker.detail())
    };
    let failed = |detail: &str| ("failed".to_string(), detail.to_string());

    assert_eq!(ends("exits with 0", &|w| w.exits(0)), ("done".into(), "step 2".into()));
    assert_eq!(ends("exits with 3", &|w| w.exits(3)), failed("Exit code 3: step 2"));
    // What the kernel's out-of-memory killer does to a training run.
    assert_eq!(ends("dies from SIGKILL", &|w| w.dies_from("KILL")), failed("Exit code 137: step 2"));
    assert_eq!(ends("dies from SIGTERM", &|w| w.dies_from("TERM")), failed("Exit code 143: step 2"));
    // The shell that would have written the code is killed along with it.
    let killed = ends("killed from outside", &|w| w.is_killed_from_outside());
    assert_eq!(killed, failed("Stopped without an exit code"));
}

#[test]
fn a_command_that_does_not_exist_is_failed_with_127() {
    let machine = Machine::new();
    let typo = machine.launch("typo", 20, &["deadbeat-no-such-tool".to_string()], None);
    typo.wait_for_end();
    assert_eq!(machine.check(), ["typo failed"]);
    // The wording is the shell's, and shells differ.
    let detail = typo.detail();
    assert!(detail.starts_with("Exit code 127: "), "{detail}");
    assert!(detail.contains("deadbeat-no-such-tool") && detail.contains("not found"), "{detail}");
}

#[test]
fn a_stalled_job_that_then_ends_is_announced_as_that() {
    let machine = Machine::new();
    let (export, train, eval) = (machine.start("export"), machine.start("train"), machine.start("eval"));
    machine.clock.pass(HOUR);
    assert_eq!(machine.check(), ["export stalled", "train stalled", "eval stalled"]);

    export.exits(0);
    train.exits(1);
    eval.is_killed_from_outside();
    assert_eq!(machine.check(), ["export done", "train failed", "eval failed"]);
    machine.clock.pass(DAY);
    assert_eq!(machine.check(), NOTHING);
}

#[test]
fn time_spent_suspended_does_not_count_towards_a_stall_but_time_after_it_does() {
    let machine = Machine::new();
    let train = machine.start("train");
    train.says("epoch 1");
    machine.clock.pass(5 * MINUTE);
    assert_eq!(machine.check(), NOTHING);

    // Two naps, with a check between them: 15 awake minutes in 10 hours.
    machine.clock.suspend(8 * HOUR);
    machine.clock.pass(5 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    machine.clock.suspend(2 * HOUR);
    machine.clock.pass(5 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");

    machine.clock.pass(5 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    machine.clock.pass(1);
    assert_eq!(machine.check(), ["train stalled"]);

    // A nap neither ends a stall nor makes a second one.
    machine.clock.suspend(8 * HOUR);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "stalled");

    // After a new line, the old naps no longer count for anything.
    train.says("epoch 2");
    assert_eq!(machine.check(), NOTHING);
    machine.clock.pass(20 * MINUTE + 1);
    assert_eq!(machine.check(), ["train stalled"]);
}

#[test]
fn jobs_in_different_states_do_not_affect_each_other() {
    let machine = Machine::new();
    let quiet = machine.start("quiet");
    let patient = machine.start_with_stall("patient", 600);
    let finished = machine.start("finished");
    let broken = machine.start("broken");
    let killed = machine.start("killed");
    let busy = machine.start("busy");
    assert_eq!(machine.check(), NOTHING);

    machine.clock.pass(HOUR);
    busy.says("row 9000");
    finished.exits(0);
    broken.exits(2);
    killed.is_killed_from_outside();
    // Started an hour after the others, so its own silence has only begun.
    let late = machine.start("late");
    assert_eq!(machine.check(), ["quiet stalled", "finished done", "broken failed", "killed failed"]);
    let states = [&quiet, &patient, &finished, &broken, &killed, &busy, &late].map(Worker::state);
    assert_eq!(states, ["stalled", "running", "done", "failed", "failed", "running", "running"]);

    machine.clock.pass(10 * MINUTE);
    quiet.says("back");
    assert_eq!(machine.check(), NOTHING);
    machine.clock.pass(11 * MINUTE);
    assert_eq!(machine.check(), ["busy stalled", "late stalled"]);
    let states = [&quiet, &patient, &finished, &broken, &killed].map(Worker::state);
    assert_eq!(states, ["running", "running", "done", "failed", "failed"]);
}

#[test]
fn a_job_that_ends_between_two_checks_in_one_second_is_announced_once() {
    let machine = Machine::new();
    let export = machine.start("export");
    // The timer's check sees the job running and is then held up, say by a
    // slow ssh probe. The panel's check sees it done and saves first.
    let timer = check::probe_all(machine.store.read().unwrap(), &machine.clock);
    export.exits(0);
    let panel = check::probe_all(machine.store.read().unwrap(), &machine.clock);
    assert_eq!(machine.save(&panel), ["export done"]);
    assert_eq!(machine.save(&timer), NOTHING);

    machine.clock.pass(5 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
}

#[test]
fn a_job_whose_log_is_deleted_is_still_followed_to_its_end() {
    let machine = Machine::new();
    let train = machine.start("train");
    train.says("epoch 1");
    fs::remove_file(train.job.text("log")).unwrap();
    assert_eq!(machine.check(), NOTHING);
    // What it writes now goes to a file without a name.
    train.order("epoch 2");
    train.exits(3);
    assert_eq!(machine.check(), ["train failed"]);
    assert_eq!(train.detail(), "Exit code 3");
}

#[test]
fn a_log_that_is_deleted_does_not_make_its_job_stall_early() {
    let machine = Machine::new();
    let train = machine.start("train");
    machine.clock.pass(5 * HOUR);
    train.says("epoch 40");
    assert_eq!(machine.check(), NOTHING);

    // Someone tidies up, or logrotate renames it. The job wrote a minute ago.
    machine.clock.pass(MINUTE);
    fs::remove_file(train.job.text("log")).unwrap();
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");
    machine.clock.pass(19 * MINUTE + 1);
    assert_eq!(machine.check(), ["train stalled"]);
}

#[test]
fn a_log_that_is_copied_and_emptied_goes_on() {
    let machine = Machine::new();
    let train = machine.start("train");
    train.says("epoch 1");
    machine.clock.pass(15 * MINUTE);
    // logrotate's copytruncate. The job goes on writing where it was, which
    // leaves a gap of NULs before its next line.
    File::options().write(true).open(train.job.text("log")).unwrap().set_len(0).unwrap();
    train.date_log(machine.clock.now());
    assert_eq!(machine.check(), NOTHING);
    assert_eq!((train.state(), train.detail()), ("running".into(), String::new()));

    train.says("epoch 2");
    assert_eq!(fs::read(train.job.text("log")).unwrap(), b"\0\0\0\0\0\0\0\0epoch 2\n");
    machine.clock.pass(20 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!((train.state(), train.detail()), ("running".into(), "epoch 2".into()));
    machine.clock.pass(1);
    assert_eq!(machine.check(), ["train stalled"]);
}

#[test]
fn a_log_dated_in_the_future_delays_a_stall_but_does_not_prevent_it() {
    let machine = Machine::new();
    let train = machine.start("train");
    // Written while the clock was an hour fast, and then the job hung.
    train.date_log(machine.clock.now() + HOUR);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");
    machine.clock.pass(HOUR + 20 * MINUTE + 1);
    assert_eq!(machine.check(), ["train stalled"]);
    machine.clock.pass(DAY);
    assert_eq!(machine.check(), NOTHING);

    // One that goes on writing is right again with its next line.
    let eval = machine.start("eval");
    eval.date_log(machine.clock.now() + 365 * DAY);
    assert_eq!(machine.check(), NOTHING);
    eval.says("back on time");
    machine.clock.pass(20 * MINUTE + 1);
    assert_eq!(machine.check(), ["eval stalled"]);
}

#[test]
fn a_job_that_comes_back_before_a_suspend_gets_its_whole_stall_time_again() {
    let machine = Machine::new();
    let train = machine.start("train");
    machine.clock.pass(21 * MINUTE);
    assert_eq!(machine.check(), ["train stalled"]);

    // The new line and the nap both come between two checks.
    train.says("epoch 2");
    machine.clock.pass(5 * MINUTE);
    machine.clock.suspend(8 * HOUR);
    machine.clock.pass(5 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");
    machine.clock.suspend(8 * HOUR);
    machine.clock.pass(10 * MINUTE);
    assert_eq!(machine.check(), NOTHING);
    machine.clock.pass(1);
    assert_eq!(machine.check(), ["train stalled"]);
}

#[test]
fn many_jobs_with_every_kind_of_end_are_each_announced_once() {
    let machine = Machine::new();
    let jobs: Vec<Worker> = (0..30).map(|n| machine.start(&format!("job{n}"))).collect();
    assert_eq!(machine.check(), NOTHING);

    machine.clock.pass(21 * MINUTE);
    let mut expected = Vec::new();
    for (n, job) in jobs.iter().enumerate() {
        let state = match n % 5 {
            0 => {
                job.says("still here");
                continue;
            }
            1 => "stalled",
            2 => {
                job.exits(0);
                "done"
            }
            3 => {
                job.dies_from("KILL");
                "failed"
            }
            _ => {
                job.is_killed_from_outside();
                "failed"
            }
        };
        expected.push(format!("job{n} {state}"));
    }
    assert_eq!(machine.check(), expected);
    assert_eq!(machine.check(), NOTHING);
    for (n, job) in jobs.iter().enumerate() {
        let expected = ["still here", "", "", "Exit code 137", "Stopped without an exit code"][n % 5];
        assert_eq!(job.detail(), expected, "job{n}");
    }
}

#[test]
fn a_job_removed_or_added_during_a_check_is_left_as_it_is() {
    let machine = Machine::new();
    let (train, export) = (machine.start("train"), machine.start("export"));
    train.exits(0);
    export.exits(0);
    let results = check::probe_all(machine.store.read().unwrap(), &machine.clock);
    // The probes are done. Before their results are saved, one job goes and another comes.
    machine.deadbeat(&["remove", &train.job.id, "--json"]);
    let late = machine.start("late");
    assert_eq!(machine.save(&results), ["export done"]);
    let names: Vec<String> = machine.store.read().unwrap().into_iter().map(|job| job.name).collect();
    assert_eq!(names, ["export", "late"]);
    assert_eq!((late.state(), machine.job("late").checked), ("running".into(), 0));
    assert_eq!(machine.check(), NOTHING);
}

#[test]
fn a_very_large_log_is_read_only_at_its_end() {
    let machine = Machine::new();
    let (orders, worker) = machine.worker_command("train");
    // A hole of 64 GiB: reading it all would take minutes and more memory than there is.
    let script = r#"dd if=/dev/null bs=1M seek=65536 count=0 2>/dev/null; echo "epoch 1"; exec sh -c "$1" "$0""#;
    let command = ["sh", "-c", script, worker.last().unwrap(), WORKER].map(String::from);
    let train = machine.launch("train", 20, &command, Some(orders));
    wait_until("the job writes past the hole", || fs::metadata(train.job.text("log")).is_ok_and(|log| log.len() > 1 << 36));
    assert_eq!(machine.check(), NOTHING);
    assert_eq!((train.state(), train.detail()), ("running".into(), "epoch 1".into()));
    train.says("epoch 2");
    train.exits(1);
    assert_eq!(machine.check(), ["train failed"]);
    assert_eq!(train.detail(), "Exit code 1: epoch 2");
}

#[test]
fn a_job_whose_log_directory_is_deleted_is_over_when_it_ends() {
    let machine = Machine::new();
    let (train, export) = (machine.start("train"), machine.start("export"));
    fs::remove_dir_all(machine.store.log_dir()).unwrap();
    // With nowhere to write its exit code, how it ended is lost.
    train.exits(0);
    assert_eq!(machine.check(), ["train failed"]);
    assert_eq!(train.detail(), "Stopped without an exit code");
    // That check made the directory again, in time for the other job.
    export.exits(0);
    assert_eq!(machine.check(), ["export done"]);
}

#[test]
fn a_command_that_leaves_something_running_is_done_when_it_ends_itself() {
    let machine = Machine::new();
    let command = ["sh", "-c", "sleep 300 & echo $!"].map(String::from);
    let server = machine.launch("server", 20, &command, None);
    server.wait_for_end();
    assert_eq!(machine.check(), ["server done"]);
    // It keeps the log open, and nobody stops it.
    let left: i64 = server.detail().parse().unwrap();
    assert_ne!(probe::start_ticks(left), "");
    machine.clock.pass(DAY);
    assert_eq!(machine.check(), NOTHING);
}

#[test]
fn jobs_started_while_checks_run_are_all_kept_and_announced_once() {
    let machine = Machine::new();
    let names: Vec<String> = (0..8).map(|n| format!("job{n}")).collect();
    let commands = names.iter().flat_map(|name| [vec!["run", "--name", name, "--", "true"], vec!["check"]]);
    let running: Vec<_> = commands
        .map(|args| Process(machine.command(&args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()))
        .collect();
    for mut command in running {
        assert!(command.0.wait().unwrap().success());
    }
    for job in machine.store.read().unwrap() {
        // No ticks: it had ended before they were read.
        let ticks = job.text("ticks");
        wait_until("the job ends", || ticks.is_empty() || probe::start_ticks(job.number("pid")) != ticks);
    }
    machine.deadbeat_check();
    let sent = fs::read_to_string(machine.reply("notified")).unwrap();
    let mut sent: Vec<&str> = sent.lines().collect();
    sent.sort_unstable();
    let expected: Vec<String> = names.iter().map(|name| notification("normal", &format!("{name} is done"), "")).collect();
    assert_eq!(sent, expected);
}

/// What `kill -s SIGNAL PID` does with the pid that `deadbeat run` prints.
fn signal_pid(worker: &Worker, signal: i32) {
    let pid = libc::pid_t::try_from(worker.job.number("pid")).unwrap();
    assert!(pid > 1);
    // SAFETY: kill has no memory effects.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

fn log_of(worker: &Worker) -> String {
    fs::read_to_string(worker.job.text("log")).unwrap_or_default()
}

#[test]
fn killing_the_pid_of_a_job_stops_its_command() {
    let machine = Machine::new();
    for (name, signal, code) in [("term", libc::SIGTERM, 143), ("int", libc::SIGINT, 130), ("hup", libc::SIGHUP, 129)] {
        // A script that runs the tests with & ignores SIGINT in them, and nohup
        // SIGHUP, and a job would inherit that.
        // SAFETY: the default action runs no code of ours.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
        let command = ["sh", "-c", "echo $$; exec sleep 300"].map(String::from);
        let job = machine.launch(name, 20, &command, None);
        wait_until("the command says its pid", || log_of(&job).ends_with('\n'));
        let command_pid: i64 = log_of(&job).trim().parse().unwrap();
        signal_pid(&job, signal);
        job.wait_for_end();
        assert_eq!(probe::start_ticks(command_pid), "", "{name}: the command still runs");
        assert_eq!(machine.check(), [format!("{name} failed")]);
        // The shell may have a word to say about the signal, but it has the code.
        assert!(job.detail().starts_with(&format!("Exit code {code}: ")), "{name}: {}", job.detail());
    }
}

#[test]
fn killing_the_saved_pid_with_sigkill_leaves_the_command_running() {
    let machine = Machine::new();
    let command = ["sh", "-c", "echo $$; exec sleep 300"].map(String::from);
    let job = machine.launch("kill9", 20, &command, None);
    wait_until("the command says its pid", || log_of(&job).ends_with('\n'));
    let command_pid: i64 = log_of(&job).trim().parse().unwrap();

    signal_pid(&job, libc::SIGKILL);
    wait_until("the saved pid ends", || probe::start_ticks(job.job.number("pid")).is_empty());
    let command_alive = !probe::start_ticks(command_pid).is_empty();
    let reported = machine.check();
    let state = job.state();
    println!(
        "kill9 before: saved_pid_alive=false command_alive={command_alive} reported={reported:?} state={state}"
    );

    assert!(command_alive, "the command unexpectedly died");
    assert_eq!(reported, ["kill9 failed"]);
    assert_eq!(state, "failed");

    // The test owns both PIDs. Clean up the orphan only at the end.
    assert!(command_pid > 1);
    // SAFETY: this PID was printed by the command this test started.
    unsafe { libc::kill(command_pid as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn a_job_told_to_stop_is_not_over_until_its_command_is() {
    let machine = Machine::new();
    let (orders, worker) = machine.worker_command("train");
    // Saves its work when told to stop, for as long as the test likes.
    let script = r#"trap 'echo saving; read -r _ <"$0"; echo saved; exit 0' TERM
echo ready; while :; do sleep 0.01; done"#;
    let command = ["sh", "-c", script, worker.last().unwrap()].map(String::from);
    let train = machine.launch("train", 20, &command, Some(orders));
    wait_until("the command is ready", || log_of(&train).contains("ready\n"));
    signal_pid(&train, libc::SIGTERM);
    wait_until("the command starts to save", || log_of(&train).contains("saving\n"));
    assert_eq!(machine.check(), NOTHING);
    assert_eq!(train.state(), "running");

    train.order("saved");
    train.wait_for_end();
    assert_eq!(machine.check(), ["train done"]);
    assert_eq!(train.detail(), "saved");
}

#[test]
fn a_job_outlives_the_session_that_started_it() {
    let machine = Machine::new();
    let (orders, command) = machine.worker_command("train");
    // A shell that starts the job and stays open, as a terminal or an agent does.
    let run = machine.command(&[]);
    let mut shell = Command::new("sh");
    shell.args(["-c", r#""$@"; sleep 600"#, "terminal"]).arg(run.get_program());
    shell.args(["run", "--name", "train", "--json", "--"]).args(command);
    shell.env_clear().envs(run.get_envs().filter_map(|(key, value)| Some((key, value?))));
    let shell = shell.current_dir(machine.dir.path()).stdout(Stdio::piped()).process_group(0).spawn().unwrap();
    let mut shell = Process(shell);
    let mut line = String::new();
    BufReader::new(shell.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let train = Worker { machine: &machine, job: serde_json::from_str(&line).unwrap(), orders: Some(orders) };
    train.wait_for_log();

    signal_group(shell.0.id().into(), libc::SIGKILL);
    shell.end();
    train.says("still here");
    machine.deadbeat_check();
    assert_eq!((train.state(), train.detail()), ("running".into(), "still here".into()));
    train.exits(0);
    machine.deadbeat_check();
    assert_eq!(train.state(), "done");
}

#[test]
fn a_full_check_notifies_once_for_each_job_that_stalled_finished_or_failed() {
    let machine = Machine::new();
    let [busy, quiet, finished, broken] =
        ["busy", "quiet", "finished", "broken"].map(|name| machine.deadbeat_run(name));
    for worker in [&busy, &quiet, &finished, &broken] {
        worker.says("--- step 1");
    }
    assert_eq!(machine.deadbeat_check(), NOTHING);

    quiet.date_log(System.now() - 21 * MINUTE);
    finished.exits(0);
    broken.exits(3);
    let expected = [
        notification("critical", "quiet has stalled", "--- step 1"),
        notification("normal", "finished is done", "--- step 1"),
        notification("critical", "broken failed", "Exit code 3: --- step 1"),
    ];
    assert_eq!(machine.deadbeat_check(), expected);
    assert_eq!(machine.deadbeat_check(), NOTHING);

    quiet.exits(0);
    assert_eq!(machine.deadbeat_check(), [notification("normal", "quiet is done", "--- step 1")]);
    assert_eq!(busy.state(), "running");
}

#[test]
fn checks_that_run_at_the_same_time_send_each_notification_once() {
    let machine = Machine::new();
    let [quiet, finished] = ["quiet", "finished"].map(|name| machine.deadbeat_run(name));
    quiet.date_log(System.now() - HOUR);
    finished.exits(0);
    let checks: Vec<_> = (0..6)
        .map(|_| Process(machine.command(&["check"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()))
        .collect();
    for mut check in checks {
        assert!(check.0.wait().unwrap().success());
    }
    let mut sent = machine.new_notifications();
    sent.sort();
    let expected =
        [notification("critical", "quiet has stalled", ""), notification("normal", "finished is done", "")];
    assert_eq!(sent, expected);
}

/// Adds one job of each remote kind, all of them well: an ssh host "box" with
/// a log, an instance, a branch and a kernel. Returns the process on the host.
fn watch_remote_jobs(machine: &Machine) -> Process {
    let training = Process(Command::new("sleep").arg("600").spawn().unwrap());
    fs::create_dir(machine.reply("box")).unwrap();
    machine.set_reply("box/run.log", "epoch 3\n");
    machine.set_reply("aws", r#"{"state":"running","launch":"2026-11-09T02:00:00+00:00","lifecycle":"spot"}"#);
    machine.set_reply("gh", &format!("{} Add the loader\n", System.now() - HOUR));
    machine.set_reply("kaggle", "me/train has status \"KernelWorkerStatus.RUNNING\"\n");

    let pid = training.0.id().to_string();
    for job in [
        &["ssh", "--name", "host", "--host", "box", "--log", "~/run.log", "--pid", &pid][..],
        &["ec2", "--name", "instance", "--instance", "i-0abc", "--region", "ap-south-1"],
        &["git", "--name", "loop", "--repo", "me/lab", "--branch", "agent-loop"],
        &["kaggle", "--name", "kernel", "--kernel", "me/train"],
    ] {
        machine.deadbeat(&[&["add"], job, &["--json"]].concat());
    }
    training
}

fn states_and_details<const N: usize>(machine: &Machine, names: [&str; N]) -> [String; N] {
    names.map(|name| machine.job(name)).map(|job| format!("{}: {}", job.state, job.detail))
}

const REMOTE: [&str; 4] = ["host", "instance", "loop", "kernel"];

#[test]
fn remote_jobs_are_followed_from_running_to_their_end() {
    let machine = Machine::new();
    let mut training = watch_remote_jobs(&machine);
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!(
        states_and_details(&machine, REMOTE),
        ["running: epoch 3", "running: Running (spot)", "running: Add the loader", "running: Running"]
    );

    date_file(machine.reply("box/run.log"), System.now() - 21 * MINUTE);
    machine.set_reply("aws", r#"{"state":"terminated","reason":"User initiated"}"#);
    machine.set_reply("gh", &format!("{} Add the loader\n", System.now() - 4 * HOUR));
    machine.set_reply("kaggle", "me/train has status \"KernelWorkerStatus.COMPLETE\"\n");
    // The loop has been watched for as long as it has been quiet.
    machine.store.update(|jobs| jobs.iter_mut().for_each(|job| job.created -= 4 * HOUR)).unwrap();
    let expected = [
        notification("critical", "host has stalled", "epoch 3"),
        notification("normal", "instance has ended", "terminated: User initiated"),
        notification("critical", "loop has stalled", "Add the loader"),
        notification("normal", "kernel is done", "Complete"),
    ];
    assert_eq!(machine.deadbeat_check(), expected);
    assert_eq!(machine.deadbeat_check(), NOTHING);

    // The host's process ends, AWS forgets the instance, and the loop pushes.
    training.end();
    machine.set_reply("aws", "null\n");
    machine.set_reply("gh", &format!("{} Fix the loader\n", System.now()));
    assert_eq!(machine.deadbeat_check(), [notification("normal", "host has ended", "epoch 3")]);
    assert_eq!(
        states_and_details(&machine, REMOTE),
        ["ended: epoch 3", "ended: terminated: User initiated", "running: Fix the loader", "done: Complete"]
    );
}

#[test]
fn a_probe_that_fails_is_unknown_and_leaves_the_other_jobs_alone() {
    let machine = Machine::new();
    let _training = watch_remote_jobs(&machine);
    let export = machine.deadbeat_run("export");
    date_file(machine.reply("box/run.log"), System.now() - HOUR);
    assert_eq!(machine.deadbeat_check(), [notification("critical", "host has stalled", "epoch 3")]);
    let last_seen = machine.job("host").activity;

    // The host goes down. The rest are checked and announced as ever.
    fs::rename(machine.reply("box"), machine.reply("unplugged")).unwrap();
    machine.set_reply("kaggle", "me/train has status \"KernelWorkerStatus.COMPLETE\"\n");
    export.exits(0);
    let expected = [notification("normal", "kernel is done", "Complete"), notification("normal", "export is done", "")];
    assert_eq!(machine.deadbeat_check(), expected);
    assert_eq!(
        states_and_details(&machine, REMOTE),
        [
            "unknown: ssh: connect to host box port 22: Connection refused",
            "running: Running (spot)",
            "running: Add the loader",
            "done: Complete"
        ]
    );
    assert_eq!(machine.job("host").activity, last_seen);

    // Every remote probe fails at once: nothing to announce, and what has
    // finished stays so.
    for name in ["aws", "gh", "kaggle"] {
        fs::remove_file(machine.reply(name)).unwrap();
    }
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!(REMOTE.map(|name| machine.state(name)), ["unknown", "unknown", "unknown", "done"]);
    assert_eq!(machine.job("instance").detail, "AWS session ended; run aws login");
    assert_eq!(export.state(), "done");

    // The host is back, in the stall that was announced before it went.
    fs::rename(machine.reply("unplugged"), machine.reply("box")).unwrap();
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!(machine.state("host"), "stalled");
}

/// Runs the real `deadbeat check` and returns what it said on stderr.
fn check_and_listen(command: &mut Command) -> String {
    let output = command.output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{said}");
    said
}

#[test]
fn without_notify_send_a_notification_waits_until_there_is_one() {
    let machine = Machine::new();
    let train = machine.deadbeat_run("train");
    train.says("epoch 9");
    train.exits(0);
    // A path with nothing on it: a local job needs no other program.
    let nowhere = machine.dir.path().join("nowhere");
    for _ in 0..2 {
        let said = check_and_listen(machine.command(&["check"]).env("PATH", &nowhere));
        assert!(said.contains("cannot run notify-send ("), "{said}");
        assert!(said.contains("for \"train is done\"; will retry"), "{said}");
        let job = machine.job("train");
        assert_eq!((job.state.as_str(), job.unsent.as_str()), ("done", "done"));
    }
    assert_eq!(machine.deadbeat_check(), [notification("normal", "train is done", "epoch 9")]);
    assert_eq!(machine.job("train").unsent, "");
    assert_eq!(machine.deadbeat_check(), NOTHING);
}

/// Watches the stand-in kernel, which has just completed, in this state
/// directory, with its output to go to `output` if that is given.
fn watch_finished_kernel(machine: &Machine, state: &OsStr, output: Option<&str>) {
    machine.set_reply("kaggle", "me/train has status \"KernelWorkerStatus.COMPLETE\"\n");
    let mut add = machine.command(&["add", "kaggle", "--name", "kernel", "--kernel", "me/train"]);
    add.args(output.iter().flat_map(|output| ["--output", *output]));
    assert!(add.env("DEADBEAT_STATE_DIR", state).stdout(Stdio::null()).status().unwrap().success());
}

#[test]
fn the_output_of_a_finished_kernel_is_fetched_by_a_job_of_its_own() {
    let machine = Machine::new();
    // Neither directory exists yet.
    let output = machine.dir.path().join("runs/today");
    let output = output.to_str().unwrap();
    watch_finished_kernel(&machine, machine.dir.path().join("state").as_os_str(), Some(output));
    assert_eq!(machine.deadbeat_check(), [notification("normal", "kernel is done", "Complete")]);

    let download = Worker { machine: &machine, job: machine.job("kernel output"), orders: None };
    // A big download says nothing for a long time.
    assert_eq!((download.job.kind.as_str(), download.job.stall_minutes), ("local", 60));
    download.wait_for_end();
    let expected = format!("to {output} from {output}");
    assert_eq!(machine.deadbeat_check(), [notification("normal", "kernel output is done", &expected)]);
    assert_eq!(machine.store.read().unwrap().len(), 2);
}

#[test]
fn a_check_keeps_its_stdin_and_a_leaked_library_path_to_itself() {
    let machine = Machine::new();
    watch_finished_kernel(&machine, machine.dir.path().join("state").as_os_str(), None);
    // As in a shell loop that reads a list: a probe must not eat the rest.
    machine.set_reply("list", "one\ntwo\n");
    let mut check = machine.command(&["check"]);
    // An AppImage's libraries break the desktop's own notify-send.
    check.stdin(File::open(machine.reply("list")).unwrap()).env("LD_LIBRARY_PATH", "/nonexistent");
    check_and_listen(&mut check);
    let given = |tool: &str| fs::read_to_string(machine.reply(&format!("{tool}.given"))).unwrap();
    assert_eq!(given("kaggle"), "/dev/null /nonexistent\n");
    assert_eq!(given("notify-send"), "/dev/null \n");
}

#[test]
fn output_with_nowhere_to_go_is_reported_and_holds_up_nothing_else() {
    let machine = Machine::new();
    let state = machine.dir.path().join("state");
    // A file where the directory has to be.
    machine.set_reply("taken", "mine");
    let output = machine.reply("taken").join("out");
    let output = output.to_str().unwrap();
    watch_finished_kernel(&machine, state.as_os_str(), Some(output));
    let export = machine.deadbeat_run("export");
    export.exits(0);

    let said = check_and_listen(&mut machine.command(&["check"]));
    let expected = format!("deadbeat: cannot fetch the output of kernel: cannot create {output}: ");
    assert!(said.contains(&expected), "{said}");
    let expected = [notification("normal", "kernel is done", "Complete"), notification("normal", "export is done", "")];
    assert_eq!(machine.new_notifications(), expected);
    assert_eq!(states_and_details(&machine, ["kernel", "export"]), ["done: Complete", "done: "]);

    // No download is left behind. The next check tries again, and announces
    // nothing twice.
    assert_eq!(machine.store.read().unwrap().len(), 2);
    let said = check_and_listen(&mut machine.command(&["check"]));
    assert!(said.contains("deadbeat: cannot fetch the output of kernel: "), "{said}");
    assert_eq!(machine.new_notifications(), NOTHING);
}

/// A kernel that has completed and been announced, but whose output could not
/// be fetched because a file is where its directory has to be.
fn watch_kernel_with_output_blocked(machine: &Machine) {
    machine.set_reply("taken", "mine");
    let output = machine.reply("taken").join("out");
    watch_finished_kernel(machine, machine.dir.path().join("state").as_os_str(), Some(output.to_str().unwrap()));
    assert_eq!(machine.deadbeat_check(), [notification("normal", "kernel is done", "Complete")]);
    assert_eq!(names(machine), ["kernel"]);
}

fn names(machine: &Machine) -> Vec<String> {
    machine.store.read().unwrap().into_iter().map(|job| job.name).collect()
}

#[test]
fn output_that_could_not_be_fetched_is_fetched_once_it_can_be() {
    let machine = Machine::new();
    watch_kernel_with_output_blocked(&machine);
    fs::remove_file(machine.reply("taken")).unwrap();

    // While Kaggle cannot be reached a download would only fail, so it waits.
    fs::rename(machine.reply("kaggle"), machine.reply("offline")).unwrap();
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!((machine.state("kernel").as_str(), names(&machine).len()), ("done", 1));

    fs::rename(machine.reply("offline"), machine.reply("kaggle")).unwrap();
    assert_eq!(machine.deadbeat_check(), NOTHING);
    let download = Worker { machine: &machine, job: machine.job("kernel output"), orders: None };
    download.wait_for_end();
    assert_eq!(machine.deadbeat_check().len(), 1);
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!(names(&machine), ["kernel", "kernel output"]);

    // Nor does removing the finished download bring it back.
    machine.deadbeat(&["remove", &download.job.id, "--json"]);
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!(names(&machine), ["kernel"]);
}

#[test]
fn a_check_killed_half_way_leaves_the_rest_to_the_next() {
    let machine = Machine::new();
    let output = machine.dir.path().join("out");
    watch_finished_kernel(&machine, machine.dir.path().join("state").as_os_str(), Some(output.to_str().unwrap()));
    // It dies showing the notification, after saving the ending and before
    // the download.
    let notifier = machine.dir.path().join("bin/notify-send");
    let working = machine.dir.path().join("bin/notify-send.working");
    fs::rename(&notifier, &working).unwrap();
    let killer = r#"printf '#!/bin/sh\nkill -KILL $PPID\n' >"$0" && chmod +x "$0""#;
    assert!(Command::new("sh").args(["-c", killer]).arg(&notifier).status().unwrap().success());
    assert!(!machine.command(&["check"]).stdout(Stdio::null()).status().unwrap().success());
    assert_eq!((machine.job("kernel").notified.as_str(), names(&machine).len()), ("done", 1));

    fs::rename(&working, &notifier).unwrap();
    assert_eq!(machine.deadbeat_check(), [notification("normal", "kernel is done", "Complete")]);
    assert_eq!(names(&machine), ["kernel", "kernel output"]);
}

#[test]
fn a_host_that_is_gone_for_half_an_hour_is_announced_once() {
    let machine = Machine::new();
    machine.deadbeat(&["add", "ssh", "--name", "train", "--host", "gone", "--log", "x", "--json"]);
    for _ in 0..6 {
        assert_eq!(machine.deadbeat_check(), NOTHING);
    }
    machine.store.update(|jobs| jobs[0].unknown_since -= 30 * MINUTE).unwrap();
    let refused = "ssh: connect to host gone port 22: Connection refused";
    assert_eq!(machine.deadbeat_check(), [notification("critical", "train cannot be checked", refused)]);
    assert_eq!(machine.deadbeat_check(), NOTHING);
}

#[test]
fn a_finished_job_whose_log_is_deleted_did_not_fail() {
    let machine = Machine::new();
    let build = machine.deadbeat_run("build");
    build.says("linked");
    build.exits(0);
    assert_eq!(machine.deadbeat_check(), [notification("normal", "build is done", "linked")]);
    for file in ["log", "exit"] {
        fs::remove_file(build.job.text(file)).unwrap();
    }
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!((build.state(), build.detail()), ("done".into(), "linked".into()));
}

#[test]
fn a_branch_that_was_quiet_before_it_was_watched_has_not_stalled() {
    let machine = Machine::new();
    machine.set_reply("gh", &format!("{} Old work\n", System.now() - 5 * HOUR));
    machine.deadbeat(&["add", "git", "--name", "loop", "--repo", "me/lab", "--branch", "agent-loop", "--json"]);
    assert_eq!(machine.deadbeat_check(), NOTHING);
    assert_eq!(machine.state("loop"), "running");
    machine.store.update(|jobs| jobs[0].created -= 4 * HOUR).unwrap();
    assert_eq!(machine.deadbeat_check(), [notification("critical", "loop has stalled", "Old work")]);
}

#[test]
fn a_damaged_jobs_file_is_announced_once_for_each_damage() {
    let machine = Machine::new();
    machine.store.update(|_| ()).unwrap();
    let check = || {
        let status = machine.command(&["check"]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
        assert!(!status.success());
        machine.new_notifications()
    };
    fs::write(machine.store.path(), "{").unwrap();
    let said = check();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("|critical|--|Deadbeat is not watching any job|") && said[0].contains("is damaged"), "{said:?}");
    assert_eq!(check(), NOTHING);
    fs::write(machine.store.path(), r#"{"jobs": 1}"#).unwrap();
    assert_eq!(check().len(), 1);
    assert_eq!(fs::read_to_string(machine.store.path()).unwrap(), r#"{"jobs": 1}"#);
}

#[test]
fn checks_that_overlap_retry_a_download_only_once() {
    let machine = Machine::new();
    watch_kernel_with_output_blocked(&machine);
    fs::remove_file(machine.reply("taken")).unwrap();

    let checks: Vec<Child> = (0..8).map(|_| machine.command(&["check"]).stdout(Stdio::null()).spawn().unwrap()).collect();
    for mut check in checks {
        assert!(check.wait().unwrap().success());
    }
    assert_eq!(names(&machine), ["kernel", "kernel output"]);
    // Every command that starts makes a log, also one that is then stopped.
    let logs = fs::read_dir(machine.store.log_dir()).unwrap();
    let logs = logs.filter(|file| file.as_ref().unwrap().path().extension() == Some(OsStr::new("log")));
    assert_eq!(logs.count(), 1);
}

#[test]
fn a_download_that_cannot_start_is_reported_and_not_watched() {
    let machine = Machine::new();
    // A job started here could not be saved: jobs.json holds only UTF-8, and
    // its log would go to a path that is not.
    let state = machine.dir.path().join(OsStr::from_bytes(b"st\xffate"));
    let output = machine.dir.path().join("out");
    watch_finished_kernel(&machine, state.as_os_str(), Some(output.to_str().unwrap()));

    // Each check tries again.
    for _ in 0..2 {
        let said = check_and_listen(machine.command(&["check"]).env("DEADBEAT_STATE_DIR", &state));
        let expected = "deadbeat: cannot fetch the output of kernel: ";
        assert!(said.contains(expected) && said.contains(" is not UTF-8"), "{said}");
    }
    assert_eq!(machine.new_notifications(), [notification("normal", "kernel is done", "Complete")]);
    let jobs = Store::new(&state).read().unwrap();
    assert_eq!(jobs.iter().map(|job| job.name.as_str()).collect::<Vec<_>>(), ["kernel"]);
}

#[derive(Clone, Debug)]
enum Step {
    Work(i64),
    Suspend(i64),
    Write,
}

/// What happens between two checks: at most five minutes awake, the timer's
/// interval, with any amount of sleep and any number of lines in it.
fn between_checks() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        10 => (60..=100_i64).prop_map(Step::Work),
        3 => (1..=8 * HOUR).prop_map(Step::Suspend),
        1 => Just(Step::Write),
    ];
    prop::collection::vec(step, 0..=3)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        // A failure that is a wait running out would otherwise be shrunk for minutes.
        max_shrink_time: 5000,
        ..ProptestConfig::default()
    })]

    /// The promise of a stall, whatever the order of lines, sleep and checks:
    /// never before the job was quiet for its stall time while awake, and at
    /// most one check late.
    #[test]
    fn a_stall_is_never_early_and_at_most_one_check_late(
        rounds in prop::collection::vec(between_checks(), 10..40),
        code in prop_oneof![Just(0_u8), 1..=255_u8],
    ) {
        let (stall, interval) = (10 * MINUTE, 5 * MINUTE);
        let machine = Machine::new();
        let train = machine.start_with_stall("train", stall / MINUTE);
        let mut quiet = 0;
        let mut stalled = false;
        for steps in rounds {
            for step in steps {
                match step {
                    Step::Work(seconds) => {
                        machine.clock.pass(seconds);
                        quiet += seconds;
                    }
                    Step::Suspend(seconds) => machine.clock.suspend(seconds),
                    Step::Write => {
                        train.says("a line");
                        quiet = 0;
                    }
                }
            }
            let announced = machine.check();
            let state = train.state();
            if quiet <= stall {
                prop_assert_eq!(&state, "running", "quiet for {} s", quiet);
            } else if quiet > stall + interval {
                prop_assert_eq!(&state, "stalled", "quiet for {} s", quiet);
            }
            let newly = state == "stalled" && !stalled;
            prop_assert_eq!(announced.len(), usize::from(newly), "{:?} after {}", announced, state);
            stalled = state == "stalled";
        }
        train.exits(code);
        let end = if code == 0 { "train done" } else { "train failed" };
        prop_assert_eq!(machine.check(), [end]);
    }
}
