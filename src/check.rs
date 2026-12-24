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
/// A job is reported as one that cannot be checked after this many failed
/// checks in a row over this many seconds. Both, because the machine may sleep
/// between two checks, and an agent may check many times in a minute.
const UNKNOWN_CHECKS: i64 = 6;
const UNKNOWN_SECONDS: i64 = 30 * 60;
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

/// Whether nothing can change this job any more. Its log may be deleted, its
/// host switched off or its pid given to another process, and none of that is
/// news about it. An instance can start again and a kernel can run again.
fn is_settled(job: &Job) -> bool {
    is_over(&job.state) && matches!(job.kind.as_str(), "local" | "ssh")
}

/// Probes every job that can still change: local ones directly, remote ones in
/// parallel, each with a 60-second limit. Returns the jobs with their new
/// states.
pub fn probe_all(mut jobs: Vec<Job>, clock: &(impl Clock + Sync)) -> Vec<Job> {
    thread::scope(|scope| {
        // Each answer is dated as it arrives, not once the slower ones before
        // it are in: merge() goes by these times to tell which check is newer.
        let handles: Vec<_> = jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| !is_settled(job))
            .filter_map(|(index, job)| probe::command(job).map(|command| (index, command)))
            .map(|(index, command)| (index, scope.spawn(move || (run(&command), clock.now()))))
            .collect();
        let (now, asleep) = (clock.now(), clock.asleep());
        for job in &mut jobs {
            if is_settled(job) {
                job.checked = now;
            } else if job.kind == "local" {
                probe::evaluate_local(job, now, asleep);
            }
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

/// Copies the results onto the stored jobs (which may have changed while the
/// probes ran), and marks the notifications and downloads that they call for
/// as still to do. `now` is the wall clock, read under the lock.
pub fn merge(stored: &mut [Job], results: &[Job], now: i64) {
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
        job.checked = result.checked;
        // A check that failed takes nothing back from a job that is over.
        if is_settled(job) || (is_over(&job.state) && result.state == "unknown") {
            continue;
        }
        job.state = result.state.clone();
        job.detail = result.detail.clone();
        job.suspended = result.suspended;
        job.suspend_seen = result.suspend_seen;
        if result.activity > 0 {
            job.activity = result.activity;
        }
        if job.state == "unknown" {
            count_unknown(job);
            continue;
        }
        (job.unknown_since, job.unknown_checks, job.unknown_notified) = (0, 0, false);
        if job.unsent == "unknown" {
            job.unsent.clear();
        }
        if ALERTS.contains(&job.state.as_str()) && job.notified != job.state {
            job.notified = job.state.clone();
            job.unsent = job.state.clone();
            job.download_pending = output_download(job).is_some();
        } else if job.state == "running" {
            // Back to running, so the next stall gets its own notification,
            // and an unsent one about the last is stale. So is a download
            // of a run that has been replaced.
            job.notified.clear();
            job.unsent.clear();
            job.download_pending = false;
        }
    }
}

/// Counts a failed check, and asks for a notification once they have gone on
/// for long: nobody is watching the job then, which its user has to know.
fn count_unknown(job: &mut Job) {
    // A start still to come means that the clock was set back.
    if job.unknown_since == 0 || job.unknown_since > job.checked {
        (job.unknown_since, job.unknown_checks) = (job.checked, 0);
    }
    job.unknown_checks = job.unknown_checks.saturating_add(1);
    let long = job.checked.saturating_sub(job.unknown_since) >= UNKNOWN_SECONDS;
    if long && job.unknown_checks >= UNKNOWN_CHECKS && !job.unknown_notified {
        job.unknown_notified = true;
        // This takes the place of one that never showed, which is then new
        // again if the job is still in that state when it can be checked.
        if !job.unsent.is_empty() {
            job.notified.clear();
        }
        job.unsent = "unknown".into();
    }
}

/// Whether the job's state has yet to be shown in a notification.
pub fn is_owed(job: &Job) -> bool {
    !job.unsent.is_empty() && job.unsent == job.state
}

/// Merges the results under the store's lock, then does what they call for.
/// What is still to do is saved first and crossed off once done, so a check
/// that fails or is killed in between leaves it to the next one.
pub fn record(store: &Store, results: &[Job], clock: &impl Clock) -> Result<(), String> {
    store.update(|stored| merge(stored, results, clock.now()))?;
    let told = send_owed(store, notify);
    start_downloads(store, results, clock)?;
    told
}

/// Sends each notification that is owed. One that fails to show (no desktop
/// session yet, say) stays owed. A check killed after one was shown and before
/// that is saved shows it twice, which is better than never.
fn send_owed(store: &Store, send: impl Fn(&Job) -> bool) -> Result<(), String> {
    if !store.read()?.iter().any(is_owed) {
        return Ok(());
    }
    // One check at a time, reading the jobs again once it is its turn, so
    // checks that overlap never both send the same one.
    let _lock = store.lock_notifications()?;
    for job in store.read()?.iter().filter(|job| is_owed(job)) {
        if send(job) {
            store.update(|stored| {
                for shown in stored.iter_mut().filter(|stored| stored.id == job.id && stored.unsent == job.unsent) {
                    shown.unsent.clear();
                }
            })?;
        }
    }
    Ok(())
}

/// Says once, for each version of a jobs.json that cannot be read, that no job
/// is being watched. The timer's journal alone would leave that unnoticed.
pub fn report_damage(store: &Store, message: &str) {
    let Ok(_lock) = store.lock_notifications() else { return };
    let version = format!("{message}\n{:?}\n", probe::mtime(store.path()));
    if std::fs::read_to_string(store.damage_path()).is_ok_and(|told| told == version) {
        return;
    }
    if send("Deadbeat is not watching any job", message, true) {
        let _ = std::fs::write(store.damage_path(), version);
    }
}

/// Starts a job for each output that has yet to be fetched. One that cannot
/// start stays pending, and the next check tries it again.
///
/// Each download is claimed in jobs.json before its command may run, so a
/// check that dies part way leaves a record of it. The next check adopts the
/// download if it started, and starts it again if it never did.
fn start_downloads(store: &Store, results: &[Job], clock: &impl Clock) -> Result<(), String> {
    // While Kaggle cannot be reached a download would only fail, so it waits
    // for a check that worked.
    let reached = |job: &Job| results.iter().any(|result| result.id == job.id && result.state == job.state);
    let pending = |job: &Job| {
        job.download_pending && job.download_claim.is_none() && output_download(job).is_some() && reached(job)
    };
    if !store.read()?.iter().any(|job| pending(job) || job.download_claim.is_some()) {
        return Ok(());
    }
    // One check at a time, reading the jobs again once it is its turn, so
    // checks that overlap never both start the same download.
    let _lock = store.lock_downloads()?;
    for job in store.read()?.iter().filter(|job| job.download_claim.is_some()) {
        let Some(download) = job.download_claim.as_deref() else { continue };
        let started = has_started(download);
        store.update(|jobs| {
            let claimed = |source: &Job| source.id == job.id && source.download_claim.as_deref() == Some(download);
            let Some(source) = jobs.iter_mut().find(|source| claimed(source)) else { return };
            source.download_claim = None;
            if started {
                source.download_pending = false;
                jobs.push(download.clone());
            }
        })?;
    }
    for job in store.read()?.iter().filter(|job| pending(job)) {
        let Some((name, command, dir)) = output_download(job) else { continue };
        let claim = |jobs: &mut Vec<Job>, download: &Job| {
            let source = jobs.iter_mut().find(|source| source.id == job.id && source.download_pending);
            let source = source.ok_or("the job was removed or runs again")?;
            if source.download_claim.is_some() {
                return Err("another check is starting it".to_string());
            }
            source.download_claim = Some(Box::new(download.clone()));
            Ok(())
        };
        // A job of its own, so a slow or failed download is watched and
        // announced like anything else. It is saved, no longer pending and
        // no longer claimed in one step.
        let started = std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {dir}: {e}")).and_then(|()| {
            crate::cli::start_and_save(
                store,
                &name,
                &command,
                Path::new(&dir),
                60,
                clock,
                Some(&claim),
                |jobs, download| {
                    let claimed =
                        |source: &Job| source.download_claim.as_ref().is_some_and(|claim| claim.id == download.id);
                    let source = jobs.iter_mut().find(|source| claimed(source)).ok_or("the claim was lost")?;
                    source.download_claim = None;
                    if !source.download_pending {
                        return Err("the job runs again".to_string());
                    }
                    source.download_pending = false;
                    jobs.push(download);
                    Ok(())
                },
            )
        });
        if let Err(message) = started {
            complain(&format!("cannot fetch the output of {}: {message}", job.name));
        }
    }
    Ok(())
}

