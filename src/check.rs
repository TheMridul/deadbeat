//! Checking every job at once, and the notifications that come out of it.

use std::io::{ErrorKind, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::cli::{complain, terminal_text};
use crate::clock::Clock;
use crate::probe;
use crate::store::{Job, Store};

const ALERTS: [&str; 4] = ["stalled", "done", "failed", "ended"];
const MAX_REMOTE_OUTPUT: usize = 64 * 1024;
/// How long a probe's output may stay open once the probe has exited.
const LEFTOVER_WAIT: Duration = Duration::from_millis(500);

fn bounded_output(input: &[u8], limit: usize) -> Vec<u8> {
    input.iter().take(limit).copied().collect()
}

/// Whether a job in this state is over.
fn is_over(state: &str) -> bool {
    matches!(state, "done" | "failed" | "ended")
}

/// Probes every job: local ones directly, remote ones in parallel, each with
/// a 60-second limit. Returns the jobs with their new states.
pub fn probe_all(mut jobs: Vec<Job>, clock: &(impl Clock + Sync)) -> Vec<Job> {
    thread::scope(|scope| {
        // Each answer is dated as it arrives, not once the slower ones before
        // it are in: merge() goes by these times to tell which check is newer.
        let handles: Vec<_> = jobs
            .iter()
            .enumerate()
            .filter_map(|(index, job)| probe::command(job).map(|command| (index, command)))
            .map(|(index, command)| (index, scope.spawn(move || (run(&command), clock.now()))))
            .collect();
        let (now, asleep) = (clock.now(), clock.asleep());
        for job in jobs.iter_mut().filter(|job| job.kind == "local") {
            probe::evaluate_local(job, now, asleep);
        }
        for (index, handle) in handles {
            let ((code, out, err), answered) =
                handle.join().unwrap_or_else(|_| ((255, Vec::new(), b"probe crashed".to_vec()), clock.now()));
            probe::evaluate(&mut jobs[index], code, &out, &err, answered);
        }
    });
    jobs
}

fn run(command: &probe::Command) -> (i32, Vec<u8>, Vec<u8>) {
    run_within(command, Duration::from_secs(60), Duration::from_secs(10))
}

/// Which end of an output to keep when there is too much of it.
#[derive(Clone, Copy)]
enum Keep {
    First,
    Last,
}

/// Reads a pipe to its end, keeping at most `limit` bytes of it in `kept`.
fn read_bounded(mut pipe: impl Read, limit: usize, keep: Keep, kept: &Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                match keep {
                    Keep::First => {
                        let room = limit.saturating_sub(kept.len());
                        kept.extend(bounded_output(&chunk[..read], room));
                    }
                    Keep::Last => {
                        kept.extend(&chunk[..read]);
                        let extra = kept.len().saturating_sub(limit);
                        kept.drain(..extra);
                    }
                }
            }
        }
    }
}

/// One of a probe's outputs, read on a thread of its own so that a full pipe
/// never holds the probe up.
struct Output {
    kept: Arc<Mutex<Vec<u8>>>,
    /// disconnected once the thread has read everything
    reading: Receiver<()>,
}

impl Output {
    fn read(pipe: impl Read + Send + 'static, keep: Keep) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let (done, reading) = mpsc::channel();
        let into = Arc::clone(&kept);
        thread::spawn(move || {
            let _done: Sender<()> = done;
            read_bounded(pipe, MAX_REMOTE_OUTPUT, keep, &into);
        });
        Output { kept, reading }
    }

    /// What was read, waiting for the rest until `deadline` at the latest.
    fn take(self, deadline: Instant) -> Vec<u8> {
        let _ = self.reading.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *self.kept.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Runs a probe, asks it to stop after `limit`, and kills it once a further
/// `grace` has passed.
fn run_within(command: &probe::Command, limit: Duration, grace: Duration) -> (i32, Vec<u8>, Vec<u8>) {
    let started = Instant::now();
    // timeout(1) kills a hung ssh or API call and exits 124; nothing here may
    // prompt, because nobody is there to answer.
    // --kill-after: a probe that ignores TERM would otherwise hold up the
    // whole check, and every other job's notification with it.
    let mut process = Command::new("timeout");
    process
        .args([format!("--kill-after={}", grace.as_secs_f64()), limit.as_secs_f64().to_string()])
        .arg(&command.program)
        .args(&command.args)
        // gh hangs on a locked keyring; with no D-Bus it reads hosts.yml.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("GH_PROMPT_DISABLED", "1")
        .env("AWS_PAGER", "")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe, which is all pre_exec requires.
    unsafe {
        process.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match process.spawn() {
        Ok(mut child) => {
            // An answer comes first on stdout. On stderr the last line says why
            // the check failed, whatever was printed before it.
            let stdout = child.stdout.take().map(|pipe| Output::read(pipe, Keep::First));
            let stderr = child.stderr.take().map(|pipe| Output::read(pipe, Keep::Last));
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) if started.elapsed() < limit + grace + Duration::from_secs(1) => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Ok(None) => {
                        // SAFETY: pid is a child started just above and > 1.
                        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                        break child.wait();
                    }
                    Err(_) => break child.wait(),
                }
            };
            let Ok(status) = status else { return (255, Vec::new(), b"probe crashed".to_vec()) };
            let took = started.elapsed();
            // Something the probe left running, such as ssh's ControlPersist
            // master, may hold the pipes open for hours. What the probe itself
            // wrote is in them by now, so the wait for their end is short.
            let deadline = Instant::now() + LEFTOVER_WAIT;
            let [output, error] = [stdout, stderr].map(|out| out.map_or(Vec::new(), |out| out.take(deadline)));
            // timeout(1) kills its whole group, itself included, so then it
            // has no exit code to give. It exits 137 if the probe was gone
            // before it could. Only the time tells either from a probe that
            // something else killed.
            let killed = status.signal() == Some(libc::SIGKILL) || status.code() == Some(137);
            let code = if killed && took >= limit { 124 } else { status.code().unwrap_or(255) };
            let err = match code {
                124 => format!("Timed out after {} seconds", limit.as_secs_f64()).into_bytes(),
                // Only timeout(1) saying so means the probe itself is missing.
                127 if error.starts_with(b"timeout: ") => format!("{} not found", command.program).into_bytes(),
                _ => error,
            };
            (code, output, err)
        }
        Err(e) => (127, Vec::new(), format!("cannot run timeout: {e}").into_bytes()),
    }
}

