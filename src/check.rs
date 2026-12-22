//! Checking every job at once, and the notifications that come out of it.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use crate::clock::Clock;
use crate::probe;
use crate::store::{Job, Store};

const ALERTS: [&str; 4] = ["stalled", "done", "failed", "ended"];

/// Probes every job: local ones directly, remote ones in parallel, each with
/// a 60-second limit. Returns the jobs with their new states.
pub fn probe_all(mut jobs: Vec<Job>, clock: &impl Clock) -> Vec<Job> {
    let handles: Vec<_> = jobs
        .iter()
        .enumerate()
        .filter_map(|(index, job)| probe::command(job).map(|command| (index, command)))
        .map(|(index, command)| (index, thread::spawn(move || run(command))))
        .collect();
    let (now, asleep) = (clock.now(), clock.asleep());
    for job in jobs.iter_mut().filter(|job| job.kind == "local") {
        probe::evaluate_local(job, now, asleep);
    }
    for (index, handle) in handles {
        let (code, out, err) = handle.join().unwrap_or((255, Vec::new(), b"probe crashed".to_vec()));
        probe::evaluate(&mut jobs[index], code, &out, &err, clock.now());
    }
    jobs
}

fn run(command: probe::Command) -> (i32, Vec<u8>, Vec<u8>) {
    // timeout(1) kills a hung ssh or API call and exits 124; nothing here may
    // prompt, because nobody is there to answer.
    // --kill-after: a probe that ignores TERM would otherwise hold up the
    // whole check, and every other job's notification with it.
    let output = Command::new("timeout")
        .args(["--kill-after=10", "60"])
        .arg(&command.program)
        .args(&command.args)
        // gh hangs on a locked keyring; with no D-Bus it reads hosts.yml.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("GH_PROMPT_DISABLED", "1")
        .env("AWS_PAGER", "")
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let code = output.status.code().unwrap_or(255);
            let err = match code {
                124 => b"Timed out after 60 seconds".to_vec(),
                127 => format!("{} not found", command.program).into_bytes(),
                _ => output.stderr,
            };
            (code, output.stdout, err)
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
/// here, under the lock, so overlapping checks never both send it.
pub fn merge(stored: &mut [Job], results: &[Job]) -> Alerts {
    let mut alerts = Alerts::default();
    for job in stored.iter_mut() {
        let Some(result) = results.iter().find(|r| r.id == job.id) else { continue };
        // A check that overlapped this one, say the panel's and the timer's,
        // may have saved a newer result while this one's probes ran. Taking
        // the older one would undo it, and announce the same change twice.
        if result.checked < job.checked {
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
            alerts.new.push(job.clone());
        } else if job.state == "running" {
            // Back to running, so the next stall gets its own notification,
            // and an unsent one about the last is stale.
            job.notified.clear();
            job.unsent.clear();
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
    let alerts = store.update(|stored| merge(stored, results))?;
    let unsent: Vec<&Job> = alerts.new.iter().chain(&alerts.retry).filter(|job| !notify(job)).collect();
    if !unsent.is_empty() {
        store.update(|stored| mark_unsent(stored, &unsent))?;
    }
    // Only for a new ending: a retried notification must not fetch twice.
    for job in &alerts.new {
        if let Some((name, command, dir)) = output_download(job) {
            // A job of its own, so a slow or failed download is watched and
            // announced like anything else.
            let started = std::fs::create_dir_all(&dir)
                .map_err(|e| format!("cannot create {dir}: {e}"))
                .and_then(|()| crate::cli::start(store, &name, &command, Path::new(&dir), 60, clock));
            if let Err(message) = started {
                eprintln!("deadbeat: cannot fetch the output of {}: {message}", job.name);
            }
        }
    }
    Ok(())
}

/// Marks the notifications that failed to show, unless the job has moved on
/// since: removed, or into another state.
fn mark_unsent(stored: &mut [Job], unsent: &[&Job]) {
    for job in stored.iter_mut() {
        if unsent.iter().any(|u| u.id == job.id && u.state == job.state && job.notified == job.state) {
            job.unsent = job.state.clone();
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
    let command = [job.text("cli"), "kernels", "output", job.text("kernel"), "-p", dir, "-o"];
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
fn notify_args(job: &Job) -> Vec<String> {
    let urgency = if job.state == "failed" || job.state == "stalled" { "critical" } else { "normal" };
    ["-a", "Deadbeat", "-i", "deadbeat", "-u", urgency, "--", &title(job), &job.detail].map(String::from).to_vec()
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
            eprintln!("deadbeat: notified \"{}\"", title(job));
            return true;
        }
        Ok(status) => eprintln!("deadbeat: notify-send failed ({status}) for \"{}\"; will retry", title(job)),
        Err(e) => eprintln!("deadbeat: cannot run notify-send ({e}) for \"{}\"; will retry", title(job)),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(empty.is_empty());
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
        assert!(jobs[0].unsent.is_empty());
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&stalled)).retry.len(), 0);

        // Failed again, and a failed check in between: still owed.
        mark_unsent(&mut jobs, &[&stalled]);
        let unknown = Job { state: "unknown".into(), ..stored.clone() };
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&unknown)).retry.len(), 0);
        assert_eq!(merge(&mut jobs, std::slice::from_ref(&stalled)).retry.len(), 1);

        // Back to running, the unsent stall is stale and dropped.
        mark_unsent(&mut jobs, &[&stalled]);
        merge(&mut jobs, std::slice::from_ref(&stored));
        assert!(jobs[0].unsent.is_empty());

        // A job that moved on before the failure is marked is left alone.
        let alerts = merge(&mut jobs, std::slice::from_ref(&stalled));
        merge(&mut jobs, &[Job { state: "done".into(), ..stored }]);
        mark_unsent(&mut jobs, &[&alerts.new[0]]);
        assert!(jobs[0].unsent.is_empty());
    }

    #[test]
    fn kaggle_output_is_fetched_when_the_kernel_ends() {
        let spec = serde_json::json!({"kernel": "me/train", "cli": "/v/kaggle", "output": "/out"});
        let mut job = Job { name: "train".into(), kind: "kaggle".into(), state: "done".into(), ..Job::default() };
        job.spec = spec.as_object().unwrap().clone();
        let (name, command, dir) = output_download(&job).unwrap();
        assert_eq!((name.as_str(), dir.as_str()), ("train output", "/out"));
        assert_eq!(command, ["/v/kaggle", "kernels", "output", "me/train", "-p", "/out", "-o"]);
        job.state = "failed".into();
        assert!(output_download(&job).is_some());
        job.state = "stalled".into();
        assert!(output_download(&job).is_none());
        job.state = "done".into();
        job.spec.remove("output");
        assert!(output_download(&job).is_none());
    }

    #[test]
    fn notification_text_is_never_read_as_options() {
        let job = Job { name: "-x".into(), state: "stalled".into(), detail: "--help".into(), ..Job::default() };
        let args = notify_args(&job);
        assert_eq!(args[args.len() - 3..], ["--", "-x has stalled", "--help"]);
    }

    #[test]
    fn a_missing_program_is_named() {
        let (code, _, err) = run(probe::Command { program: "deadbeat-no-such-tool".into(), args: vec![] });
        assert_eq!(code, 127);
        assert_eq!(String::from_utf8_lossy(&err), "deadbeat-no-such-tool not found");
    }
}