/// Whether the command of a claimed download got past its gate. Its shell
/// opens the log once it may run, and writes the exit code when it ends. One
/// still alive without either may have just been let through, so it gets a
/// moment; one that was never let through leaves as soon as its pipe closes.
fn has_started(download: &Job) -> bool {
    let seen = || Path::new(download.text("log")).exists() || Path::new(download.text("exit")).exists();
    let pid = download.number("pid");
    for _ in 0..2000 {
        if seen() || probe::start_ticks(pid) != download.text("ticks") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    seen()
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
        "unknown" => format!("{} cannot be checked", job.name),
        _ => format!("{} has ended", job.name),
    }
}

/// notify-send's arguments. The -- matters: a log line such as "--- epoch 3"
/// or "--help" is otherwise read as an option, and the notification is lost.
/// So it is with a NUL, which no argument can hold.
fn notify_args(title: &str, detail: &str, urgent: bool) -> Vec<String> {
    let urgency = if urgent { "critical" } else { "normal" };
    let [title, detail] = [title, detail].map(terminal_text);
    ["-a", "Deadbeat", "-i", "deadbeat", "-u", urgency, "--", &title, &detail].map(String::from).to_vec()
}

/// Whether the notification for the job's state was shown.
fn notify(job: &Job) -> bool {
    send(&title(job), &job.detail, matches!(job.state.as_str(), "failed" | "stalled" | "unknown"))
}