/// The notifications one check sends.
#[derive(Default)]
pub struct Alerts {
    /// jobs that just stalled, finished, failed or ended
    pub new: Vec<Job>,
    /// jobs whose notification failed to show before, still in that state
    pub retry: Vec<Job>,
}

/// Copies the results onto the stored jobs (which may have changed while the
/// probes ran) and returns the notifications to send. Each one is claimed
/// here, under the lock, so overlapping checks never both send it. `now` is
/// the wall clock, read under the lock too.
pub fn merge(stored: &mut [Job], results: &[Job], now: i64) -> Alerts {
    let mut alerts = Alerts::default();
    for job in stored.iter_mut() {
        let Some(result) = results.iter().find(|r| r.id == job.id) else { continue };
        // A check that overlapped this one, say the panel's and the timer's,
        // may have saved a newer result while this one's probes ran. Taking
        // the older one would undo it, and announce the same change twice.
        // A stored time still to come is no newer check: the clock was set
        // back, and waiting for it to catch up would silence the job for hours.
        if result.checked < job.checked && job.checked <= now {
            continue;
        }
        // Within one second the times cannot tell which came first, but a job
        // seen both alive and over was seen alive first.
        let alive = matches!(result.state.as_str(), "running" | "stalled");
        if result.checked == job.checked && is_over(&job.state) && alive {
            continue;
        }
        job.state = result.state.clone();
        job.detail = result.detail.clone();
        job.suspended = result.suspended;
        job.suspend_seen = result.suspend_seen;
        if result.activity > 0 {
            job.activity = result.activity;
        }
        job.checked = result.checked;
        if ALERTS.contains(&job.state.as_str()) && job.notified != job.state {
            job.notified = job.state.clone();
            job.unsent.clear();
            // Saved with the claim, so nothing that goes wrong after it, a
            // crash included, loses the download.
            job.download_pending = output_download(job).is_some();
            alerts.new.push(job.clone());
        } else if job.state == "running" {
            // Back to running, so the next stall gets its own notification,
            // and an unsent one about the last is stale. So is a download
            // of a run that has been replaced.
            job.notified.clear();
            job.unsent.clear();
            job.download_pending = false;
        } else if !job.unsent.is_empty() && job.unsent == job.state {
            job.unsent.clear();
            alerts.retry.push(job.clone());
        }
    }
    alerts
}

/// Merges the results under the store's lock, then notifies. Every check
/// finishes here, so a job is announced once even when two checks overlap.
/// A notification that fails to show (no desktop session yet, say) is marked
/// unsent and tried again by the next check.
pub fn record(store: &Store, results: &[Job], clock: &impl Clock) -> Result<(), String> {
    let alerts = store.update(|stored| merge(stored, results, clock.now()))?;
    let unsent: Vec<&Job> = alerts.new.iter().chain(&alerts.retry).filter(|job| !notify(job)).collect();
    if !unsent.is_empty() {
        store.update(|stored| mark_unsent(stored, &unsent))?;
    }
    start_downloads(store, clock)
}

/// Starts a job for each output that has yet to be fetched. One that cannot
/// start stays pending, and the next check tries it again.
fn start_downloads(store: &Store, clock: &impl Clock) -> Result<(), String> {
    let pending = |job: &Job| job.download_pending && output_download(job).is_some();
    if !store.read()?.iter().any(pending) {
        return Ok(());
    }
    // One check at a time, reading the jobs again once it is its turn, so
    // checks that overlap never both start the same download.
    let _lock = store.lock_downloads()?;
    for job in store.read()?.iter().filter(|job| pending(job)) {
        let Some((name, command, dir)) = output_download(job) else { continue };
        // A job of its own, so a slow or failed download is watched and
        // announced like anything else. It is saved and no longer pending in
        // one step, so a crash leaves it either to be started or watched.
        let started = std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {dir}: {e}")).and_then(|()| {
            crate::cli::start_and_save(store, &name, &command, Path::new(&dir), 60, clock, |jobs, download| {
                let source = jobs.iter_mut().find(|source| source.id == job.id && source.download_pending);
                source.ok_or("the job was removed or runs again")?.download_pending = false;
                jobs.push(download);
                Ok(())
            })
        });
        if let Err(message) = started {
            complain(&format!("cannot fetch the output of {}: {message}", job.name));
        }
    }
    Ok(())
}

/// Marks the notifications that failed to show, unless the job has moved on
/// since: removed, or into another state. `notified` tells, not the last
/// state, which a failed check in between leaves unknown.
fn mark_unsent(stored: &mut [Job], unsent: &[&Job]) {
    for job in stored.iter_mut() {
        if unsent.iter().any(|u| u.id == job.id && u.state == job.notified) {
            job.unsent = job.notified.clone();
        }
    }
}

/// For a Kaggle job that just finished or failed and has --output, the job
/// that fetches its output: a name, the command, and the directory. A failed
/// run's output holds its log, which is what explains the failure.
pub fn output_download(job: &Job) -> Option<(String, Vec<String>, String)> {
    let dir = job.text("output");
    if job.kind != "kaggle" || dir.is_empty() || !(job.state == "done" || job.state == "failed") {
        return None;
    }
    let command = [job.text("cli"), "kernels", "output", job.text("kernel"), "-p", dir];
    Some((format!("{} output", job.name), command.map(String::from).to_vec(), dir.to_string()))
}

pub fn title(job: &Job) -> String {
    match job.state.as_str() {
        "stalled" => format!("{} has stalled", job.name),
        "done" => format!("{} is done", job.name),
        "failed" => format!("{} failed", job.name),
        _ => format!("{} has ended", job.name),
    }
}

/// notify-send's arguments. The -- matters: a log line such as "--- epoch 3"
/// or "--help" is otherwise read as an option, and the notification is lost.
/// So it is with a NUL, which no argument can hold.
fn notify_args(job: &Job) -> Vec<String> {
    let urgency = if job.state == "failed" || job.state == "stalled" { "critical" } else { "normal" };
    let [title, detail] = [&title(job), &job.detail].map(|text| terminal_text(text));
    ["-a", "Deadbeat", "-i", "deadbeat", "-u", urgency, "--", &title, &detail].map(String::from).to_vec()
}

/// Whether the notification was shown.
fn notify(job: &Job) -> bool {
    // An AppImage parent (T3 Code, for one) leaks its LD_LIBRARY_PATH, and
    // notify-send then loads the wrong libnotify and dies.
    let status = Command::new("notify-send")
        .env_remove("LD_LIBRARY_PATH")
        .args(notify_args(job))
        .stdin(Stdio::null())
        // Nothing notify-send prints may land in check --json's output.
        .stdout(Stdio::null())
        .status();
    // To stderr, so the timer's journal shows whether each notification went
    // out; --json output on stdout stays clean.
    match status {
        Ok(status) if status.success() => {
            complain(&format!("notified \"{}\"", title(job)));
            return true;
        }
        Ok(status) => complain(&format!("notify-send failed ({status}) for \"{}\"; will retry", title(job))),
        Err(e) => complain(&format!("cannot run notify-send ({e}) for \"{}\"; will retry", title(job))),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_output_is_bounded() {
        assert_eq!(bounded_output(b"abc", 3).len(), 3);
        assert_eq!(bounded_output(b"abcdef", 3), b"abc");
    }

    /// A merge long after every check: the clock was never set back.
    fn merge(stored: &mut [Job], results: &[Job]) -> Alerts {
        super::merge(stored, results, i64::MAX)
    }

    #[test]
    fn notifications_go_out_once_per_state() {
        let stored = Job { id: "a".into(), kind: "ssh".into(), state: "running".into(), ..Job::default() };
        let mut jobs = vec![stored.clone()];
        let mut result = stored;

        result.state = "stalled".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 1);
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 0);

        result.state = "running".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 0);
        result.state = "stalled".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 1);

        result.state = "unknown".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 0);
        result.state = "failed".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 1);

        // A job removed while the probes ran is not brought back.
        let mut empty: Vec<Job> = Vec::new();
        assert_eq!(merge(&mut empty, &[result]).new.len(), 0);
        assert_eq!(empty, []);
    }

    #[test]
    fn an_older_result_never_undoes_a_newer_one() {
        let stored = Job { id: "a".into(), kind: "local".into(), state: "running".into(), checked: 100, ..Job::default() };
        let mut jobs = vec![stored.clone()];
        // A slow check probed at 100 and saw the job running; a quicker one
        // probed at 130, saw it done, and saved first.
        let older = Job { checked: 100, ..stored.clone() };
        let newer = Job { state: "done".into(), checked: 130, ..stored };
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&newer)).new.len(), 1);
        assert_eq!(merge(&mut jobs, &[older]).new.len(), 0);
        assert_eq!((jobs[0].state.as_str(), jobs[0].notified.as_str()), ("done", "done"));
        // So the next check does not announce it again.
        assert_eq!(merge(&mut jobs, &[Job { checked: 400, ..newer }]).new.len(), 0);
    }

    #[test]
    fn an_old_running_result_does_not_reset_a_newer_notification_marker() {
        let mut jobs = vec![Job {
            id: "a".into(),
            kind: "ssh".into(),
            state: "stalled".into(),
            checked: 200,
            notified: "stalled".into(),
            ..Job::default()
        }];
        let old = Job {
            id: "a".into(),
            kind: "ssh".into(),
            state: "running".into(),
            checked: 100,
            notified: "stalled".into(),
            ..Job::default()
        };
        assert_eq!(merge(&mut jobs, &[old]).new.len(), 0);
        assert_eq!((jobs[0].state.as_str(), jobs[0].checked, jobs[0].notified.as_str()), ("stalled", 200, "stalled"));
    }

    #[test]
    fn an_ended_instance_is_announced_once_even_after_aws_forgets_it() {
        let stored = Job { id: "a".into(), kind: "ec2".into(), state: "running".into(), ..Job::default() };
        let mut jobs = vec![stored.clone()];
        let mut result = stored;
        result.state = "ended".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 1);
        assert_eq!(jobs[0].notified, "ended");
        // A failed check in between (an expired login) must not re-announce it.
        result.state = "unknown".into();
        assert_eq!(merge(&mut jobs, &[result.clone()]).new.len(), 0);
        result.state = "ended".into();
        assert_eq!(merge(&mut jobs, &[result]).new.len(), 0);
    }

    #[test]
    fn a_notification_that_failed_is_retried_while_the_state_lasts() {
        let stored = Job { id: "a".into(), kind: "ssh".into(), state: "running".into(), ..Job::default() };
        let mut jobs = vec![stored.clone()];
        let stalled = Job { state: "stalled".into(), ..stored.clone() };

        let alerts = merge(&mut jobs, std::slice::from_ref(&stalled));
        assert_eq!((alerts.new.len(), alerts.retry.len()), (1, 0));
        mark_unsent(&mut jobs, &[&alerts.new[0]]);
        assert_eq!(jobs[0].unsent, "stalled");

        // The next check claims the retry once; an overlapping one gets none.
        let alerts = merge(&mut jobs, std::slice::from_ref(&stalled));
        assert_eq!((alerts.new.len(), alerts.retry.len()), (0, 1));
        assert_eq!(jobs[0].unsent, "");
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&stalled)).retry.len(), 0);

        // Failed again, and a failed check in between: still owed.
        mark_unsent(&mut jobs, &[&stalled]);
        let unknown = Job { state: "unknown".into(), ..stored.clone() };
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&unknown)).retry.len(), 0);
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&stalled)).retry.len(), 1);

        // Back to running, the unsent stall is stale and dropped.
        mark_unsent(&mut jobs, &[&stalled]);
        merge(&mut jobs, std::slice::from_ref(&stored));
        assert_eq!(jobs[0].unsent, "");

        // A job that moved on before the failure is marked is left alone.
        let alerts = merge(&mut jobs, std::slice::from_ref(&stalled));
        merge(&mut jobs, &[Job { state: "done".into(), ..stored }]);
        mark_unsent(&mut jobs, &[&alerts.new[0]]);
        assert_eq!(jobs[0].unsent, "");
    }

    #[test]
    fn kaggle_output_is_fetched_when_the_kernel_ends() {
        let spec = serde_json::json!({"kernel": "me/train", "cli": "/v/kaggle", "output": "/out"});
        let mut job = Job { name: "train".into(), kind: "kaggle".into(), state: "done".into(), ..Job::default() };
        job.spec = spec.as_object().unwrap().clone();
        let (name, command, dir) = output_download(&job).unwrap();
        assert_eq!((name.as_str(), dir.as_str()), ("train output", "/out"));
        assert_eq!(command, ["/v/kaggle", "kernels", "output", "me/train", "-p", "/out"]);
        job.state = "failed".into();
        assert!(output_download(&job).is_some());
        job.state = "stalled".into();
        assert!(output_download(&job).is_none());
        job.state = "done".into();
        job.spec.remove("output");
        assert!(output_download(&job).is_none());
    }

    #[test]
    fn an_output_is_pending_from_the_end_of_a_run_until_the_next_run() {
        let spec = serde_json::json!({"kernel": "me/train", "cli": "/v/kaggle", "output": "/out"});
        let running = with_spec(job("a", "kaggle", "running"), &spec);
        let mut jobs = vec![running.clone(), job("b", "kaggle", "running"), job("c", "ssh", "running")];
        let results: Vec<Job> = jobs.iter().map(|job| Job { state: "done".into(), ..job.clone() }).collect();
        merge(&mut jobs, &results);
        // Not without --output, nor for another kind of job.
        assert_eq!(jobs.iter().map(|job| job.download_pending).collect::<Vec<_>>(), [true, false, false]);
        // A failed check in between does not lose it; a new run replaces it.
        merge(&mut jobs, &[Job { state: "unknown".into(), ..running.clone() }]);
        assert!(jobs[0].download_pending);
        merge(&mut jobs, std::slice::from_ref(&running));
        assert!(!jobs[0].download_pending);
        // Once started, the same ending does not ask for it again.
        merge(&mut jobs, &results);
        jobs[0].download_pending = false;
        merge(&mut jobs, &results);
        assert!(!jobs[0].download_pending);
    }

    /// A clock that removes every job when it is read, which is after the
    /// download has started and before it is saved.
    struct Removes<'a>(&'a Store);

    impl Clock for Removes<'_> {
        fn now(&self) -> i64 {
            self.0.update(Vec::clear).unwrap();
            5000
        }

        fn asleep(&self) -> i64 {
            0
        }
    }

    #[test]
    fn a_download_whose_job_is_removed_as_it_starts_is_not_watched() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"));
        let spec = serde_json::json!({"kernel": "me/train", "cli": "true", "output": dir.path().join("out")});
        let done = Job { download_pending: true, ..with_spec(job("a", "kaggle", "done"), &spec) };
        store.update(|jobs| jobs.push(done)).unwrap();
        start_downloads(&store, &Removes(&store)).unwrap();
        assert_eq!(store.read().unwrap(), []);
    }

    #[test]
    fn notification_text_is_never_read_as_options() {
        let job = Job { name: "-x".into(), state: "stalled".into(), detail: "--help".into(), ..Job::default() };
        let args = notify_args(&job);
        assert_eq!(args[args.len() - 3..], ["--", "-x has stalled", "--help"]);
    }

    #[test]
    fn a_missing_program_is_named() {
        let (code, _, err) = run(&probe::Command { program: "deadbeat-no-such-tool".into(), args: vec![] });
        assert_eq!(code, 127);
        assert_eq!(String::from_utf8_lossy(&err), "deadbeat-no-such-tool not found");
    }

    /// Clocks stopped at one moment.
    struct Stopped {
        now: i64,
        asleep: i64,
    }

    impl Clock for Stopped {
        fn now(&self) -> i64 {
            self.now
        }

        fn asleep(&self) -> i64 {
            self.asleep
        }
    }

    fn job(id: &str, kind: &str, state: &str) -> Job {
        Job { id: id.into(), name: id.into(), kind: kind.into(), state: state.into(), ..Job::default() }
    }

    fn with_spec(job: Job, spec: &serde_json::Value) -> Job {
        Job { spec: spec.as_object().unwrap().clone(), ..job }
    }

    fn script(script: &str) -> probe::Command {
        probe::Command { program: "sh".into(), args: vec!["-c".into(), script.into()] }
    }

    fn text((code, out, err): (i32, Vec<u8>, Vec<u8>)) -> (i32, String, String) {
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn sh(line: &str) -> (i32, String, String) {
        text(run(&script(line)))
    }

    #[test]
    fn a_probe_gets_60_seconds_and_10_more_to_stop() {
        // The probe's parent is timeout(1), so this is what really runs.
        let (_, out, _) = sh(r"tr '\0' ' ' </proc/$PPID/cmdline");
        assert!(out.starts_with("timeout --kill-after=10 60 sh -c "), "{out}");
    }

    #[test]
    fn a_probe_that_stops_when_asked_to_has_timed_out() {
        let hangs = script("echo half; echo why >&2; exec sleep 60");
        let (code, _, err) = text(run_within(&hangs, Duration::from_millis(500), Duration::from_secs(30)));
        assert_eq!((code, err.as_str()), (124, "Timed out after 0.5 seconds"));
    }

    #[test]
    fn a_program_hands_back_its_code_and_both_outputs() {
        assert_eq!(sh("echo out; echo why >&2"), (0, "out\n".into(), "why\n".into()));
        assert_eq!(sh("echo out; echo why >&2; exit 3"), (3, "out\n".into(), "why\n".into()));
        // timeout(1) answers 124 after killing a program, which printed
        // nothing about it.
        assert_eq!(sh("echo half; exit 124"), (124, "half\n".into(), "Timed out after 60 seconds".into()));
    }

    #[test]
    fn a_program_killed_by_a_signal_is_a_failed_check() {
        for signal in ["TERM", "KILL"] {
            let (code, out, err) = sh(&format!("echo out; echo why >&2; kill -{signal} $$"));
            assert_ne!(code, 0, "{signal}");
            assert_eq!((out.as_str(), err.as_str()), ("out\n", "why\n"), "{signal}");
        }
        // Nor is the code a shell gives for a killed command a timeout.
        assert_eq!(sh("echo why >&2; exit 137"), (137, String::new(), "why\n".into()));
    }

    #[test]
    fn a_probe_that_has_to_be_killed_has_timed_out() {
        // Whatever it printed before it hung is not why the check failed.
        for before in ["", "echo Connecting >&2; "] {
            let hangs = script(&format!("trap '' TERM; {before}exec sleep 60"));
            let (code, _, err) = text(run_within(&hangs, Duration::from_millis(500), Duration::from_millis(200)));
            assert_eq!((code, err.as_str()), (124, "Timed out after 0.5 seconds"), "{before:?}");
        }
        // It may also be killed by something else once its time is up.
        let hangs = script("trap 'kill -KILL $$' TERM; while :; do sleep 0.01; done");
        let (code, _, err) = text(run_within(&hangs, Duration::from_millis(500), Duration::from_secs(30)));
        assert_eq!((code, err.as_str()), (124, "Timed out after 0.5 seconds"));
    }

    /// Kills the process whose pid ends some output, and returns the rest.
    fn kill_the_one_left_behind(out: &str) -> &str {
        let (rest, pid) = out.trim_end().rsplit_once('\n').expect("a pid on the last line");
        let pid: libc::pid_t = pid.parse().unwrap();
        assert!(pid > 1);
        // SAFETY: kill has no memory effects; the pid is that of a sleep the
        // probe just started, which nothing else ends.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0, "already gone");
        rest
    }

    #[test]
    fn a_process_the_probe_leaves_behind_does_not_hold_up_the_check() {
        // As ssh with ControlPersist does: the master outlives the command, in
        // a session of its own, with the same stdout and stderr.
        let started = Instant::now();
        let (code, out, err) = sh("echo hi; echo why >&2; setsid sleep 8 & echo $!; exit 3");
        let took = started.elapsed();
        assert_eq!((code, kill_the_one_left_behind(&out), err.as_str()), (3, "hi", "why\n"));
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    #[test]
    fn an_interrupted_read_is_not_the_end_of_the_output() {
        /// Answers each read with the next of these.
        struct Answers(Vec<std::io::Result<&'static [u8]>>);
        impl Read for Answers {
            fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                let bytes = self.0.remove(0)?;
                into[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            }
        }
        let error = |kind: ErrorKind| Err(std::io::Error::from(kind));
        let kept = Mutex::new(Vec::new());
        let interrupted = Answers(vec![Ok(b"one "), error(ErrorKind::Interrupted), Ok(b"two")]);
        read_bounded(interrupted, 100, Keep::First, &kept);
        assert_eq!(kept.into_inner().unwrap(), b"one two");
        // Any other error will not go away by itself.
        let kept = Mutex::new(Vec::new());
        read_bounded(Answers(vec![Ok(b"one "), error(ErrorKind::Other), Ok(b"two")]), 100, Keep::First, &kept);
        assert_eq!(kept.into_inner().unwrap(), b"one ");
    }

    #[test]
    fn a_probe_that_prints_without_end_is_read_to_its_end() {
        // Far more than is kept, or than a pipe holds, on both streams.
        let noise = "head -c 1000000 /dev/zero | tr '\\0' x";
        let (code, out, err) = sh(&format!("echo first; {noise}; {{ {noise}; echo; echo why; }} >&2; exit 3"));
        assert_eq!((code, out.len(), err.len()), (3, MAX_REMOTE_OUTPUT, MAX_REMOTE_OUTPUT));
        // The answer is at the start of stdout, but the reason a check failed
        // is the last line of stderr.
        assert!(out.starts_with("first\n"), "{:?}", &out[..20]);
        assert_eq!(probe::error_text(err.as_bytes(), code, true), "why");
    }

    #[test]
    fn a_probe_that_outlives_its_time_leaves_nothing_running() {
        // The last one also stops timeout(1), which then cannot kill anything.
        for before in ["", "trap '' TERM; ", "kill -STOP $PPID; "] {
            let hangs = script(&format!("echo $PPID $$; {before}sleep 60 & echo $!; wait; sleep 60"));
            let started = Instant::now();
            let (code, out, err) = text(run_within(&hangs, Duration::from_millis(300), Duration::from_millis(200)));
            assert_eq!((code, err.as_str()), (124, "Timed out after 0.3 seconds"), "{before:?}");
            assert!(started.elapsed() < Duration::from_secs(5), "{before:?}");
            let pids: Vec<i64> = out.split_whitespace().map(|pid| pid.parse().unwrap()).collect();
            assert_eq!(pids.len(), 3, "{out}");
            // Its parent is this process, which has to have reaped it.
            assert!(!Path::new(&format!("/proc/{}", pids[0])).exists(), "{before:?}");
            for pid in pids {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !probe::start_ticks(pid).is_empty() {
                    assert!(Instant::now() < deadline, "{before:?}: {pid} still runs");
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn a_program_that_could_not_find_another_says_which() {
        // The kaggle CLI may be a wrapper script, and a host may have no sh.
        assert_eq!(sh("echo 'sh: python9: not found' >&2; exit 127"), (127, String::new(), "sh: python9: not found\n".into()));
        assert_eq!(sh("exit 127").2, "");
    }

    #[test]
    fn a_program_can_neither_prompt_nor_page() {
        let (code, out, _) = sh("cat; echo \"[$GH_PROMPT_DISABLED][${AWS_PAGER-unset}][$DBUS_SESSION_BUS_ADDRESS]\"");
        assert_eq!((code, out.as_str()), (0, "[1][][unix:path=/nonexistent]\n"));
    }

    #[test]
    fn every_kind_is_checked_in_one_pass_and_keeps_its_place() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("job.exit"), "4\n").unwrap();
        let local = |exit: &str| {
            let spec = serde_json::json!({"log": "/nonexistent", "exit": dir.path().join(exit), "pid": 0, "ticks": ""});
            with_spec(job(exit, "local", "running"), &spec)
        };
        // echo stands in for the kaggle CLI: it repeats the kernel, here a
        // whole status line.
        let kaggle = |id: &str, cli: &str, status: &str| {
            let spec = serde_json::json!({"cli": cli, "kernel": format!("me/k has status \"{status}\"")});
            with_spec(job(id, "kaggle", "running"), &spec)
        };
        let later = Job { detail: "as it was".into(), checked: 7, ..job("later", "slurm", "running") };
        let jobs = vec![
            kaggle("complete", "echo", "KernelWorkerStatus.COMPLETE"),
            local("job.exit"),
            later.clone(),
            kaggle("no cli", "/nonexistent/kaggle", "KernelWorkerStatus.COMPLETE"),
            local("no.exit"),
            kaggle("running", "echo", "KernelWorkerStatus.RUNNING"),
        ];
        let checked = probe_all(jobs, &Stopped { now: 5000, asleep: 30 });
        let summary: Vec<_> =
            checked.iter().map(|job| (job.id.as_str(), job.state.as_str(), job.detail.as_str(), job.checked)).collect();
        assert_eq!(
            summary,
            [
                ("complete", "done", "Complete", 5000),
                ("job.exit", "failed", "Exit code 4", 5000),
                ("later", "running", "as it was", 7),
                ("no cli", "unknown", "/nonexistent/kaggle not found", 5000),
                ("no.exit", "failed", "Stopped without an exit code", 5000),
                ("running", "running", "Running", 5000),
            ]
        );
        assert_eq!(checked[2], later);
        assert_eq!(probe_all(Vec::new(), &Stopped { now: 5000, asleep: 0 }), []);
    }

    #[test]
    fn a_quick_answer_is_not_dated_by_a_slow_one() {
        /// Finer than whole seconds, so the test need not be slow.
        struct Nanos;
        impl Clock for Nanos {
            fn now(&self) -> i64 {
                std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos().try_into().unwrap()
            }

            fn asleep(&self) -> i64 {
                0
            }
        }
        // Written by a child: a file this process had open for writing could
        // be held open by another test's fork, and then would not run.
        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow");
        let write = "printf '#!/bin/sh\\nsleep 0.6\\n' >\"$1\" && chmod +x \"$1\"";
        assert!(Command::new("sh").args(["-c", write, "sh"]).arg(&slow).status().unwrap().success());
        let kaggle = |cli: &str| {
            let spec = serde_json::json!({"cli": cli, "kernel": "me/k"});
            with_spec(job(cli, "kaggle", "running"), &spec)
        };
        // An unreachable host ahead of a quick job in the list. Dated by the
        // slow answer, the quick one looks newer than what an overlapping
        // check found and saved meanwhile, and undoes it.
        let checked = probe_all(vec![kaggle(slow.to_str().unwrap()), kaggle("true")], &Nanos);
        assert!(checked[1].checked < checked[0].checked, "{} {}", checked[1].checked, checked[0].checked);
    }

    #[test]
    fn a_local_check_reads_the_suspend_clock() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("job.log");
        std::fs::write(&log, "epoch 1\n").unwrap();
        let wrote = probe::mtime(&log).unwrap();
        // This very process stands in for the job's.
        let pid = i64::from(std::process::id());
        let spec = serde_json::json!({"log": log, "exit": "", "pid": pid, "ticks": probe::start_ticks(pid)});
        let running = Job { activity: wrote, suspend_seen: 100, ..with_spec(job("a", "local", "running"), &spec) };
        // An hour since the last line, all but ten minutes of it asleep.
        let clock = Stopped { now: wrote + 3600, asleep: 100 + 3000 };
        let checked = &probe_all(vec![running.clone()], &clock)[0];
        assert_eq!((checked.state.as_str(), checked.suspended, checked.suspend_seen), ("running", 3000, 3100));
        let clock = Stopped { asleep: 100, ..clock };
        assert_eq!(probe_all(vec![running], &clock)[0].state, "stalled");
    }

    #[test]
    fn a_merge_takes_what_the_check_found_and_nothing_else() {
        let stored = Job { created: 5, activity: 40, checked: 50, stall_minutes: 9, ..job("a", "ssh", "running") };
        let untouched = Job { state: "stalled".into(), unsent: "stalled".into(), ..job("b", "ssh", "") };
        let mut jobs = vec![untouched.clone(), stored.clone()];
        let found = Job {
            state: "unknown".into(),
            detail: "Connection refused".into(),
            activity: 60,
            checked: 70,
            suspended: 3,
            suspend_seen: 8,
            ..stored.clone()
        };
        // The result also carries what the job looked like when the check
        // began; none of that may come back over a change made since.
        let stale = Job {
            name: "old".into(),
            stall_minutes: 1,
            notified: "stalled".into(),
            unsent: "stalled".into(),
            ..found.clone()
        };
        let alerts = merge(&mut jobs, &[job("gone", "ssh", "failed"), stale]);
        assert!(alerts.new.is_empty() && alerts.retry.is_empty());
        // No result for the first job, so nothing about it changes.
        assert_eq!(jobs, [untouched, found.clone()]);

        // 0 is no known activity, which does not erase the last one known.
        merge(&mut jobs, &[Job { activity: 0, checked: 80, ..found.clone() }]);
        assert_eq!((jobs[1].activity, jobs[1].checked), (60, 80));
        // Any other is taken, also an earlier one: a log dated 1970, or one
        // replaced by an older file.
        merge(&mut jobs, &[Job { activity: 1, checked: 90, ..found }]);
        assert_eq!(jobs[1].activity, 1);
    }

    #[test]
    fn an_ending_wins_over_a_result_from_the_same_second_that_saw_the_job_alive() {
        for ending in ["done", "failed", "ended"] {
            for alive in ["running", "stalled"] {
                let mut jobs = vec![Job { notified: ending.into(), checked: 50, ..job("a", "ssh", ending) }];
                let before = jobs.clone();
                let alerts = merge(&mut jobs, &[Job { checked: 50, ..job("a", "ssh", alive) }]);
                assert!(alerts.new.is_empty() && jobs == before, "{ending} {alive}");
            }
        }
    }

    #[test]
    fn a_saved_check_is_compared_with_the_clock_as_it_saves() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        // Running before and after, so nothing here is worth a notification.
        let seen = |at: i64, detail: &str| Job { checked: at, detail: detail.into(), ..job("a", "ssh", "running") };
        store.update(|jobs| jobs.push(seen(5000, "newer"))).unwrap();
        record(&store, &[seen(4000, "older")], &Stopped { now: 5001, asleep: 0 }).unwrap();
        assert_eq!(store.load(), [seen(5000, "newer")]);
        // The clock has been set back since: 5000 is still to come.
        record(&store, &[seen(4000, "latest")], &Stopped { now: 4001, asleep: 0 }).unwrap();
        assert_eq!(store.load(), [seen(4000, "latest")]);
    }

    #[test]
    fn a_clock_set_back_does_not_silence_a_job() {
        // A laptop whose hardware clock keeps local time starts 5.5 hours
        // ahead, and the first check runs before the network corrects it.
        let ahead = 20_000;
        let mut jobs = vec![Job { checked: 1000 + ahead, ..job("a", "ssh", "running") }];
        let failed = Job { checked: 1300, ..job("a", "ssh", "failed") };
        assert_eq!(super::merge(&mut jobs, std::slice::from_ref(&failed), 1301).new.len(), 1);
        assert_eq!((jobs[0].state.as_str(), jobs[0].checked), ("failed", 1300));
        // From there on an overlapping check's older result is dropped again.
        let older = Job { checked: 1290, ..job("a", "ssh", "running") };
        assert_eq!(super::merge(&mut jobs, &[older], 1302).new.len(), 0);
        assert_eq!(jobs[0].state, "failed");
    }

    #[test]
    fn the_next_alert_replaces_one_that_never_showed() {
        let mut jobs = vec![Job { notified: "stalled".into(), unsent: "stalled".into(), ..job("a", "ssh", "stalled") }];
        let alerts = merge(&mut jobs, &[job("a", "ssh", "ended")]);
        assert_eq!((alerts.new.len(), alerts.retry.len()), (1, 0));
        assert_eq!((jobs[0].notified.as_str(), jobs[0].unsent.as_str()), ("ended", ""));
        // What is sent is the job as it now stands.
        assert_eq!(alerts.new, jobs);
    }

    #[test]
    fn a_notification_that_fails_during_a_failed_check_is_still_retried() {
        let mut jobs = vec![job("a", "ssh", "running")];
        let done = job("a", "ssh", "done");
        let alerts = merge(&mut jobs, std::slice::from_ref(&done));
        // While notify-send hangs, an overlapping check cannot reach the host.
        // That says nothing about the job, which has not moved on.
        merge(&mut jobs, &[job("a", "ssh", "unknown")]);
        mark_unsent(&mut jobs, &[&alerts.new[0]]);
        assert_eq!(merge(&mut jobs, &[done]).retry.len(), 1);
    }

    #[test]
    fn only_the_jobs_whose_notification_failed_are_marked() {
        let announced = |id: &str| Job { notified: "done".into(), ..job(id, "git", "done") };
        let mut jobs = vec![announced("a"), announced("b"), job("c", "git", "done")];
        // "c" says done but was never announced, so nothing of it was unsent,
        // and "removed" is no longer stored.
        mark_unsent(&mut jobs, &[&announced("b"), &announced("c"), &announced("removed")]);
        let unsent: Vec<_> = jobs.iter().map(|job| job.unsent.as_str()).collect();
        assert_eq!(unsent, ["", "done", ""]);
        mark_unsent(&mut jobs, &[]);
        assert_eq!(jobs[1].unsent, "done");
    }

    #[test]
    fn each_alert_has_its_own_title_and_urgency() {
        for (state, title, urgency) in [
            ("stalled", "train has stalled", "critical"),
            ("done", "train is done", "normal"),
            ("failed", "train failed", "critical"),
            ("ended", "train has ended", "normal"),
        ] {
            assert!(ALERTS.contains(&state));
            let job = Job { detail: "epoch 3".into(), ..job("train", "ssh", state) };
            let expected = ["-a", "Deadbeat", "-i", "deadbeat", "-u", urgency, "--", title, "epoch 3"];
            assert_eq!(notify_args(&job), expected);
        }
    }

    #[test]
    fn only_a_finished_kaggle_run_has_output_to_fetch() {
        let spec = serde_json::json!({"kernel": "me/train", "cli": "kaggle", "output": "/out"});
        let fetches = |kind: &str, state: &str| {
            output_download(&with_spec(job("train", kind, state), &spec)).is_some()
        };
        for state in ["running", "stalled", "ended", "unknown", ""] {
            assert!(!fetches("kaggle", state), "{state}");
        }
        assert!(fetches("kaggle", "done") && fetches("kaggle", "failed"));
        // The download itself is a local job, and must not start another.
        assert!(!fetches("local", "done"));
        let empty = serde_json::json!({"kernel": "me/train", "cli": "kaggle", "output": ""});
        assert!(output_download(&with_spec(job("train", "kaggle", "done"), &empty)).is_none());
    }

    mod properties {
        use std::cmp::Ordering;

        use super::*;
        use proptest::prelude::*;

        const STATES: [&str; 6] = ["running", "stalled", "done", "failed", "ended", "unknown"];
        const IDS: [&str; 3] = ["a", "b", "c"];

        fn state() -> impl Strategy<Value = &'static str> {
            prop::sample::select(STATES.to_vec())
        }

        /// The stretches of one state in a job's history, each with its
        /// length. A failed check says nothing about the job, so it neither
        /// ends a stretch nor lengthens one.
        fn stretches(history: &[&'static str]) -> Vec<(&'static str, usize)> {
            let mut stretches: Vec<(&str, usize)> = Vec::new();
            for &state in history.iter().filter(|state| **state != "unknown") {
                match stretches.last_mut() {
                    Some((last, length)) if *last == state => *length += 1,
                    _ => stretches.push((state, 1)),
                }
            }
            stretches
        }

        #[derive(Clone, Debug)]
        enum Event {
            /// A check saves what it found: how far the clock moved, and for
            /// each job, a state and how long ago its answer came, or nothing
            /// for a job it did not know.
            Save { clock: i64, found: Vec<Option<(&'static str, i64)>> },
            /// The oldest check still notifying is done, and which of its
            /// notifications showed.
            Notified([bool; 3]),
            /// The user removes a job.
            Remove(usize),
        }

        fn event() -> impl Strategy<Value = Event> {
            let clock = prop_oneof![
                9 => 0..40_i64,
                // The clock is corrected, by seconds or by a time zone.
                1 => -60..0_i64,
                1 => -20_000..0_i64,
            ];
            let found = prop::collection::vec(prop::option::weighted(0.9, (state(), 0..60_i64)), IDS.len());
            prop_oneof![
                8 => (clock, found).prop_map(|(clock, found)| Event::Save { clock, found }),
                6 => any::<[bool; 3]>().prop_map(Event::Notified),
                1 => (0..IDS.len()).prop_map(Event::Remove),
            ]
        }

        /// What the user is owed about one job.
        #[derive(Clone)]
        struct Model {
            /// the state it was last known to be in
            state: &'static str,
            /// whether the notification for that state failed to show, and
            /// nobody has tried it again since
            owed: bool,
        }

        impl Model {
            /// Whether a check that finds the job in `state` has to announce
            /// that as new, and whether it has to try a notification again.
            fn finds(&mut self, state: &'static str) -> (bool, bool) {
                // A failed check says nothing about the job.
                if state == "unknown" {
                    return (false, false);
                }
                let new = state != self.state;
                let again = !new && self.owed;
                *self = Model { state, owed: false };
                (new && ALERTS.contains(&state), again)
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

            #[test]
            fn overlapping_checks_announce_each_change_once_and_again_until_it_shows(
                events in prop::collection::vec(event(), 1..60),
            ) {
                let mut now = 1_000_000;
                let mut stored: Vec<Job> = IDS.iter().map(|id| job(id, "ssh", "running")).collect();
                let mut models = [const { Model { state: "running", owed: false } }; IDS.len()];
                let mut notifying = std::collections::VecDeque::new();
                let index = |job: &Job| IDS.iter().position(|id| *id == job.id).unwrap();
                for event in events {
                    match event {
                        Event::Save { clock, found } => {
                            now += clock;
                            let results: Vec<Job> = IDS
                                .iter()
                                .zip(&found)
                                .filter_map(|(id, found)| found.map(|(state, ago)| (id, state, ago)))
                                .map(|(id, state, ago)| Job { checked: now - ago, ..job(id, "ssh", state) })
                                .collect();
                            let before = stored.clone();
                            let alerts = super::super::merge(&mut stored, &results, now);

                            // The jobs to announce, in the order they are stored.
                            let (mut new, mut again) = (Vec::new(), Vec::new());
                            prop_assert_eq!(stored.len(), before.len());
                            for (job, before) in stored.iter().zip(&before) {
                                let result = results.iter().find(|result| result.id == before.id);
                                let taken = result.filter(|result| {
                                    let alive = ["running", "stalled"].contains(&result.state.as_str());
                                    match result.checked.cmp(&before.checked) {
                                        Ordering::Greater => true,
                                        // In the same second, an ending is the newer of the two.
                                        Ordering::Equal => !(alive && ["done", "failed", "ended"].contains(&before.state.as_str())),
                                        // Out of date, unless the time it is compared with never was.
                                        Ordering::Less => before.checked > now,
                                    }
                                });
                                let Some(result) = taken else {
                                    prop_assert_eq!(job, before);
                                    continue;
                                };
                                prop_assert_eq!(
                                    (&job.id, &job.state, job.checked),
                                    (&before.id, &result.state, result.checked)
                                );
                                let which = index(job);
                                let (is_new, is_again) = models[which].finds(found[which].unwrap().0);
                                new.extend(is_new.then(|| job.clone()));
                                again.extend(is_again.then(|| job.clone()));
                            }
                            prop_assert_eq!(&alerts.new, &new);
                            prop_assert_eq!(&alerts.retry, &again);
                            notifying.push_back([alerts.new, alerts.retry].concat());
                        }
                        Event::Notified(shown) => {
                            let Some(alerts) = notifying.pop_front() else { continue };
                            let unsent: Vec<&Job> = alerts.iter().filter(|job| !shown[index(job)]).collect();
                            mark_unsent(&mut stored, &unsent);
                            for job in unsent {
                                // Once the job has moved on, its old news is not owed.
                                let model = &mut models[index(job)];
                                model.owed |= model.state == job.state;
                            }
                        }
                        Event::Remove(which) => stored.retain(|job| job.id != IDS[which]),
                    }
                }
            }

            #[test]
            fn checks_in_turn_try_each_notification_until_it_shows(
                checks in prop::collection::vec((state(), any::<bool>()), 1..40),
            ) {
                let mut stored = vec![job("a", "ssh", "running")];
                // For each stretch, the notifications tried in it.
                let mut tried: Vec<Vec<bool>> = Vec::new();
                let mut history = Vec::new();
                for (at, &(state, shows)) in (1..).zip(&checks) {
                    history.push(state);
                    tried.resize(stretches(&history).len(), Vec::new());
                    let alerts = merge(&mut stored, &[Job { checked: at, ..job("a", "ssh", state) }]);
                    for alert in alerts.new.iter().chain(&alerts.retry) {
                        prop_assert_eq!(&alert.state, state);
                        tried.last_mut().unwrap().push(shows);
                        if !shows {
                            mark_unsent(&mut stored, &[alert]);
                        }
                    }
                }
                for ((state, length), tried) in stretches(&history).into_iter().zip(tried) {
                    if !ALERTS.contains(&state) {
                        prop_assert!(tried.is_empty());
                        continue;
                    }
                    // Every check of the stretch tries, up to the first that shows it.
                    let shown = tried.iter().position(|shown| *shown);
                    prop_assert_eq!(tried.len(), shown.map_or(length, |first| first + 1), "{} {:?}", state, history);
                }
            }
        }
    }
}