/// Whether the notification was shown.
fn send(title: &str, detail: &str, urgent: bool) -> bool {
    // An AppImage parent (T3 Code, for one) leaks its LD_LIBRARY_PATH, and
    // notify-send then loads the wrong libnotify and dies.
    let status = Command::new("notify-send")
        .env_remove("LD_LIBRARY_PATH")
        .args(notify_args(title, detail, urgent))
        .stdin(Stdio::null())
        // Nothing notify-send prints may land in check --json's output.
        .stdout(Stdio::null())
        .status();
    // To stderr, so the timer's journal shows whether each notification went
    // out; --json output on stdout stays clean.
    match status {
        Ok(status) if status.success() => {
            complain(&format!("notified \"{}\"", title));
            return true;
        }
        Ok(status) => complain(&format!("notify-send failed ({status}) for \"{}\"; will retry", title)),
        Err(e) => complain(&format!("cannot run notify-send ({e}) for \"{}\"; will retry", title)),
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

    /// The notifications a check sends: for a change it found, and those
    /// that an earlier one could not show.
    struct Alerts {
        new: Vec<Job>,
        retry: Vec<Job>,
    }

    /// A merge long after every check: the clock was never set back. Every
    /// notification then shows.
    fn merge(stored: &mut [Job], results: &[Job]) -> Alerts {
        merge_at(stored, results, i64::MAX)
    }

    fn merge_at(stored: &mut [Job], results: &[Job], now: i64) -> Alerts {
        let before = stored.to_vec();
        super::merge(stored, results, now);
        let mut alerts = Alerts { new: Vec::new(), retry: Vec::new() };
        for (job, before) in stored.iter_mut().zip(before).filter(|(job, _)| is_owed(job)) {
            let again = before.unsent == job.unsent;
            job.unsent.clear();
            if again { &mut alerts.retry } else { &mut alerts.new }.push(job.clone());
        }
        alerts
    }

    /// Takes back that these notifications were shown.
    fn mark_unsent(stored: &mut [Job], unsent: &[&Job]) {
        for job in stored.iter_mut() {
            if unsent.iter().any(|u| u.id == job.id && u.state == job.notified) {
                job.unsent = job.notified.clone();
            }
        }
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
        merge(&mut jobs, &[Job { checked: 60, ..running }]);
        assert!(!jobs[0].download_pending);
        // Once started, the same ending does not ask for it again.
        let results: Vec<Job> = results.into_iter().map(|job| Job { checked: 90, ..job }).collect();
        merge(&mut jobs, &results);
        assert!(jobs[0].download_pending);
        jobs[0].download_pending = false;
        merge(&mut jobs, &results);
        assert!(!jobs[0].download_pending);
    }

    /// A clock that removes every job when it is read, which is after the
    /// download's shell has started and before it is claimed or saved.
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
        start_downloads(&store, &store.load(), &Removes(&store)).unwrap();
        assert_eq!(store.read().unwrap(), []);
    }

    /// A done kernel whose output is owed, and a stand-in kaggle CLI that
    /// counts the downloads it is asked for.
    fn owed_download(dir: &Path) -> (Store, Job, std::path::PathBuf) {
        let store = Store::new(dir.join("state"));
        let (cli, count) = (dir.join("kaggle"), dir.join("downloads"));
        std::fs::write(&cli, format!("#!/bin/sh\necho >>'{}'\n", count.display())).unwrap();
        std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let spec = serde_json::json!({"kernel": "me/train", "cli": cli, "output": dir.join("out")});
        let done = Job { download_pending: true, ..with_spec(job("a", "kaggle", "done"), &spec) };
        store.update(|jobs| jobs.push(done.clone())).unwrap();
        (store, done, count)
    }

    fn downloads(count: &Path) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !count.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Long enough for a second one to show up, were there one.
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::fs::read_to_string(count).map_or(0, |text| text.lines().count())
    }

    #[test]
    fn a_download_runs_only_once_its_claim_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _, count) = owed_download(dir.path());
        let marker = dir.path().join("ran");
        let command = ["touch".to_string(), marker.display().to_string()];
        let refuse: crate::cli::Claim = &|_, _| Err("full disk".into());
        let started = crate::cli::start_and_save(
            &store,
            "x",
            &command,
            dir.path(),
            60,
            &Stopped { now: 5000, asleep: 0 },
            Some(refuse),
            |_, _| Ok(()),
        );
        assert_eq!(started.err().as_deref(), Some("full disk"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!marker.exists(), "the command ran without a claim");
        assert_eq!(downloads(&count), 0);
    }

    #[test]
    fn a_claimed_download_that_started_is_adopted_not_started_again() {
        // A check claimed the download, let it start, and died before saving
        // its job. The command is still running.
        let dir = tempfile::tempdir().unwrap();
        let (store, done, count) = owed_download(dir.path());
        let mut running = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = i64::from(running.id());
        let log = dir.path().join("d.log");
        std::fs::write(&log, "").unwrap();
        let spec = serde_json::json!({"pid": pid, "ticks": probe::start_ticks(pid), "log": log, "exit": dir.path().join("d.exit")});
        let download = with_spec(job("d", "local", "running"), &spec);
        store.update(|jobs| jobs[0].download_claim = Some(Box::new(download.clone()))).unwrap();

        start_downloads(&store, &[done], &Stopped { now: 5000, asleep: 0 }).unwrap();
        let jobs = store.read().unwrap();
        assert_eq!(jobs.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), ["a", "d"]);
        assert!(!jobs[0].download_pending && jobs[0].download_claim.is_none());
        assert_eq!(downloads(&count), 0, "a second download started");
        running.kill().unwrap();
        running.wait().unwrap();
    }

    #[test]
    fn a_claimed_download_that_never_started_is_started_once() {
        // A check claimed the download and died before letting it start, so
        // its shell left without running anything.
        let dir = tempfile::tempdir().unwrap();
        let (store, done, count) = owed_download(dir.path());
        let spec =
            serde_json::json!({"pid": 99_999_999, "log": dir.path().join("d.log"), "exit": dir.path().join("d.exit")});
        let download = with_spec(job("d", "local", "running"), &spec);
        store.update(|jobs| jobs[0].download_claim = Some(Box::new(download))).unwrap();

        start_downloads(&store, std::slice::from_ref(&done), &Stopped { now: 5000, asleep: 0 }).unwrap();
        start_downloads(&store, &[done], &Stopped { now: 5000, asleep: 0 }).unwrap();
        let jobs = store.read().unwrap();
        assert_eq!(jobs.len(), 2);
        assert_ne!(jobs[1].id, "d");
        assert!(!jobs[0].download_pending && jobs[0].download_claim.is_none());
        assert_eq!(downloads(&count), 1);
    }

    #[test]
    fn notification_text_is_never_read_as_options() {
        let job = Job { name: "-x".into(), state: "stalled".into(), detail: "--help".into(), ..Job::default() };
        let args = notify_args(&title(&job), &job.detail, true);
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
        super::merge(&mut jobs, &[job("gone", "ssh", "failed"), stale], i64::MAX);
        // No result for the first job, so nothing about it changes.
        let found = Job { unknown_since: 70, unknown_checks: 1, ..found };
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
        assert_eq!(merge_at(&mut jobs, std::slice::from_ref(&failed), 1301).new.len(), 1);
        assert_eq!((jobs[0].state.as_str(), jobs[0].checked), ("failed", 1300));
        // From there on an overlapping check's older result is dropped again.
        let older = Job { checked: 1290, ..job("a", "ssh", "running") };
        assert_eq!(merge_at(&mut jobs, &[older], 1302).new.len(), 0);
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
    fn only_what_was_shown_is_crossed_off() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let owes = |id: &str, state: &str| Job { unsent: "done".into(), ..job(id, "git", state) };
        store.update(|jobs| jobs.extend([owes("a", "done"), owes("b", "done"), owes("c", "unknown"), job("d", "git", "done")])).unwrap();
        let sent = std::cell::RefCell::new(Vec::new());
        send_owed(&store, |job| {
            sent.borrow_mut().push(job.id.clone());
            job.id == "a"
        })
        .unwrap();
        assert_eq!(*sent.borrow(), ["a", "b"]);
        let unsent: Vec<_> = store.load().into_iter().map(|job| job.unsent).collect();
        assert_eq!(unsent, ["", "done", "done", ""]);
    }

    #[test]
    fn a_job_that_cannot_be_checked_for_long_is_announced_once() {
        let unknown = |at: i64| Job { checked: at, ..job("a", "ssh", "unknown") };
        let mut jobs = vec![Job { notified: "stalled".into(), ..job("a", "ssh", "stalled") }];
        // Half an hour of failed checks, every five minutes.
        for at in (1000..2800).step_by(300) {
            assert!(merge(&mut jobs, &[unknown(at)]).new.is_empty(), "{at}");
        }
        let alerts = merge(&mut jobs, &[unknown(2800)]);
        assert_eq!((alerts.new.len(), alerts.new[0].state.as_str()), (1, "unknown"));
        // One that did not show is still owed, and one that did is not.
        jobs[0].unsent = "unknown".into();
        assert_eq!(merge(&mut jobs, &[unknown(3100)]).retry.len(), 1);
        let alerts = merge(&mut jobs, &[unknown(90_000)]);
        assert!(alerts.new.is_empty() && alerts.retry.is_empty());
        // Back in the stall that was announced before, which is no news.
        let alerts = merge(&mut jobs, &[Job { checked: 90_300, ..job("a", "ssh", "stalled") }]);
        assert!(alerts.new.is_empty() && alerts.retry.is_empty());
        assert_eq!((jobs[0].unknown_since, jobs[0].unknown_checks, jobs[0].unknown_notified), (0, 0, false));
    }

    #[test]
    fn a_night_asleep_or_a_burst_of_checks_is_not_long() {
        // One check fails as the lid closes and one before the network is back.
        let mut jobs = vec![job("a", "ssh", "running")];
        for at in [1000, 30_000, 30_005] {
            assert!(merge(&mut jobs, &[Job { checked: at, ..job("a", "ssh", "unknown") }]).new.is_empty());
        }
        let mut jobs = vec![job("a", "ssh", "running")];
        for at in 1000..1100 {
            assert!(merge(&mut jobs, &[Job { checked: at, ..job("a", "ssh", "unknown") }]).new.is_empty());
        }
    }

    #[test]
    fn a_stall_that_never_showed_is_announced_when_the_job_can_be_checked_again() {
        let mut jobs = vec![Job { notified: "stalled".into(), unsent: "stalled".into(), ..job("a", "ssh", "stalled") }];
        for at in (1000..=2800).step_by(300) {
            super::merge(&mut jobs, &[Job { checked: at, ..job("a", "ssh", "unknown") }], i64::MAX);
        }
        assert_eq!(jobs[0].unsent, "unknown");
        assert_eq!(merge(&mut jobs, &[Job { checked: 3100, ..job("a", "ssh", "stalled") }]).new.len(), 1);
    }

    #[test]
    fn a_finished_job_stays_as_it_ended() {
        for (kind, later) in [("local", "failed"), ("ssh", "stalled"), ("ssh", "unknown"), ("ec2", "unknown"), ("kaggle", "unknown")] {
            let done = Job { detail: "epoch 9".into(), notified: "done".into(), ..job("a", kind, "done") };
            let mut jobs = vec![done.clone()];
            merge(&mut jobs, &[Job { checked: 60, detail: "other".into(), ..job("a", kind, later) }]);
            assert_eq!(jobs, [Job { checked: 60, ..done }], "{kind} {later}");
        }
        // A kernel can run again.
        let mut jobs = vec![Job { notified: "done".into(), ..job("a", "kaggle", "done") }];
        merge(&mut jobs, &[Job { checked: 60, ..job("a", "kaggle", "running") }]);
        assert_eq!(merge(&mut jobs, &[Job { checked: 90, ..job("a", "kaggle", "done") }]).new.len(), 1);
    }

    #[test]
    fn a_finished_job_is_not_probed() {
        // No such log or exit file, which would make it one that failed.
        let done = Job { detail: "epoch 9".into(), ..job("a", "local", "done") };
        let ended = job("b", "ssh", "ended");
        let checked = probe_all(vec![done.clone(), ended.clone()], &Stopped { now: 5000, asleep: 0 });
        assert_eq!(checked, [Job { checked: 5000, ..done }, Job { checked: 5000, ..ended }]);
    }

    #[test]
    fn each_alert_has_its_own_title_and_urgency() {
        for (state, title, urgency) in [
            ("stalled", "train has stalled", "critical"),
            ("done", "train is done", "normal"),
            ("failed", "train failed", "critical"),
            ("ended", "train has ended", "normal"),
            ("unknown", "train cannot be checked", "critical"),
        ] {
            let expected = ["-a", "Deadbeat", "-i", "deadbeat", "-u", urgency, "--", title, "epoch 3"];
            assert_eq!(notify_args(&super::title(&job("train", "ssh", state)), "epoch 3", urgency == "critical"), expected);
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
        /// Only the first is settled once it is over.
        const JOBS: [(&str, &str); 3] = [("a", "ssh"), ("b", "kaggle"), ("c", "git")];

        #[derive(Clone, Debug)]
        enum Event {
            /// A check saves what it found: how far the clock moved, and for
            /// each job, a state and how long ago its answer came, or nothing
            /// for a job it did not know.
            Save { clock: i64, found: Vec<Option<(&'static str, i64)>> },
            /// A check sends what is owed, and which of it shows.
            Send([bool; 3]),
            /// The user removes a job.
            Remove(usize),
        }

        fn event() -> impl Strategy<Value = Event> {
            // Too little time in all for failed checks to be announced.
            let clock = prop_oneof![
                9 => 0..20_i64,
                // The clock is corrected, by seconds or by a time zone.
                1 => -60..0_i64,
                1 => -20_000..0_i64,
            ];
            let state = prop::sample::select(STATES.to_vec());
            let found = prop::collection::vec(prop::option::weighted(0.9, (state, 0..60_i64)), JOBS.len());
            prop_oneof![
                8 => (clock, found).prop_map(|(clock, found)| Event::Save { clock, found }),
                6 => any::<[bool; 3]>().prop_map(Event::Send),
                1 => (0..JOBS.len()).prop_map(Event::Remove),
            ]
        }

        /// What the user is owed about one job.
        #[derive(Clone, Copy)]
        struct Model {
            /// the state it was last known to be in
            state: &'static str,
            /// whether that has yet to be shown
            owed: bool,
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

            #[test]
            fn overlapping_checks_announce_each_change_once_it_shows_and_never_again(
                events in prop::collection::vec(event(), 1..60),
            ) {
                let mut now = 1_000_000;
                let mut stored: Vec<Job> = JOBS.iter().map(|(id, kind)| job(id, kind, "running")).collect();
                let mut models = [Model { state: "running", owed: false }; JOBS.len()];
                let index = |job: &Job| JOBS.iter().position(|(id, _)| *id == job.id).unwrap();
                for event in events {
                    match event {
                        Event::Save { clock, found } => {
                            now += clock;
                            let results: Vec<Job> = JOBS
                                .iter()
                                .zip(&found)
                                .filter_map(|((id, kind), found)| {
                                    found.map(|(state, ago)| Job { checked: now - ago, ..job(id, kind, state) })
                                })
                                .collect();
                            let before = stored.clone();
                            super::super::merge(&mut stored, &results, now);

                            prop_assert_eq!(stored.len(), before.len());
                            for (job, before) in stored.iter().zip(&before) {
                                let which = index(job);
                                let over = ["done", "failed", "ended"].contains(&before.state.as_str());
                                let result = found[which].map(|(state, ago)| (state, now - ago));
                                let taken = result.filter(|(state, checked)| match checked.cmp(&before.checked) {
                                    Ordering::Greater => true,
                                    // In the same second, an ending is the newer of the two.
                                    Ordering::Equal => !(over && ["running", "stalled"].contains(state)),
                                    // Out of date, unless the time it is compared with never was.
                                    Ordering::Less => before.checked > now,
                                });
                                let Some((state, checked)) = taken else {
                                    prop_assert_eq!(job, before);
                                    continue;
                                };
                                prop_assert_eq!(job.checked, checked);
                                if over && (which == 0 || state == "unknown") {
                                    prop_assert_eq!(&job.state, &before.state);
                                    continue;
                                }
                                prop_assert_eq!(&job.state, state);
                                // A failed check says nothing about the job.
                                if state != "unknown" && state != models[which].state {
                                    models[which] = Model { state, owed: ALERTS.contains(&state) };
                                }
                            }
                        }
                        Event::Send(shown) => {
                            for job in &mut stored {
                                let which = index(job);
                                let model = &mut models[which];
                                prop_assert_eq!(is_owed(job), model.owed && job.state != "unknown", "{:?}", job);
                                if is_owed(job) && shown[which] {
                                    job.unsent.clear();
                                    model.owed = false;
                                }
                            }
                        }
                        Event::Remove(which) => stored.retain(|job| job.id != JOBS[which].0),
                    }
                }
            }
        }
    }
}
