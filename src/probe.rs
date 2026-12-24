//! How each kind of job is checked.
//!
//! A remote kind is one command (ssh, aws, gh or kaggle) whose output
//! `evaluate` turns into a state; a local job is read straight from /proc and
//! its own files.
//! Everything here is pure apart from the files a local job reads, so the
//! tests drive it with canned output.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::store::Job;

/// The ssh probe prints this before its answer, so anything a login script
/// prints first is skipped rather than read as the answer.
const SSH_MARKER: &str = "@deadbeat";

/// The most the ssh probe sends of a log's last lines.
const SSH_LOG_BYTES: u32 = 16_384;

pub struct Command {
    pub program: String,
    pub args: Vec<String>,
}

pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Quotes a word for whatever shell a remote user logs in with. fish reads a
/// backslash inside single quotes as an escape and sh does not, so every
/// backslash goes outside them, where both read two as one.
fn login_shell_quote(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\\') {
            out += "'\\";
            out.push(c);
            out.push('\'');
        } else {
            out.push(c);
        }
    }
    out + "'"
}

/// A path for a remote shell, keeping a leading ~/ working.
pub fn remote_path(path: &str) -> String {
    if path == "~" {
        "\"$HOME\"".into()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_quote(rest))
    } else {
        shell_quote(path)
    }
}

/// The last meaningful line of some output: after the last carriage return
/// (progress bars), without colour codes, cut to 200 characters.
pub fn last_line(text: &[u8]) -> String {
    // The end of a long log may start inside a character, which leaves up to
    // three bytes that are no use without the first.
    let cut = text.iter().take(3).take_while(|byte| (0x80..0xc0).contains(*byte)).count();
    let text = &text[cut..];
    // A log truncated under its writer has a run of NULs, which no argument
    // to notify-send can hold.
    let text = String::from_utf8_lossy(text).replace('\0', "");
    let lines = text.rsplit('\n').map(|line| line.rsplit('\r').find(|s| !s.is_empty()).unwrap_or(""));
    // Where every line is blank, a progress bar cleared itself; its last
    // state is better than nothing.
    lines
        .chain(text.rsplit(['\n', '\r']))
        .map(|line| printable(&line.replace('\t', " ")))
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// Text fit for a detail, whoever wrote it: on one line, with no escape
/// sequences or control characters but tabs, and at most 200 characters.
fn printable(text: &str) -> String {
    let text = strip_ansi(text).replace(['\n', '\r'], " ");
    let text: String = text.chars().filter(|ch| *ch == '\t' || !ch.is_control()).collect();
    let short: String = text.trim().chars().take(200).collect();
    short.trim_end().into()
}

/// Drops terminal escape sequences: colours, cursor moves, charsets, titles
/// and links.
fn strip_ansi(text: &str) -> String {
    let mut parts = text.split('\x1b').peekable();
    let mut out = parts.next().unwrap_or("").to_string();
    while let Some(part) = parts.next() {
        out += after_escape(part, parts.peek().is_some_and(|next| next.starts_with('\\')));
    }
    out
}

/// What is left of the text between an escape character and the next once the
/// sequence it starts is dropped. `closed` is whether the next escape is the
/// ESC \ that ends a string. A sequence cut short gives up only what can be
/// no text of the line.
fn after_escape(part: &str, closed: bool) -> &str {
    let mut chars = part.chars();
    let Some(kind) = chars.next() else { return "" };
    let rest = chars.as_str();
    let without_first = |text, last: fn(char) -> bool| str::strip_prefix(text, last).unwrap_or(text);
    match kind {
        '[' => {
            // Every parameter byte: digits, and the separators : ; < = > ?
            let rest = rest.trim_start_matches(|c| ('0'..='?').contains(&c));
            let rest = rest.trim_start_matches(|c| (' '..='/').contains(&c));
            without_first(rest, |c| ('@'..='~').contains(&c))
        }
        // Strings: a title or a link, which a bell may end too, and what
        // tmux, graphics protocols and the like are sent.
        ']' if rest.contains('\x07') => rest.split_once('\x07').map_or("", |(_, after)| after),
        ']' | 'P' | 'X' | '^' | '_' | 'k' if closed => "",
        ']' => rest.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches(';'),
        // A charset, as in the ESC ( B that `tput sgr0` prints before its reset.
        ' '..='/' => without_first(rest, |c| ('0'..='~').contains(&c)),
        // All that is defined of the two-character ones.
        '0'..='_' | 'c' | 'n' | 'o' | '|' | '}' | '~' => rest,
        _ => part,
    }
}

/// Why a check failed, in one line. `aws` is whether AWS can be behind it
/// (ec2, and ssh through SSM); gh and kaggle errors that mention an expired
/// token are about their own sign-in.
pub fn error_text(err: &[u8], code: i32, aws: bool) -> String {
    let text = String::from_utf8_lossy(err);
    if !aws {
        let line = last_line(err);
        return if line.is_empty() { format!("Exited with code {code}") } else { line };
    }
    // Hosts behind SSM and every aws call fail this way once `aws login` has
    // run out; say what to do rather than echo the CLI's noise.
    // sshd says "expired" too, of a password, an account or a certificate.
    let session_expired = text.to_lowercase().lines().any(|line| {
        line.contains("expired") && ["token", "session", "request", "credential"].iter().any(|word| line.contains(word))
    });
    if session_expired || text.contains("aws login") {
        return "AWS session ended; run aws login".into();
    }
    if text.contains("Unable to locate credentials") {
        return "No AWS credentials; run aws login".into();
    }
    let line = last_line(err);
    if line.is_empty() { format!("Exited with code {code}") } else { line }
}

/// Kaggle's own errors are a page of sign-in help (on stdout) or a paragraph
/// about benchmark slugs (on stderr); this keeps the part that says what to do.
fn kaggle_error(out: &[u8], err: &[u8], code: i32) -> String {
    let text = String::from_utf8_lossy(out) + String::from_utf8_lossy(err);
    if text.contains("Authentication required") {
        "Not signed in to Kaggle; run kaggle auth login".into()
    } else if text.contains("Cannot access kernel") {
        "Cannot access the kernel; check its slug".into()
    } else if text.contains("401 Client Error") || text.contains("Unauthorized") {
        "Kaggle refused the credentials; run kaggle auth login".into()
    } else {
        error_text(if err.is_empty() { out } else { err }, code, false)
    }
}

/// The kernel's start time of a process, so a reused PID is not mistaken for
/// the job. Empty when the process is gone, or has exited and waits as a
/// zombie for a parent to reap it.
pub fn start_ticks(pid: i64) -> String {
    if pid <= 0 {
        return String::new();
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return String::new();
    };
    // The command name is in parentheses and may hold spaces, so count fields
    // from the last ')'. Start time is field 22, the 20th after it.
    let Some(close) = stat.rfind(')') else { return String::new() };
    let fields: Vec<&str> = stat.get(close + 2..).unwrap_or("").split(' ').collect();
    if matches!(fields.first(), Some(&("Z" | "X"))) {
        return String::new();
    }
    fields.get(19).unwrap_or(&"").to_string()
}

/// The command that checks a remote job. None for a local job.
pub fn command(job: &Job) -> Option<Command> {
    let owned = |items: &[&str]| items.iter().map(ToString::to_string).collect::<Vec<_>>();
    match job.kind.as_str() {
        "ssh" => {
            let pid = job.number("pid");
            // kill -0 also fails for a live process of another user (one run
            // under sudo), so /proc has the last word where there is one. It
            // also tells a zombie, unless another thread outlives the first.
            // With no /proc, or one that hides other users' files, no State
            // is found and the process counts as alive.
            let pid_check = if pid > 0 {
                format!(
                    "p=/proc/{pid}; if {{ kill -0 {pid} 2>/dev/null || [ -d $p ]; }} && \
                     {{ ! grep -qs \"^State:[[:space:]]*[ZX]\" $p/status || \
                     grep -qs \"^State:[[:space:]]*[^ZX[:space:]]\" $p/task/*/status; }}; \
                     then echo alive; else echo dead; fi"
                )
            } else {
                "echo -".into()
            };
            // A blank line first, in case a login script printed one without its
            // newline. After the marker, one line each: the remote clock, the log's
            // mtime (-1 when missing; -L so a latest.log symlink gives its
            // target's), whether the process lives, then the log's last lines.
            // Those are cut by bytes too: a progress bar that only returns to
            // the start of its line makes the whole log one line.
            let script = format!(
                "f={}; echo; echo {SSH_MARKER}; date +%s; \
                 if [ -e \"$f\" ]; then stat -L -c %Y -- \"$f\"; else echo -1; fi; \
                 {pid_check}; [ -e \"$f\" ] && tail -n 3 -- \"$f\" | tail -c {SSH_LOG_BYTES}; true",
                remote_path(job.text("log"))
            );
            // No shared connection: with ControlPersist the proxy runs in a
            // background master, and an SSM host's "session has expired"
            // error from aws never reaches us, leaving only "Connection closed".
            // ControlPath=none also keeps off a connection already open, which
            // ControlMaster=no alone would still use.
            // -- so a host such as -oProxyCommand=... is never read as an option.
            // RemoteCommand=none: ssh refuses to run our script beside a command
            // from the user's configuration. ClearAllForwardings: with
            // ExitOnForwardFailure, a tunnel whose port the user's own session
            // holds would end the check.
            let options = [
                "BatchMode=yes",
                "ConnectTimeout=30",
                "ControlMaster=no",
                "ControlPath=none",
                "RemoteCommand=none",
                "ClearAllForwardings=yes",
            ];
            let mut args: Vec<String> = options.iter().flat_map(|option| owned(&["-o", option])).collect();
            args.push("--".into());
            args.push(job.text("host").into());
            // The login shell may be fish, which cannot read this script.
            args.push(format!("sh -c {}", login_shell_quote(&script)));
            Some(Command { program: "ssh".into(), args })
        }
        "ec2" => {
            let mut args = owned(&["ec2", "describe-instances", "--instance-ids"]);
            args.push(job.text("instance").into());
            args.extend(owned(&[
                "--output",
                "json",
                "--query",
                "Reservations[0].Instances[0].{state:State.Name,launch:LaunchTime,\
                 lifecycle:InstanceLifecycle,reason:StateTransitionReason}",
            ]));
            if job.spec.contains_key("region") {
                args.push("--region".into());
                args.push(job.text("region").into());
            }
            Some(Command { program: "aws".into(), args })
        }
        "kaggle" => Some(Command {
            program: job.text("cli").into(),
            args: vec!["kernels".into(), "status".into(), job.text("kernel").into()],
        }),
        "git" => Some(Command {
            program: "gh".into(),
            args: vec![
                "api".into(),
                // The only characters a branch name may hold that a URL reads as
                // something else.
                format!(
                    "repos/{}/commits/{}",
                    job.text("repo"),
                    job.text("branch").replace('%', "%25").replace('#', "%23")
                ),
                "--jq".into(),
                r#"[.commit.committer.date, (.commit.message|split("\n")[0])]|@tsv"#.into(),
            ],
        }),
        _ => None,
    }
}

fn parse_iso(text: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(text.trim()).map_or(0, |t| t.timestamp())
}

fn mark_activity(job: &mut Job, activity: i64, now: i64) {
    job.activity = activity;
    // Saturating: a huge --stall means never, not an overflow.
    let quiet = activity > 0 && now.saturating_sub(activity) > job.stall_minutes.saturating_mul(60);
    job.state = if quiet { "stalled" } else { "running" }.into();
}

fn set(job: &mut Job, state: &str, detail: impl Into<String>) {
    job.state = state.into();
    job.detail = detail.into();
}

/// The lines after the marker. Kept as bytes, so `last_line` can see where the
/// log was cut.
fn ssh_reply(out: &[u8]) -> Vec<&[u8]> {
    let lines = out.split(|byte| *byte == b'\n');
    lines.skip_while(|line| line.trim_ascii() != SSH_MARKER.as_bytes()).skip(1).collect()
}

pub fn evaluate(job: &mut Job, code: i32, out: &[u8], err: &[u8], now: i64) {
    job.checked = now;
    if job.kind == "ec2" && instance_gone(code, out, err) {
        // AWS forgets a terminated instance within about an hour, after which
        // it answers NotFound or no reservation at all. The instance is still
        // ended, and the reason seen before ("terminated: User initiated")
        // says more than its absence.
        if job.state != "ended" || job.detail.is_empty() {
            job.detail = "Instance no longer exists".into();
        }
        job.state = "ended".into();
        return;
    }
    if code != 0 {
        // A failed check says nothing about the job itself, so keep its last
        // known activity and only report why the check failed.
        let detail = match job.kind.as_str() {
            "kaggle" => kaggle_error(out, err, code),
            "git" => error_text(err, code, false),
            _ => error_text(err, code, true),
        };
        return set(job, "unknown", detail);
    }

    match job.kind.as_str() {
        "ssh" => {
            let lines = ssh_reply(out);
            let text = |index: usize| lines.get(index).map_or("", |line| str::from_utf8(line).unwrap_or("").trim());
            let number = |index: usize| text(index).parse::<i64>().ok();
            let process = text(2);
            let host = job.text("host").to_string();
            let (Some(remote_now), Some(mtime)) = (number(0), number(1)) else {
                return set(job, "unknown", format!("Unexpected reply from {host}"));
            };
            if !["alive", "dead", "-"].contains(&process) {
                return set(job, "unknown", format!("Unexpected reply from {host}"));
            }
            if mtime < 0 {
                // A script that exits before writing its log, or removes it on
                // the way out, has still ended.
                if process == "dead" {
                    return set(job, "ended", "Process ended; no log");
                }
                return set(job, "unknown", format!("Log not found on {host}"));
            }
            job.detail = last_line(&lines[3..].join(&b'\n'));
            // Measure the log's age on the remote clock, then place it on
            // ours, so a skewed remote clock does not look like a stall.
            // At least 1: 0 means no activity is known, which is never a stall.
            let activity = now.saturating_sub(remote_now.saturating_sub(mtime)).max(1);
            if process == "dead" {
                job.activity = activity;
                job.state = "ended".into();
                if job.detail.is_empty() {
                    job.detail = "Process ended".into();
                }
                return;
            }
            mark_activity(job, activity, now);
        }
        "ec2" => {
            let reply: Value = serde_json::from_slice(out).unwrap_or(Value::Null);
            let field = |key: &str| printable(reply.get(key).and_then(Value::as_str).unwrap_or(""));
            let state = field("state");
            if state.is_empty() {
                return set(job, "unknown", "Unexpected reply from AWS");
            }
            job.activity = parse_iso(&field("launch"));
            if state == "running" || state == "pending" {
                let spot = field("lifecycle") == "spot";
                set(job, "running", if spot { "Running (spot)" } else { "Running" });
            } else {
                let reason = field("reason");
                let detail = if reason.is_empty() { state.clone() } else { format!("{state}: {reason}") };
                set(job, "ended", detail);
            }
        }
        "kaggle" => {
            let text = String::from_utf8_lossy(out);
            let Some(status) = text.lines().find_map(|line| line.split_once(" has status ")) else {
                return set(job, "unknown", "Unexpected reply from Kaggle");
            };
            let status = status.1.trim().trim_matches('"');
            let failure = text
                .lines()
                .find_map(|line| line.strip_prefix("Failure message:"))
                .map(|message| printable(message.trim().trim_matches('"')))
                .unwrap_or_default();
            // "KernelWorkerStatus.RUNNING" in the 2.x CLI, "running" in older ones.
            let (state, detail) = match status.rsplit('.').next().unwrap_or("").to_lowercase().as_str() {
                "queued" | "new_script" => ("running", "Queued".to_string()),
                "running" => ("running", "Running".to_string()),
                "complete" => ("done", "Complete".to_string()),
                "error" if failure.is_empty() => ("failed", "Error".to_string()),
                "error" => ("failed", failure),
                "cancel_requested" | "cancel_acknowledged" => ("failed", "Cancelled".to_string()),
                _ => ("unknown", format!("Unexpected Kaggle status {}", printable(status))),
            };
            // Kaggle gives no sign of life while a kernel runs, so activity is
            // when it was added, then when it finished. notified, not the
            // last state, says whether this ending was already seen: a failed
            // check in between leaves the last state unknown.
            if state != "running" && state != "unknown" && job.state != state && job.notified != state {
                job.activity = now;
            }
            set(job, state, detail);
        }
        "git" => {
            let text = String::from_utf8_lossy(out);
            let line = text.trim();
            let (date, message) = line.split_once('\t').unwrap_or((line, ""));
            let date = parse_iso(date);
            if date == 0 {
                return set(job, "unknown", "Unexpected reply from GitHub");
            }
            job.detail = printable(&unescape_tsv(message));
            mark_activity(job, date, now);
            // A loop that is about to start has not been quiet since the last
            // commit someone else made: silence counts from when watching began.
            if now.saturating_sub(job.created) <= job.stall_minutes.saturating_mul(60) {
                job.state = "running".into();
            }
        }
        _ => {}
    }
}

/// Undoes what jq's @tsv does to a value: \\ for a backslash, and \t, \r and \n.
fn unescape_tsv(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some(next @ ('\\' | 't' | 'r' | 'n'))) => {
                out.push(match next {
                    't' => '\t',
                    'r' => '\r',
                    'n' => '\n',
                    _ => '\\',
                });
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// Whether AWS no longer knows the instance: a `NotFound` error, or a reply
/// whose query found no reservation and printed null.
fn instance_gone(code: i32, out: &[u8], err: &[u8]) -> bool {
    String::from_utf8_lossy(err).contains("InvalidInstanceID.NotFound")
        || (code == 0 && serde_json::from_slice::<Value>(out).is_ok_and(|reply| reply.is_null()))
}

fn tail(path: &str, bytes: u64) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(mut file) = File::open(path) {
        let size = file.metadata().map_or(0, |m| m.len());
        if size > bytes {
            let _ = file.seek(SeekFrom::Start(size - bytes));
        }
        let _ = file.read_to_end(&mut out);
    }
    out
}

pub fn mtime(path: impl AsRef<Path>) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64)
}

fn exit_code(path: &str) -> Option<i32> {
    fs::read_to_string(path).ok().and_then(|text| text.trim().parse().ok())
}

/// How long the machine has been suspended since the job's log was last
/// written. A local job is frozen while the machine sleeps, so that time is
/// not silence: without this, the first check after resume could call any
/// job stalled whose log is older than the stall time.
fn track_suspend(job: &mut Job, activity: i64, now: i64, asleep: i64) {
    // Saturating: a jobs.json edited by hand can hold any number.
    let slept = if job.suspend_seen < 0 { 0 } else { asleep.saturating_sub(job.suspend_seen).max(0) };
    job.suspend_seen = asleep;
    if activity == job.activity {
        job.suspended = job.suspended.saturating_add(slept);
    } else {
        // The log was written some time since the last check, and only the
        // part of this check's sleep after that write can count. An earlier
        // time is a new write too: the clock may have been set back.
        job.suspended = slept.min(now.saturating_sub(activity).max(0));
    }
}

pub fn evaluate_local(job: &mut Job, now: i64, asleep: i64) {
    job.checked = now;
    let log = job.text("log").to_string();
    let exit_path = job.text("exit").to_string();

    let ticks = job.text("ticks").to_string();
    let alive = !ticks.is_empty() && start_ticks(job.number("pid")) == ticks;
    // Read after the liveness test: the wrapper writes the code and then
    // exits, so a code read first could be missing for a job that finished
    // between the two reads. The log is read last for the same reason: its
    // last line is only certain once the job is over.
    let code = exit_code(&exit_path);
    job.detail = last_line(&tail(&log, 4096));
    if let Some(code) = code {
        job.activity = mtime(&exit_path).unwrap_or(now);
        if code == 0 {
            job.state = "done".into();
        } else {
            job.state = "failed".into();
            job.detail = if job.detail.is_empty() {
                format!("Exit code {code}")
            } else {
                format!("Exit code {code}: {}", job.detail)
            };
        }
        return;
    }

    if alive {
        // At least 1, as for ssh: 0 means no activity is known. A log that
        // someone deleted or rotated away leaves what was last seen of it.
        let activity = mtime(&log).map_or(job.created.max(job.activity), |time| time.max(1));
        track_suspend(job, activity, now, asleep);
        mark_activity(job, activity, now.saturating_sub(job.suspended));
        return;
    }
    // The wrapper shell writes the exit code, so its absence means the job
    // was killed from outside, or the machine went down under it.
    set(job, "failed", "Stopped without an exit code");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    fn now() -> i64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
    }

    fn job(kind: &str, spec: Value) -> Job {
        Job { kind: kind.into(), spec: spec.as_object().unwrap().clone(), ..Job::default() }
    }

    fn local(dir: &Path) -> Job {
        job(
            "local",
            json!({"log": dir.join("job.log"), "exit": dir.join("job.exit"), "pid": 0, "ticks": ""}),
        )
    }

    fn ssh() -> Job {
        job("ssh", json!({"host": "box", "log": "~/run.log"}))
    }

    #[test]
    fn local_job_reads_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        fs::write(dir.path().join("job.log"), "step 1\nstep 2\n").unwrap();
        fs::write(dir.path().join("job.exit"), "0\n").unwrap();
        evaluate_local(&mut job, now(), 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("done", "step 2"));

        fs::write(dir.path().join("job.exit"), "3\n").unwrap();
        evaluate_local(&mut job, now(), 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Exit code 3: step 2"));
    }

    #[test]
    fn a_finished_job_shows_its_last_line_even_when_checked_as_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (log, exit) = (dir.path().join("job.log"), dir.path().join("job.exit"));
        // The order in which a job ends, over and over, while checks go on.
        for _ in 0..300 {
            let _ = fs::remove_file(&exit);
            fs::write(&log, "step 1\n").unwrap();
            let ending = std::thread::spawn({
                let (log, exit) = (log.clone(), exit.clone());
                move || {
                    fs::write(log, "step 1\nsaved the model\n").unwrap();
                    fs::write(exit, "0\n").unwrap();
                }
            });
            let mut job = local(dir.path());
            // One more check once it is over, so a failure there cannot leave
            // this waiting for good.
            let mut over = false;
            while job.state != "done" && !over {
                over = ending.is_finished();
                evaluate_local(&mut job, now(), 0);
            }
            ending.join().unwrap();
            assert_eq!((job.state.as_str(), job.detail.as_str()), ("done", "saved the model"));
        }
    }

    #[test]
    fn local_job_stalls_when_its_log_goes_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        let pid = i64::from(std::process::id());
        job.spec.insert("pid".into(), json!(pid));
        job.spec.insert("ticks".into(), json!(start_ticks(pid)));
        let log = dir.path().join("job.log");
        fs::write(&log, "epoch 4\n").unwrap();
        evaluate_local(&mut job, now(), 0);
        assert_eq!(job.state, "running");

        let old = SystemTime::now() - Duration::from_secs(30 * 60);
        File::options().write(true).open(&log).unwrap().set_modified(old).unwrap();
        evaluate_local(&mut job, now(), 0);
        assert_eq!(job.state, "stalled");
    }

    #[test]
    fn time_spent_suspended_is_not_a_stall() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        let pid = i64::from(std::process::id());
        job.spec.insert("pid".into(), json!(pid));
        job.spec.insert("ticks".into(), json!(start_ticks(pid)));
        let log = dir.path().join("job.log");
        let write = |at: i64, text: &str| {
            fs::write(&log, text).unwrap();
            let time = UNIX_EPOCH + Duration::from_secs(at as u64);
            File::options().write(true).open(&log).unwrap().set_modified(time).unwrap();
        };
        let (hour, minute) = (3600, 60);
        let wrote = 1_800_000_000;
        write(wrote, "epoch 4\n");
        let at = |minutes: i64| wrote + minutes * minute;

        // Checked a minute after the write, then the lid closes for 2 h.
        evaluate_local(&mut job, at(1), 0);
        assert_eq!(job.state, "running");
        // Resumed: 2 h 4 min since the write, but only 4 min awake.
        evaluate_local(&mut job, at(124), 2 * hour);
        assert_eq!((job.state.as_str(), job.suspended), ("running", 2 * hour));
        // Still quiet 20 awake minutes after the write: now it is a stall.
        evaluate_local(&mut job, at(141), 2 * hour);
        assert_eq!(job.state, "stalled");

        // A write just before the check that follows a sleep: the sleep came
        // before it, so at most the minute since the write is forgiven.
        let wrote = at(400);
        write(wrote, "epoch 5\n");
        evaluate_local(&mut job, wrote + minute, 5 * hour);
        assert_eq!((job.state.as_str(), job.suspended), ("running", minute));
        evaluate_local(&mut job, wrote + 22 * minute, 5 * hour);
        assert_eq!(job.state, "stalled");
    }

    #[test]
    fn a_job_from_before_suspend_tracking_starts_counting_at_its_first_check() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        let pid = i64::from(std::process::id());
        job.spec.insert("pid".into(), json!(pid));
        job.spec.insert("ticks".into(), json!(start_ticks(pid)));
        fs::write(dir.path().join("job.log"), "x\n").unwrap();
        // Long-suspended machine, job saved by an older deadbeat: the sleep
        // before this check cannot be placed, so none of it is forgiven.
        evaluate_local(&mut job, now(), 9 * 3600);
        assert_eq!((job.suspended, job.suspend_seen), (0, 9 * 3600));
    }

    #[test]
    fn local_job_with_a_reused_pid_counts_as_killed() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        job.spec.insert("pid".into(), json!(std::process::id()));
        job.spec.insert("ticks".into(), json!("1"));
        evaluate_local(&mut job, now(), 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Stopped without an exit code"));
    }

    #[test]
    fn an_exited_process_waiting_to_be_reaped_is_not_alive() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        let mut child = std::process::Command::new("sleep").arg("0.2").spawn().unwrap();
        let pid = i64::from(child.id());
        let ticks = start_ticks(pid);
        assert_ne!(ticks, "");
        job.spec.insert("pid".into(), json!(pid));
        job.spec.insert("ticks".into(), json!(ticks));
        // Not reaped yet, so it lingers in /proc as a zombie.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().contains(") Z ") {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        evaluate_local(&mut job, now(), 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Stopped without an exit code"));
        child.wait().unwrap();
    }

    #[test]
    fn ssh_reply_is_measured_on_the_remote_clock() {
        let mut job = ssh();
        // The remote clock is far behind ours; the log is 10 minutes old there.
        evaluate(&mut job, 0, b"@deadbeat\n1000\n400\nalive\nepoch 3 loss 0.21\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.activity), ("running", 4400));
        assert_eq!(job.detail, "epoch 3 loss 0.21");

        job.stall_minutes = 5;
        evaluate(&mut job, 0, b"@deadbeat\n1000\n400\nalive\n", b"", 5000);
        assert_eq!(job.state, "stalled");

        evaluate(&mut job, 0, b"@deadbeat\n1000\n990\ndead\ndone\n", b"", 5000);
        assert_eq!(job.state, "ended");

        evaluate(&mut job, 0, b"@deadbeat\n1000\n-1\n-\n", b"", 5000);
        assert_eq!(job.state, "unknown");
    }

    #[test]
    fn ssh_login_noise_is_skipped_and_a_garbled_reply_is_unknown() {
        let mut job = ssh();
        job.stall_minutes = 5;
        // A .bashrc that prints a banner on every connection.
        evaluate(&mut job, 0, b"Welcome to box\n@deadbeat\n1000\n400\nalive\n", b"", 5000);
        assert_eq!(job.state, "stalled");
        // Without the marker the lines cannot be trusted. Before, the banner
        // was read as a clock of 0 and the log looked fresh forever.
        evaluate(&mut job, 0, b"Welcome to box\n1000\n400\nalive\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Unexpected reply from box"));
        evaluate(&mut job, 0, b"@deadbeat\nsoon\n400\nalive\n", b"", 5000);
        assert_eq!(job.state, "unknown");
        evaluate(&mut job, 0, b"@deadbeat\n1000\n400\nmaybe\n", b"", 5000);
        assert_eq!(job.state, "unknown");
    }

    #[test]
    fn an_ssh_reply_may_have_carriage_returns_and_a_banner_like_the_marker() {
        let mut job = ssh();
        let reply = b"@deadbeats welcome you\r\n@deadbeat\r\n1000\r\n400\r\nalive\r\nstep 9\r\n";
        evaluate(&mut job, 0, reply, b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("running", "step 9", 4400));
    }

    #[test]
    fn ssh_script_reports_when_the_log_was_written_and_when_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let probe = |pid: Value| {
            let mut job = job("ssh", json!({"host": "box", "log": "~/run.log", "pid": pid}));
            let output = through_login_shell("sh", &job, dir.path()).unwrap();
            evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
            (job.state, job.detail, job.activity)
        };
        assert_eq!(probe(json!(0)), ("unknown".into(), "Log not found on box".into(), 0));
        assert_eq!(probe(json!(99_999_999)), ("ended".into(), "Process ended; no log".into(), 0));
        // Written long ago, though read and renamed today. Blank lines at its
        // end do not hide the last one with text.
        let wrote = now() - 100_000;
        write_at(&dir.path().join("run.log"), "step 9\n\n\n", wrote);
        let (state, detail, activity) = probe(json!(0));
        assert_eq!((state.as_str(), detail.as_str()), ("stalled", "step 9"));
        // The script reads its clock a moment before ours.
        assert!((wrote..wrote + 60).contains(&activity), "{}", activity - wrote);
    }

    #[test]
    fn a_dead_process_without_a_log_has_ended() {
        let mut job = ssh();
        evaluate(&mut job, 0, b"@deadbeat\n1000\n-1\ndead\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "Process ended; no log"));
    }

    #[test]
    fn ssh_hosts_are_never_options() {
        let job = job("ssh", json!({"host": "-oProxyCommand=evil", "log": "x"}));
        let args = command(&job).unwrap().args;
        let dashes = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dashes + 1], "-oProxyCommand=evil");
        // Nobody is there to type a password, and a dead host is given up on.
        let options = [
            "BatchMode=yes",
            "ConnectTimeout=30",
            "ControlMaster=no",
            "ControlPath=none",
            "RemoteCommand=none",
            "ClearAllForwardings=yes",
        ];
        assert_eq!(args[..dashes], options.map(|option| ["-o", option]).concat());
    }

    #[test]
    fn an_expired_aws_login_is_named() {
        let mut job = ssh();
        job.activity = 42;
        let err = b"kex_exchange_identification\nYour session has expired. Please reauthenticate using 'aws login'.\n";
        evaluate(&mut job, 255, b"", err, 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "AWS session ended; run aws login"));
        assert_eq!(job.activity, 42);
    }

    #[test]
    fn ssh_script_runs_in_a_real_shell() {
        // Run the probe's remote script locally, with HOME pointing at a temp
        // directory, so its quoting and output format are tested for real.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("odd 'name'.log"), "first\nloss 0.5\r loss 0.4\n").unwrap();
        let mut job = job("ssh", json!({"host": "box", "log": "~/odd 'name'.log", "pid": std::process::id()}));
        let command = command(&job).unwrap();
        assert_eq!(command.program, "ssh");
        let output = std::process::Command::new("sh")
            .args(["-c", command.args.last().unwrap()])
            .env("HOME", dir.path())
            .output()
            .unwrap();
        evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "loss 0.4"));
    }

    /// Runs the script of an ssh job the way sshd does, through the user's
    /// login shell. None where that shell is not installed.
    fn through_login_shell(shell: &str, job: &Job, home: &Path) -> Option<std::process::Output> {
        let script = command(job).unwrap().args.pop().unwrap();
        let mut command = std::process::Command::new(shell);
        // This machine's fish configuration is not part of the test.
        command.args(if shell == "fish" { &["--no-config", "-c"][..] } else { &["-c"] });
        match command.arg(script).env("HOME", home).output() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && shell != "sh" => None,
            output => Some(output.unwrap()),
        }
    }

    const LOGIN_SHELLS: [&str; 3] = ["sh", "bash", "fish"];

    #[test]
    fn ssh_script_runs_in_every_login_shell() {
        let dir = tempfile::tempdir().unwrap();
        let names =
            ["run.log", "two  words.log", "it's.log", r"a\'b\\c\", "\"$HOME\" `id`.log", "two\nlines", "-n", "~"];
        for name in names {
            fs::write(dir.path().join(name), format!("last of {name:?}\n")).unwrap();
            for path in [format!("~/{name}"), dir.path().join(name).to_str().unwrap().to_string()] {
                for shell in LOGIN_SHELLS {
                    let mut job = job("ssh", json!({"host": "box", "log": path, "pid": std::process::id()}));
                    let Some(output) = through_login_shell(shell, &job, dir.path()) else { continue };
                    let text = String::from_utf8_lossy(&output.stdout);
                    assert!(text.lines().any(|line| line == SSH_MARKER), "{shell} {path:?}: {output:?}");
                    evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
                    assert_eq!((job.state.as_str(), job.detail), ("running", format!("last of {name:?}")), "{shell}");
                }
            }
        }
    }

    #[test]
    fn ssh_script_follows_a_symlinked_log_and_sees_other_users_processes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("run-7.log");
        fs::write(&target, "step 9\n").unwrap();
        let link = dir.path().join("latest.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // The link itself is old; the log it points at was just written.
        let old = libc::timespec { tv_sec: 1_000_000, tv_nsec: 0 };
        let path = std::ffi::CString::new(link.to_str().unwrap()).unwrap();
        // SAFETY: valid path and times; AT_SYMLINK_NOFOLLOW touches the link only.
        assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), [old, old].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) }, 0);
        // PID 1 belongs to root, so kill -0 fails with EPERM for anyone else.
        let mut job = job("ssh", json!({"host": "box", "log": "~/latest.log", "pid": 1}));
        let command = command(&job).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", command.args.last().unwrap()])
            .env("HOME", dir.path())
            .output()
            .unwrap();
        evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "step 9"));
    }

    #[test]
    fn ec2_states() {
        let mut job = job("ec2", json!({"instance": "i-0123456789abcdef0"}));
        let running = br#"{"state":"running","launch":"2026-11-09T02:00:00+00:00","lifecycle":"spot","reason":""}"#;
        evaluate(&mut job, 0, running, b"", now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "Running (spot)"));
        assert!(job.activity > 0);

        evaluate(&mut job, 0, br#"{"state":"terminated","reason":"Service initiated (spot)"}"#, b"", now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "terminated: Service initiated (spot)"));

        evaluate(&mut job, 254, b"", b"An error occurred (InvalidInstanceID.NotFound) when calling", now());
        assert_eq!(job.state, "ended");
    }

    #[test]
    fn a_terminated_instance_stays_ended_once_aws_forgets_it() {
        // 18 Nov 2026: i-0dd47fd562a7c613a showed "terminated: User initiated"
        // for an hour, then describe-instances found no reservation, the
        // query printed null, and the job dropped to unknown with no detail.
        let mut job = job("ec2", json!({"instance": "i-0dd47fd562a7c613a", "region": "ap-south-1"}));
        let running = br#"{"state":"running","launch":"2026-11-18T13:00:00+00:00","lifecycle":"spot","reason":""}"#;
        evaluate(&mut job, 0, running, b"", now());
        evaluate(&mut job, 0, br#"{"state":"terminated","reason":"User initiated"}"#, b"", now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "terminated: User initiated"));

        evaluate(&mut job, 0, b"null\n", b"", now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "terminated: User initiated"));
        evaluate(&mut job, 254, b"", b"An error occurred (InvalidInstanceID.NotFound) when calling", now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "terminated: User initiated"));

        // Never seen ending: still ended, and says why.
        let mut fresh = job_with_instance();
        evaluate(&mut fresh, 0, b"null\n", b"", now());
        assert_eq!((fresh.state.as_str(), fresh.detail.as_str()), ("ended", "Instance no longer exists"));

        // A reply that is neither an instance nor null is a failed check.
        evaluate(&mut fresh, 0, b"", b"", now());
        assert_eq!((fresh.state.as_str(), fresh.detail.as_str()), ("unknown", "Unexpected reply from AWS"));

        // Last seen running: how it ran is no reason for its end.
        let mut job = job_with_instance();
        evaluate(&mut job, 0, running, b"", now());
        evaluate(&mut job, 0, b"null\n", b"", now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "Instance no longer exists"));
        // Ended, with no reason saved.
        job.detail.clear();
        evaluate(&mut job, 0, b"null\n", b"", now());
        assert_eq!(job.detail, "Instance no longer exists");
        // A mistyped id was never an instance, so nothing has ended.
        let malformed = b"An error occurred (InvalidInstanceID.Malformed) when calling";
        evaluate(&mut job, 254, b"", malformed, now());
        assert_eq!(job.state, "unknown");
        // Only AWS says null for something that is gone.
        for kind in ["ssh", "git", "kaggle"] {
            let mut job = self::job(kind, json!({}));
            evaluate(&mut job, 0, b"null\n", b"", now());
            assert_eq!(job.state, "unknown", "{kind}");
        }
    }

    fn job_with_instance() -> Job {
        job("ec2", json!({"instance": "i-0123456789abcdef0"}))
    }

    #[test]
    fn aws_credential_failures_say_what_to_do() {
        let mut job = job_with_instance();
        job.state = "ended".into();
        let expired = b"\nYour session has expired. Please reauthenticate using 'aws login'.\n";
        evaluate(&mut job, 255, b"", expired, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "AWS session ended; run aws login"));
        let missing = b"\nUnable to locate credentials. You can configure credentials by running \"aws configure\".\n";
        evaluate(&mut job, 255, b"", missing, now());
        assert_eq!(job.detail, "No AWS credentials; run aws login");
    }

    #[test]
    fn kaggle_statuses_map_to_states() {
        let mut job = job("kaggle", json!({"kernel": "me/train", "cli": "/opt/kaggle"}));
        job.activity = 100;
        let command = command(&job).unwrap();
        assert_eq!(command.program, "/opt/kaggle");
        assert_eq!(command.args, ["kernels", "status", "me/train"]);

        let status = |s: &str| format!("me/train has status \"{s}\"\n").into_bytes();
        evaluate(&mut job, 0, &status("KernelWorkerStatus.QUEUED"), b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("running", "Queued", 100));
        evaluate(&mut job, 0, &status("KernelWorkerStatus.RUNNING"), b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("running", "Running", 100));
        evaluate(&mut job, 0, &status("KernelWorkerStatus.COMPLETE"), b"", 6000);
        assert_eq!((job.state.as_str(), job.activity), ("done", 6000));
        evaluate(&mut job, 0, &status("complete"), b"", 7000);
        assert_eq!((job.state.as_str(), job.activity), ("done", 6000));

        let mut failure = status("KernelWorkerStatus.ERROR");
        failure.extend_from_slice(b"Failure message: \"CUDA out of memory\"\n");
        evaluate(&mut job, 0, &failure, b"", 8000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "CUDA out of memory"));
        evaluate(&mut job, 0, &status("KernelWorkerStatus.CANCEL_ACKNOWLEDGED"), b"", 8000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Cancelled"));
        evaluate(&mut job, 0, b"Warning: a newer version is out\n", b"", 8000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Unexpected reply from Kaggle"));
    }

    #[test]
    fn a_failed_check_does_not_move_when_a_kernel_finished() {
        let mut job = job("kaggle", json!({"kernel": "me/train", "cli": "/opt/kaggle"}));
        evaluate(&mut job, 0, b"me/train has status \"KernelWorkerStatus.COMPLETE\"\n", b"", 6000);
        assert_eq!(job.activity, 6000);
        job.notified = "done".into(); // what merge saves
        evaluate(&mut job, 1, b"", b"Connection reset", 7000);
        assert_eq!(job.state, "unknown");
        evaluate(&mut job, 0, b"me/train has status \"KernelWorkerStatus.COMPLETE\"\n", b"", 8000);
        assert_eq!((job.state.as_str(), job.activity), ("done", 6000));
    }

    #[test]
    fn only_aws_jobs_get_aws_advice() {
        let expired = b"error: your token has expired\n";
        let mut git = job("git", json!({"repo": "o/r", "branch": "b"}));
        evaluate(&mut git, 1, b"", expired, 1);
        assert_eq!(git.detail, "error: your token has expired");
        let mut kaggle = job("kaggle", json!({"kernel": "me/k", "cli": "kaggle"}));
        evaluate(&mut kaggle, 1, b"", expired, 1);
        assert_eq!(kaggle.detail, "error: your token has expired");
        let mut ssh = ssh();
        evaluate(&mut ssh, 255, b"", b"Your session has expired. Please reauthenticate using 'aws login'.\n", 1);
        assert_eq!(ssh.detail, "AWS session ended; run aws login");
    }

    #[test]
    fn a_huge_stall_threshold_means_never() {
        let mut job = job("git", json!({"repo": "o/r", "branch": "b"}));
        job.stall_minutes = i64::MAX;
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\tx\n", b"", parse_iso("2030-01-01T00:00:00Z"));
        assert_eq!(job.state, "running");
    }

    #[test]
    fn kaggle_errors_are_short() {
        let mut job = job("kaggle", json!({"kernel": "me/nope", "cli": "kaggle"}));
        let denied = b"Cannot access kernel 'me/nope' (Permission 'kernels.get' was denied). The most likely cause";
        evaluate(&mut job, 1, b"", denied, 1);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Cannot access the kernel; check its slug"));
        evaluate(&mut job, 1, b"Authentication required to call the Kaggle API.\n\nFirst, you will need", b"", 1);
        assert_eq!(job.detail, "Not signed in to Kaggle; run kaggle auth login");
    }

    #[test]
    fn git_branch_stalls_without_commits() {
        let mut job = job("git", json!({"repo": "o/r", "branch": "b"}));
        job.stall_minutes = 180;
        let commit = parse_iso("2026-11-09T07:14:28Z");
        let reply = b"2026-11-09T07:14:28Z\tMerge pull request #2\n";
        evaluate(&mut job, 0, reply, b"", commit + 3600);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "Merge pull request #2"));
        evaluate(&mut job, 0, reply, b"", commit + 4 * 3600);
        assert_eq!(job.state, "stalled");
    }

    #[test]
    fn last_line_cleans_progress_output() {
        assert_eq!(last_line(b"a\n\x1b[32m 50%\r 100% done\x1b[0m\n\n"), "100% done");
        assert_eq!(last_line(b""), "");
        // Bars that end with the carriage return, padded to wipe the old text.
        assert_eq!(last_line(b"step 1\n 10%   \r 20%   \r"), "20%");
    }

    #[test]
    fn remote_paths_are_quoted() {
        assert_eq!(remote_path("~/a b'c"), r#""$HOME"/'a b'\''c'"#);
        assert_eq!(remote_path("/var/log/x"), "'/var/log/x'");
        assert_eq!(remote_path("~"), r#""$HOME""#);
        // Only the user's own home, and only at the start.
        assert_eq!(remote_path("~bob/x"), "'~bob/x'");
        assert_eq!(remote_path("/a/~/x"), "'/a/~/x'");
    }

    #[test]
    fn nul_bytes_in_a_log_never_reach_the_detail() {
        // Truncating a log that a job still writes (> job.log, logrotate's
        // copytruncate) fills the gap with NULs. An argument cannot hold one,
        // so notify-send could never be run for such a job.
        assert_eq!(last_line(b"\0\0\0\0step 5\n"), "step 5");
        // More of them than the cut keeps must not push the text out.
        assert_eq!(last_line(&[&[0; 300][..], b"step 5\n"].concat()), "step 5");
        assert_eq!(last_line(b"step 5\n\0\0\0"), "step 5");
    }

    #[test]
    fn every_colour_code_is_dropped_from_a_line() {
        // True colour and curly underlines separate their numbers with colons.
        assert_eq!(last_line(b"\x1b[38:2::255:128:0mloss\x1b[0m \x1b[4:3m0.4\x1b[24m"), "loss 0.4");
        // Private modes, as full-screen programs set them.
        assert_eq!(last_line(b"\x1b[>4;1m\x1b[?25lsaved\x1b[?25h"), "saved");
        // What `tput sgr0` prints on most terminals: a charset, then a reset.
        assert_eq!(last_line(b"\x1b[1mdone\x1b(B\x1b[m\n"), "done");
        // Any other escape may stay, but takes no text with it.
        assert!(last_line(b"\x1b7saved\n").ends_with("saved"));
    }

    #[test]
    fn login_noise_without_a_newline_does_not_hide_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("run.log"), "step 9\n").unwrap();
        let mut job = ssh();
        // sshd's bash reads .bashrc, and one that sets the terminal's title
        // or runs `echo -n` leaves the cursor in the middle of a line.
        let script = format!("printf 'Welcome to box'; {}", command(&job).unwrap().args.last().unwrap());
        let output = std::process::Command::new("sh").args(["-c", &script]).env("HOME", dir.path()).output().unwrap();
        evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "step 9"));
    }

    #[test]
    fn a_branch_name_is_not_cut_at_a_hash() {
        // gh reads the path as a URL: everything from # on is dropped, so
        // fix/#12 would ask for the branch fix/, and a % starts an escape.
        let job = job("git", json!({"repo": "o/r", "branch": "fix/#12-50%-slower"}));
        assert_eq!(command(&job).unwrap().args[1], "repos/o/r/commits/fix/%2312-50%25-slower");
    }

    #[test]
    fn a_commit_subject_keeps_its_backslashes() {
        let mut job = job("git", json!({"repo": "o/r", "branch": "b"}));
        // gh's @tsv doubles a backslash and spells out a tab or a CR; a
        // message with Windows line endings ends its first line with one.
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\tMatch \\\\d+ in C:\\\\new\\r\n", b"", now());
        assert_eq!(job.detail, r"Match \d+ in C:\new");
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\tAlign\\tthe table\n", b"", now());
        assert_eq!(job.detail, "Align\tthe table");
    }

    #[test]
    fn every_tsv_escape_is_undone_once() {
        assert_eq!(unescape_tsv(r"a\\b\tc\rd\ne"), "a\\b\tc\rd\ne");
        // The first backslash escapes the second, which leaves a plain n.
        assert_eq!(unescape_tsv(r"\\n"), r"\n");
        // Not something jq writes: kept as it is.
        assert_eq!(unescape_tsv(r"\x \"), r"\x \");
    }

    #[test]
    fn a_log_dated_1970_is_stalled_not_running_forever() {
        let mut job = ssh();
        // Bucket mounts and boards without a clock battery date files from 0.
        evaluate(&mut job, 0, b"@deadbeat\n1800000000\n0\nalive\nstep 9\n", b"", 1_800_000_000);
        assert_eq!(job.state, "stalled");
        // The same, on a host whose clock runs a minute ahead of ours.
        evaluate(&mut job, 0, b"@deadbeat\n1800000060\n30\nalive\nstep 9\n", b"", 1_800_000_000);
        assert_eq!(job.state, "stalled");
    }

    #[test]
    fn an_absurd_remote_time_does_not_crash_the_check() {
        let mut job = ssh();
        // A file's mtime can be set to anything 64 bits hold.
        evaluate(&mut job, 0, b"@deadbeat\n1000\n9223372036854775807\nalive\n", b"", 5000);
        assert_eq!(job.state, "running");
        evaluate(&mut job, 0, b"@deadbeat\n-9223372036854775808\n5\nalive\n", b"", 5000);
        assert_eq!(job.state, "running");
    }

    #[test]
    fn a_write_after_the_clock_steps_back_forgets_the_sleep_before_it() {
        let (hour, minute) = (3600, 60);
        let wrote = 1_800_000_000;
        let mut job = Job { activity: wrote, suspend_seen: 0, ..Job::default() };
        // Two hours asleep since the write.
        track_suspend(&mut job, wrote, wrote + 2 * hour + minute, 2 * hour);
        assert_eq!(job.suspended, 2 * hour);
        // The clock was three hours fast and is corrected, then the job writes
        // again: an earlier time than before, but a new write all the same.
        let wrote = wrote - hour;
        track_suspend(&mut job, wrote, wrote + minute, 2 * hour);
        assert_eq!(job.suspended, 0);
    }

    /// A local job whose process is this test, so it is alive.
    fn alive(dir: &Path) -> Job {
        let mut job = local(dir);
        let pid = i64::from(std::process::id());
        job.spec.insert("pid".into(), json!(pid));
        job.spec.insert("ticks".into(), json!(start_ticks(pid)));
        job
    }

    fn write_at(path: &Path, text: &str, at: i64) {
        fs::write(path, text).unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(at.unsigned_abs());
        File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    #[test]
    fn a_stall_begins_one_second_past_the_threshold() {
        let wrote = parse_iso("2026-11-09T07:14:28Z");
        let edge = wrote + 20 * 60;

        // The ssh ages are on the remote clock, here an hour behind ours.
        let mut job = ssh();
        evaluate(&mut job, 0, format!("@deadbeat\n{edge}\n{wrote}\n-\n").as_bytes(), b"", edge + 3600);
        assert_eq!(job.state, "running");
        evaluate(&mut job, 0, format!("@deadbeat\n{}\n{wrote}\n-\n", edge + 1).as_bytes(), b"", edge + 3601);
        assert_eq!(job.state, "stalled");

        let mut job = self::job("git", json!({"repo": "o/r", "branch": "b"}));
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\tx\n", b"", edge);
        assert_eq!(job.state, "running");
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\tx\n", b"", edge + 1);
        assert_eq!(job.state, "stalled");

        let dir = tempfile::tempdir().unwrap();
        let mut job = alive(dir.path());
        write_at(&dir.path().join("job.log"), "x\n", wrote);
        evaluate_local(&mut job, edge, 0);
        assert_eq!(job.state, "running");
        evaluate_local(&mut job, edge + 1, 0);
        assert_eq!(job.state, "stalled");
    }

    #[test]
    fn a_failed_check_keeps_the_last_known_activity() {
        for kind in ["ssh", "ec2", "git", "kaggle", "later"] {
            let mut job = Job { activity: 42, state: "running".into(), ..job(kind, json!({})) };
            evaluate(&mut job, 124, b"", b"Timed out after 60 seconds", 5000);
            assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Timed out after 60 seconds"), "{kind}");
            assert_eq!((job.activity, job.checked), (42, 5000), "{kind}");
        }
    }

    #[test]
    fn a_check_with_a_negative_code_has_failed() {
        let mut job = ssh();
        evaluate(&mut job, -1, b"@deadbeat\n1000\n990\nalive\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Exited with code -1"));
    }

    #[test]
    fn a_kind_from_a_newer_version_is_left_as_it_was() {
        let mut job = Job { state: "running".into(), detail: "x".into(), activity: 42, ..job("later", json!({})) };
        assert!(command(&job).is_none());
        evaluate(&mut job, 0, b"anything", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("running", "x", 42));
    }

    #[test]
    fn an_ssh_reply_cut_short_is_unknown() {
        // A connection that drops while the script runs, at each line.
        let whole = "@deadbeat\n1000\n400\nalive";
        for reply in ["", &whole[..9], &whole[..10], &whole[..15], &whole[..19], &whole[..22]] {
            let mut job = Job { activity: 42, ..ssh() };
            evaluate(&mut job, 0, reply.as_bytes(), b"", 5000);
            assert_eq!(job.state, "unknown", "{reply:?}");
            assert_eq!(job.detail, "Unexpected reply from box");
            assert_eq!(job.activity, 42);
        }
    }

    #[test]
    fn an_ssh_log_can_be_empty_missing_or_not_text() {
        let mut job = ssh();
        evaluate(&mut job, 0, b"@deadbeat\n1000\n990\n-\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("running", "", 4990));
        evaluate(&mut job, 0, b"@deadbeat\n1000\n990\ndead\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("ended", "Process ended", 4990));
        evaluate(&mut job, 0, b"@deadbeat\n1000\n-1\nalive\n", b"", 6000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("unknown", "Log not found on box", 4990));
        evaluate(&mut job, 0, b"@deadbeat\n1000\n990\n-\nstep \xff 9\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "step \u{fffd} 9"));
        // A log line that looks like the marker is only a log line.
        evaluate(&mut job, 0, b"@deadbeat\n1000\n990\n-\n@deadbeat\n7\n8\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str(), job.activity), ("running", "8", 4990));
    }

    #[test]
    fn a_remote_log_written_after_the_clock_was_read_is_fresh() {
        let mut job = ssh();
        evaluate(&mut job, 0, b"@deadbeat\n1000\n1002\nalive\nx\n", b"", 5000);
        assert_eq!((job.state.as_str(), job.activity), ("running", 5002));
    }

    #[test]
    fn ec2_replies_beyond_the_usual() {
        let mut job = job_with_instance();
        let pending = br#"{"state":"pending","launch":"2026-11-09T02:00:00+00:00","lifecycle":null,"reason":""}"#;
        evaluate(&mut job, 0, pending, b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "Running"));
        assert_eq!(job.activity, parse_iso("2026-11-09T02:00:00Z"));
        // An instance that runs for weeks is quiet, not stalled.
        evaluate(&mut job, 0, br#"{"state":"running","launch":"2020-01-01T00:00:00+00:00"}"#, b"", now());
        assert_eq!(job.state, "running");
        evaluate(&mut job, 0, br#"{"state":"stopped","reason":null}"#, b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "stopped"));
        for reply in ["[]", "7", "\"running\"", "{}", r#"{"state":null}"#, r#"{"state":16}"#, r#"{"state":"runn"#] {
            evaluate(&mut job, 0, reply.as_bytes(), b"", 5000);
            assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Unexpected reply from AWS"), "{reply}");
        }
        // null from a command that failed is not AWS saying the instance is gone.
        evaluate(&mut job, 255, b"null\n", b"Connection was closed\n", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "Connection was closed"));
    }

    #[test]
    fn git_replies_beyond_the_usual() {
        let mut job = Job { activity: 42, ..job("git", json!({"repo": "o/r", "branch": "b"})) };
        for reply in [&b""[..], b"\n", b"soon\tx\n", b"\xff\xfe\n", b"\tno date\n"] {
            evaluate(&mut job, 0, reply, b"", now());
            assert_eq!(job.state, "unknown", "{reply:?}");
            assert_eq!(job.detail, "Unexpected reply from GitHub");
            assert_eq!(job.activity, 42);
        }
        // An empty commit message leaves only the date.
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\t\n", b"", parse_iso("2026-11-09T07:15:00Z"));
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", ""));
        // A committer's clock may run ahead of ours.
        evaluate(&mut job, 0, b"2026-11-09T07:14:28Z\tx\n", b"", parse_iso("2026-11-09T07:00:00Z"));
        assert_eq!(job.state, "running");
        evaluate(&mut job, 1, b"", b"gh: Not Found (HTTP 404)\n", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "gh: Not Found (HTTP 404)"));
    }

    #[test]
    fn long_text_is_cut_by_characters_not_bytes() {
        let long = "é".repeat(201);
        let cut = "é".repeat(200);
        assert_eq!(last_line(long.as_bytes()), cut);
        assert_eq!(last_line(cut.as_bytes()), cut);

        let mut job = job("git", json!({"repo": "o/r", "branch": "b"}));
        evaluate(&mut job, 0, format!("2026-11-09T07:14:28Z\t{long}\n").as_bytes(), b"", now());
        assert_eq!(job.detail, cut);

        let mut job = self::job("kaggle", json!({"kernel": "me/k", "cli": "kaggle"}));
        let reply = format!("me/k has status \"error\"\nFailure message: \"{long}\"\n");
        evaluate(&mut job, 0, reply.as_bytes(), b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", cut.as_str()));
    }

    #[test]
    fn rarer_kaggle_statuses() {
        let mut job = job("kaggle", json!({"kernel": "me/k", "cli": "kaggle"}));
        for (status, state, detail) in [
            ("KernelWorkerStatus.NEW_SCRIPT", "running", "Queued"),
            ("queued", "running", "Queued"),
            ("KernelWorkerStatus.CANCEL_REQUESTED", "failed", "Cancelled"),
            ("KernelWorkerStatus.ERROR", "failed", "Error"),
            ("KernelWorkerStatus.PAUSED", "unknown", "Unexpected Kaggle status KernelWorkerStatus.PAUSED"),
            ("", "unknown", "Unexpected Kaggle status "),
        ] {
            evaluate(&mut job, 0, format!("me/k has status \"{status}\"\n").as_bytes(), b"", 5000);
            assert_eq!((job.state.as_str(), job.detail.as_str()), (state, detail), "{status}");
        }
        // A status nobody knows is not a sign of life.
        let mut paused = Job { activity: 42, state: "running".into(), ..self::job("kaggle", json!({})) };
        evaluate(&mut paused, 0, b"me/k has status \"paused\"\n", b"", 5000);
        assert_eq!((paused.state.as_str(), paused.activity), ("unknown", 42));
        // An upgrade notice may come first, and the message may be empty.
        let reply = b"Warning: a newer version is out\nme/k has status \"error\"\nFailure message: \"\"\n";
        evaluate(&mut job, 0, reply, b"", 5000);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Error"));
    }

    #[test]
    fn a_kernel_that_runs_again_finishes_again() {
        let mut job = job("kaggle", json!({"kernel": "me/k", "cli": "kaggle"}));
        evaluate(&mut job, 0, b"me/k has status \"complete\"\n", b"", 6000);
        evaluate(&mut job, 0, b"me/k has status \"running\"\n", b"", 7000);
        assert_eq!((job.state.as_str(), job.activity), ("running", 6000));
        evaluate(&mut job, 0, b"me/k has status \"complete\"\n", b"", 8000);
        assert_eq!((job.state.as_str(), job.activity), ("done", 8000));
    }

    #[test]
    fn kaggle_errors_come_from_whichever_stream_has_them() {
        let refused = "Kaggle refused the credentials; run kaggle auth login";
        assert_eq!(kaggle_error(b"", b"401 Client Error: Unauthorized for url: https://", 1), refused);
        assert_eq!(kaggle_error(b"", b"401 Client Error: for url: https://", 1), refused);
        assert_eq!(kaggle_error(b"Unauthorized: you must download an API key\n", b"", 1), refused);
        assert_eq!(kaggle_error(b"noise\nNo kernel\n", b"", 1), "No kernel");
        assert_eq!(kaggle_error(b"noise\n", b"Connection reset\n", 1), "Connection reset");
        assert_eq!(kaggle_error(b"", b"", 3), "Exited with code 3");
    }

    #[test]
    fn error_text_says_what_it_can() {
        for aws in [true, false] {
            assert_eq!(error_text(b"", 7, aws), "Exited with code 7");
            assert_eq!(error_text(b" \n\r\n", 7, aws), "Exited with code 7");
            assert_eq!(error_text(b"first\nlast\n\n", 7, aws), "last");
            assert_eq!(error_text(b"\xff\n", 7, aws), "\u{fffd}");
        }
        let session = "AWS session ended; run aws login";
        assert_eq!(error_text(b"(ExpiredToken) when calling the DescribeInstances operation", 254, true), session);
        assert_eq!(error_text(b"Token has EXPIRED and refresh failed", 255, true), session);
        assert_eq!(error_text(b"Refresh failed. Please run aws login.", 255, true), session);
        assert_eq!(error_text(b"Unable to locate credentials", 253, false), "Unable to locate credentials");
    }

    #[test]
    fn aws_is_asked_about_one_instance_in_its_region() {
        let mut job = job_with_instance();
        let without = command(&job).unwrap();
        assert_eq!(without.program, "aws");
        assert_eq!(without.args[..4], ["ec2", "describe-instances", "--instance-ids", "i-0123456789abcdef0"]);
        let query = "Reservations[0].Instances[0].\
                     {state:State.Name,launch:LaunchTime,lifecycle:InstanceLifecycle,reason:StateTransitionReason}";
        assert_eq!(without.args[4..], ["--output", "json", "--query", query]);
        job.spec.insert("region".into(), json!("ap-south-1"));
        let with = command(&job).unwrap().args;
        assert_eq!(with[..without.args.len()], without.args);
        assert_eq!(with[without.args.len()..], ["--region", "ap-south-1"]);
    }

    #[test]
    fn a_local_job_needs_no_command() {
        assert!(command(&job("local", json!({"command": "true"}))).is_none());
    }

    #[test]
    fn gh_is_asked_for_the_branch_as_named() {
        let job = job("git", json!({"repo": "o/r", "branch": "feature/näme"}));
        let command = command(&job).unwrap();
        assert_eq!(command.program, "gh");
        assert_eq!(command.args[..2], ["api", "repos/o/r/commits/feature/näme"]);
        // When it was committed (a rebase keeps the author's date), and its subject.
        let filter = r#"[.commit.committer.date, (.commit.message|split("\n")[0])]|@tsv"#;
        assert_eq!(command.args[2..], ["--jq", filter]);
    }

    #[test]
    fn the_ssh_script_reports_a_process_only_when_given_one() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("run.log"), "step 9\n").unwrap();
        // The line about the process, from the script run in a real shell.
        let process = |pid: Value| {
            let job = job("ssh", json!({"host": "box", "log": "~/run.log", "pid": pid}));
            let script = command(&job).unwrap().args.pop().unwrap();
            let mut sh = std::process::Command::new("sh");
            let output = sh.args(["-c", &script]).env("HOME", dir.path()).output().unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            text.lines().skip_while(|line| *line != SSH_MARKER).nth(3).unwrap().to_string()
        };
        assert_eq!(process(Value::Null), "-");
        assert_eq!(process(json!(0)), "-");
        // kill -0 -1 would ask about every process there is.
        assert_eq!(process(json!(-1)), "-");
        assert_eq!(process(json!(std::process::id())), "alive");
        // The job itself, in a container.
        assert_eq!(process(json!(1)), "alive");
        // Above the kernel's largest pid.
        assert_eq!(process(json!(99_999_999)), "dead");
    }

    #[test]
    fn a_remote_process_waiting_to_be_reaped_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("run.log"), "saved\n").unwrap();
        // Not waited for, so once it exits it stays a zombie.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap().contains(") Z ") {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut job = job("ssh", json!({"host": "box", "log": "~/run.log", "pid": child.id()}));
        let output = through_login_shell("sh", &job, dir.path()).unwrap();
        child.wait().unwrap();
        evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("ended", "saved"));
    }

    #[test]
    fn only_a_process_known_to_be_a_zombie_counts_as_dead() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("run.log"), "step 9\n").unwrap();
        let own = std::process::id();
        // A stand-in for /proc: the state of the process, then of its threads.
        let process = |pid: u32, status: Option<&str>, threads: &[&str]| {
            let proc = tempfile::tempdir().unwrap();
            let of = proc.path().join(pid.to_string());
            if let Some(state) = status {
                fs::create_dir(&of).unwrap();
                fs::write(of.join("status"), format!("Name:\tState: Z\nUmask:\t0022\nState:\t{state}\n")).unwrap();
            }
            for (i, state) in threads.iter().enumerate() {
                let task = of.join(format!("task/{i}"));
                fs::create_dir_all(&task).unwrap();
                fs::write(task.join("status"), format!("Name:\tx\nState:\t{state}\n")).unwrap();
            }
            let job = job("ssh", json!({"host": "box", "log": "~/run.log", "pid": pid}));
            let script = command(&job).unwrap().args.pop().unwrap();
            let script = script.replace("/proc/", &format!("{}/", proc.path().display()));
            let mut sh = std::process::Command::new("sh");
            let output = sh.args(["-c", &script]).env("HOME", dir.path()).output().unwrap();
            String::from_utf8(output.stdout).unwrap().lines().nth(4).unwrap().to_string()
        };
        for state in ["R (running)", "S (sleeping)", "D (disk sleep)", "T (stopped)", "t (tracing stop)", "I (idle)"] {
            assert_eq!(process(own, Some(state), &[state]), "alive", "{state}");
        }
        assert_eq!(process(own, Some("Z (zombie)"), &["Z (zombie)"]), "dead");
        assert_eq!(process(own, Some("X (dead)"), &["X (dead)"]), "dead");
        // The first thread has exited, and the others work on.
        assert_eq!(process(own, Some("Z (zombie)"), &["Z (zombie)", "S (sleeping)"]), "alive");
        // No /proc, as on macOS: only the signal tells.
        assert_eq!(process(own, None, &[]), "alive");
        assert_eq!(process(99_999_999, None, &[]), "dead");
        // Another user's process, which cannot be signalled, and whose files
        // /proc may hide (hidepid=1).
        assert_eq!(process(99_999_999, Some("S (sleeping)"), &["S (sleeping)"]), "alive");
        assert_eq!(process(99_999_999, Some("Z (zombie)"), &["Z (zombie)"]), "dead");
        assert_eq!(process(99_999_999, Some(""), &[]), "alive");
    }

    #[test]
    fn a_remote_progress_bar_is_not_sent_whole() {
        let dir = tempfile::tempdir().unwrap();
        let probe = |log: &str| {
            fs::write(dir.path().join("run.log"), log).unwrap();
            let mut job = ssh();
            let output = through_login_shell("sh", &job, dir.path()).unwrap();
            evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
            assert_eq!(job.state, "running");
            (output.stdout.len(), job.detail)
        };
        // One line of 1 MB, as tqdm writes it.
        let bar = "\r12345/50000 |███ |".repeat(50_000) + "\r49999/50000 |███ |";
        let (sent, detail) = probe(&bar);
        assert_eq!(detail, "49999/50000 |███ |");
        assert!(sent < 20_000, "{sent} bytes");
        // An ordinary log still costs its last three lines, and a line that
        // is only fairly long still shows from its start.
        let (sent, detail) = probe(&"step 8\n".repeat(5000));
        assert_eq!(detail, "step 8");
        assert!(sent < 100, "{sent} bytes");
        let (_, detail) = probe(&format!("step 8\nmetrics {}\n", "0.25 ".repeat(3000)));
        assert!(detail.starts_with("metrics 0.25"), "{detail}");
    }

    #[test]
    fn a_line_cut_inside_a_character_starts_at_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        // One line longer than any check reads, moved a byte at a time so the
        // cut lands on each byte of a character.
        for before in 0..4 {
            let line = format!("{}{}\n", "x".repeat(before), "😀".repeat(10_000));
            for name in ["run.log", "job.log"] {
                fs::write(dir.path().join(name), &line).unwrap();
            }
            let mut remote = ssh();
            let output = through_login_shell("sh", &remote, dir.path()).unwrap();
            evaluate(&mut remote, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
            assert_eq!(remote.detail, "😀".repeat(200), "remote, {before}");

            let mut local = alive(dir.path());
            evaluate_local(&mut local, now(), 0);
            assert_eq!(local.detail, "😀".repeat(200), "local, {before}");
        }
        // The first and last bytes that only continue a character, and no more
        // of them than one character can leave.
        assert_eq!(last_line(b"\x80\xbfx"), "x");
        assert_eq!(last_line(b"\x80\x80\x80\x80x"), "\u{fffd}x");
    }

    #[test]
    fn start_ticks_of_no_process_are_empty() {
        for pid in [0, -1, i64::MIN, 99_999_999, i64::MAX] {
            assert_eq!(start_ticks(pid), "", "{pid}");
        }
    }

    #[test]
    fn a_process_cannot_fake_its_state_with_its_name() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        // The kernel names a process after the path it was started by.
        let path = dir.path().join("x) Z 1 2 (y");
        std::os::unix::fs::symlink("/bin/sh", &path).unwrap();
        let mut child = std::process::Command::new(&path)
            .arg0("sh")
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i64::from(child.id());
        // spawn can return a moment before the kernel sets the new name.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().contains("(x) Z 1 2 (y)") {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let ticks = start_ticks(pid);
        // Waiting closes its stdin, which ends it.
        child.wait().unwrap();
        assert!(ticks.parse::<u64>().is_ok_and(|ticks| ticks > 0), "{ticks:?}");
        assert_eq!(start_ticks(pid), "");
    }

    #[test]
    fn tail_reads_no_more_than_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.log");
        let path = path.to_str().unwrap();
        assert_eq!(tail(path, 4), b"");
        fs::write(path, "abcd").unwrap();
        assert_eq!(tail(path, 5), b"abcd");
        assert_eq!(tail(path, 4), b"abcd");
        assert_eq!(tail(path, 3), b"bcd");
        assert_eq!(tail(dir.path().to_str().unwrap(), 4), b"");
    }

    #[test]
    fn mtime_needs_a_file_from_after_1970() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        assert_eq!(mtime(&path), None);
        write_at(&path, "", 1_800_000_000);
        assert_eq!(mtime(&path), Some(1_800_000_000));
        let before = UNIX_EPOCH - Duration::from_secs(5);
        File::options().write(true).open(&path).unwrap().set_modified(before).unwrap();
        assert_eq!(mtime(&path), None);
    }

    #[test]
    fn an_exit_file_counts_once_it_holds_a_whole_number() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.exit");
        let path = path.to_str().unwrap();
        assert_eq!(exit_code(path), None);
        for (text, code) in [
            (&b""[..], None),
            (b"\n", None),
            (b"x\n", None),
            (b"1 2\n", None),
            (b"\xff\n", None),
            (b"99999999999\n", None),
            (b"0\n", Some(0)),
            (b" 137 \n", Some(137)),
        ] {
            fs::write(path, text).unwrap();
            assert_eq!(exit_code(path), code, "{text:?}");
        }
    }

    #[test]
    fn an_empty_exit_file_is_not_an_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("job.log"), "step 9\n").unwrap();
        fs::write(dir.path().join("job.exit"), "").unwrap();
        // Created by the wrapper, but not written yet.
        let mut job = alive(dir.path());
        evaluate_local(&mut job, now(), 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "step 9"));
        // The wrapper is gone, and the disk was too full for the code.
        let mut job = local(dir.path());
        evaluate_local(&mut job, now(), 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Stopped without an exit code"));
    }

    #[test]
    fn a_finished_local_job_dates_from_its_exit_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = local(dir.path());
        write_at(&dir.path().join("job.exit"), "3\n", 1_800_000_000);
        // No log: nothing to add to the code.
        evaluate_local(&mut job, 1_800_009_000, 0);
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("failed", "Exit code 3"));
        assert_eq!((job.activity, job.checked), (1_800_000_000, 1_800_009_000));
    }

    #[test]
    fn a_live_job_without_a_log_is_as_old_as_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = Job { created: 1_800_000_000, ..alive(dir.path()) };
        evaluate_local(&mut job, 1_800_000_060, 0);
        assert_eq!((job.state.as_str(), job.activity), ("running", 1_800_000_000));
        evaluate_local(&mut job, 1_800_001_201, 0);
        assert_eq!(job.state, "stalled");
    }

    #[test]
    fn a_local_log_dated_1970_is_stalled_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = alive(dir.path());
        write_at(&dir.path().join("job.log"), "x\n", 0);
        evaluate_local(&mut job, 1_800_000_000, 0);
        assert_eq!(job.state, "stalled");
        // Nothing at all known about when it last did something.
        let mut job = Job { created: 0, ..alive(dir.path()) };
        fs::remove_file(dir.path().join("job.log")).unwrap();
        evaluate_local(&mut job, 1_800_000_000, 0);
        assert_eq!(job.state, "running");
    }

    #[test]
    fn clocks_that_run_backwards_do_not_stall_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = alive(dir.path());
        write_at(&dir.path().join("job.log"), "x\n", 1_800_000_000);
        evaluate_local(&mut job, 1_800_000_060, 500);
        // The wall clock is set back a day, and the suspend clock restarts.
        evaluate_local(&mut job, 1_799_913_600, 0);
        assert_eq!((job.state.as_str(), job.suspended, job.suspend_seen), ("running", 0, 0));
        // Sleep after that counts from the new reading.
        evaluate_local(&mut job, 1_800_002_000, 900);
        assert_eq!((job.state.as_str(), job.suspended), ("running", 900));
    }

    /// Runs an ssh job's command with this as the user's ssh configuration.
    /// Every host is reached through a program, so nothing leaves the machine.
    /// None where ssh is not installed.
    fn through_ssh(config: &str, more: &[&str]) -> Option<std::process::Output> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config");
        fs::write(&file, config.replace("DIR", dir.path().to_str().unwrap())).unwrap();
        let mut ssh = std::process::Command::new("ssh");
        ssh.arg("-F").arg(&file).args(more).args(command(&self::ssh()).unwrap().args);
        match ssh.stdin(std::process::Stdio::null()).output() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            output => Some(output.unwrap()),
        }
    }

    /// A proxy that fails the way one through SSM does without a login.
    const EXPIRED_PROXY: &str =
        "ProxyCommand sh -c \"echo 'Your session has expired. Please reauthenticate.' >&2; exit 1\"\n";

    #[test]
    fn a_proxy_error_is_seen_when_the_user_shares_connections() {
        let config = format!("{EXPIRED_PROXY}ControlMaster auto\nControlPath DIR/%C\nControlPersist 5\n");
        let Some(output) = through_ssh(&config, &[]) else { return };
        let mut job = ssh();
        evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", "AWS session ended; run aws login"));
        // Nor is a connection the user has open used, which could hang or die
        // with it.
        let settings = through_ssh(&config, &["-G"]).unwrap().stdout;
        let settings = String::from_utf8(settings).unwrap();
        assert!(settings.contains("controlmaster false\n"), "{settings}");
        assert!(!settings.contains("controlpath"), "{settings}");
    }

    #[test]
    fn a_remote_command_in_the_ssh_configuration_does_not_stop_the_check() {
        // Often `tmux attach`, to land in a session at every login.
        let config = format!("{EXPIRED_PROXY}RemoteCommand tmux attach\nRequestTTY yes\n");
        let Some(output) = through_ssh(&config, &[]) else { return };
        // As far as the proxy, not refused before it connects.
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains("Your session has expired"), "{err}");
    }

    #[test]
    fn a_check_opens_none_of_the_tunnels_in_the_ssh_configuration() {
        // The user's own session holds the port. With ExitOnForwardFailure a
        // second ssh gives up over it, and without, a check could take the
        // port just before the user connects.
        let config = "LocalForward 8888 localhost:8888\nExitOnForwardFailure yes\n";
        let Some(output) = through_ssh(config, &["-G"]) else { return };
        let settings = String::from_utf8(output.stdout).unwrap();
        assert!(settings.contains("clearallforwardings yes\n"), "{settings}");
    }

    #[test]
    fn an_expired_password_on_an_ssh_host_is_not_an_aws_login() {
        for (err, detail) in [
            (
                "WARNING: Your password has expired.\nPassword change required but no TTY available.\n",
                "Password change required but no TTY available.",
            ),
            (
                "All sessions are logged.\nYour account has expired; please contact your system administrator.\n",
                "Your account has expired; please contact your system administrator.",
            ),
            ("Certificate invalid: expired\nHost key verification failed.\n", "Host key verification failed."),
        ] {
            let mut job = ssh();
            evaluate(&mut job, 255, b"", err.as_bytes(), 5000);
            assert_eq!((job.state.as_str(), job.detail.as_str()), ("unknown", detail));
        }
        // What the AWS CLI says when it is the one that is signed out.
        for err in [
            "Your session has expired. Please reauthenticate using 'aws login'.",
            "Error when retrieving token from sso: Token has expired and refresh failed",
            "The SSO session associated with this profile has expired or is otherwise invalid.",
            "An error occurred (ExpiredTokenException) when calling the StartSession operation: The security token \
             included in the request is expired",
            "An error occurred (RequestExpired) when calling the StartSession operation: Request has expired.",
            "Credentials were refreshed, but the refreshed credentials are still expired.",
        ] {
            let mut job = ssh();
            let err = format!("{err}\nConnection closed by UNKNOWN port 65535\n");
            evaluate(&mut job, 255, b"", err.as_bytes(), 5000);
            assert_eq!(job.detail, "AWS session ended; run aws login", "{err}");
        }
    }

    #[test]
    fn a_remote_log_may_start_with_a_dash() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("-run.log"), "step 9\n").unwrap();
        // Relative to the login directory, so nothing comes before the dash.
        let mut job = job("ssh", json!({"host": "box", "log": "-run.log"}));
        let script = command(&job).unwrap().args.pop().unwrap();
        let mut sh = std::process::Command::new("sh");
        let output = sh.args(["-c", &script]).current_dir(dir.path()).output().unwrap();
        evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
        assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "step 9"));
    }

    #[test]
    fn tabs_keep_the_columns_of_a_line_apart() {
        assert_eq!(last_line(b"epoch\tloss\n12\t0.034\n"), "12 0.034");
        assert_eq!(last_line(b"\t12\t0.034\t\n"), "12 0.034");
    }

    #[test]
    fn a_line_of_control_characters_does_not_hide_the_one_before() {
        // A script that rings the bell once it is done.
        assert_eq!(last_line(b"saved the model\n\x07\n"), "saved the model");
        assert_eq!(last_line(b"saved the model\n \x07 \x08\x1b\x7f\n"), "saved the model");
        assert_eq!(last_line(b"\x07 saved the model \x07\n"), "saved the model");
        assert_eq!(last_line(b"\x07\n"), "");
    }

    #[test]
    fn text_from_a_service_is_one_short_line_without_control_characters() {
        let long = "x".repeat(300);
        let cut = "x".repeat(200);
        let mut git = job("git", json!({"repo": "o/r", "branch": "b"}));
        evaluate(&mut git, 0, b"2026-11-09T07:14:28Z\t\x1b[31mFix\x1b[0m the\x07 loader\x1b[2J\n", b"", now());
        let mut kaggle = job("kaggle", json!({"kernel": "me/k", "cli": "kaggle"}));
        evaluate(&mut kaggle, 0, b"k has status \"error\"\nFailure message: \"\x1b[31mout of\x07 memory\x1b[0m\"\n", b"", 1);
        let mut odd = kaggle.clone();
        evaluate(&mut odd, 0, format!("k has status \"\x1b[1m{long}\"\n").as_bytes(), b"", 1);
        let mut ec2 = job_with_instance();
        evaluate(&mut ec2, 0, br#"{"state":"stopped","reason":"User\u001b[31m initiated\n(spot)\u0007"}"#, b"", 1);
        let mut wordy = job_with_instance();
        evaluate(&mut wordy, 0, format!(r#"{{"state":"stopped","reason":"{long}"}}"#).as_bytes(), b"", 1);
        assert_eq!(
            [&git, &kaggle, &odd, &ec2, &wordy].map(|job| job.detail.as_str()),
            [
                "Fix the loader",
                "out of memory",
                &format!("Unexpected Kaggle status {cut}"),
                "stopped: User initiated (spot)",
                &format!("stopped: {cut}"),
            ]
        );
    }

    #[test]
    fn titles_links_and_short_escapes_are_dropped_from_a_line() {
        for (text, line) in [
            // A terminal title, ended either way.
            ("\x1b]0;user@box: ~\x07step 9", "step 9"),
            ("step 9\x1b]2;training\x1b\\", "step 9"),
            ("\x1bktraining\x1b\\step 9", "step 9"),
            // A link, as gcc, cargo, ls and gh print them.
            ("see \x1b]8;;https://a.b/c?d=1\x1b\\the docs\x1b]8;;\x1b\\ now", "see the docs now"),
            ("see \x1b]8;id=1;https://a.b/c\x07the docs\x1b]8;;\x07 now", "see the docs now"),
            // Text for tmux or a graphics protocol, which ends only at ESC \.
            ("\x1bPtmux;x\x07y\x1b\\step\x1b_Gf=100;AAAA\x1b\\ 9", "step 9"),
            // Save and restore the cursor, keypad modes, up a line, reset.
            ("\x1b7step\x1b8 \x1b=9\x1b> of\x1bM 10\x1bc", "step 9 of 10"),
            // Any charset, for either set.
            ("\x1b(0\x1b)Bstep\x1b*B\x1b%G 9\x1b#8", "step 9"),
        ] {
            assert_eq!(last_line(format!("step 8\n{text}\n").as_bytes()), line, "{text:?}");
        }
        // Nothing but a title: the line before says more.
        assert_eq!(last_line(b"step 8\n\x1b]0;user@box\x07\n"), "step 8");
    }

    #[test]
    fn an_escape_sequence_cut_short_takes_no_text_with_it() {
        for (text, line) in [
            // The log ends in the middle of one, as it is being written.
            ("step 9\x1b", "step 9"),
            ("step 9\x1b[", "step 9"),
            ("step 9\x1b[38;5", "step 9"),
            ("step 9\x1b(", "step 9"),
            // Or it stops making sense.
            ("\x1b[3é step 9", "é step 9"),
            ("\x1b[1\x1b[32mstep 9", "step 9"),
            ("\x1b(\x1b[mstep 9", "step 9"),
            ("\x1b\x1b[mstep 9", "step 9"),
            ("\x1bé step 9", "é step 9"),
            // A title that never ends may have the line's text in it.
            ("\x1b]0;step 9", "step 9"),
            ("\x1b]0;step\x1b[32m 9", "step 9"),
            ("\x1b]", "step 8"),
        ] {
            assert_eq!(last_line(format!("step 8\n{text}\n").as_bytes()), line, "{text:?}");
        }
    }

    #[test]
    fn a_progress_bar_that_clears_itself_still_says_something() {
        // tqdm with leave=False pads its line with spaces, others erase it.
        let bar = "\r 50%|██  |\r100%|████|";
        for clear in ["\r         \r", "\r\x1b[K", "\r\x1b[2K\r"] {
            // As on a terminal, the line before the bar is the last one left.
            assert_eq!(last_line(format!("saved\n{bar}{clear}").as_bytes()), "saved", "{clear:?}");
            // With no other line, which is all of a long bar's log that is
            // read, the bar beats nothing.
            assert_eq!(last_line(format!("{bar}{clear}").as_bytes()), "100%|████|", "{clear:?}");
        }
    }

    #[test]
    fn a_stored_number_out_of_range_does_not_crash_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let job = alive(dir.path());
        let now = 1_800_000_000;
        // From a jobs.json edited by hand. With no log, the job is as old as
        // its created says.
        for extreme in [i64::MIN, -1, 0, i64::MAX] {
            for (name, mut job) in [
                ("suspended", Job { suspended: extreme, activity: 7, created: 7, ..job.clone() }),
                ("suspended, then sleep", Job { suspended: extreme, suspend_seen: 5, ..job.clone() }),
                ("suspend_seen", Job { suspend_seen: extreme, ..job.clone() }),
                ("created", Job { created: extreme, suspend_seen: 5, ..job.clone() }),
                ("activity", Job { activity: extreme, ..job.clone() }),
                ("stall_minutes", Job { stall_minutes: extreme, ..job.clone() }),
            ] {
                let checked = std::panic::catch_unwind(move || {
                    evaluate_local(&mut job, now, 900);
                    job.state
                });
                assert!(checked.is_ok_and(|state| state == "running" || state == "stalled"), "{name}: {extreme}");
            }
        }
        // A pid no process can have is no process.
        for pid in [i64::MIN, -1, 0, i64::MAX] {
            let mut job = job.clone();
            job.spec.insert("pid".into(), json!(pid));
            evaluate_local(&mut job, now, 900);
            assert_eq!(job.state, "failed", "{pid}");
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        const STATES: [&str; 6] = ["running", "stalled", "done", "failed", "ended", "unknown"];

        /// No regression files, and fewer cases for tests that start a shell.
        fn cases(cases: u32) -> ProptestConfig {
            ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() }
        }

        /// Output that is sometimes noise, and often the pieces of a real
        /// reply in an order no tool would send.
        fn output() -> impl Strategy<Value = Vec<u8>> {
            let piece = prop_oneof![
                Just(b"@deadbeat\n".to_vec()),
                any::<i64>().prop_map(|n| format!("{n}\n").into_bytes()),
                prop::sample::select(vec!["alive\n", "dead\n", "-\n", "\t", "\\", "\r", "\0", "\x1b[", "null", "\""])
                    .prop_map(|s| s.as_bytes().to_vec()),
                Just(b"2026-11-09T07:14:28Z\t".to_vec()),
                Just(br#"{"state":"running","launch":"9999-12-31T23:59:59Z"}"#.to_vec()),
                Just(b"me/k has status \"KernelWorkerStatus.ERROR\"\nFailure message: ".to_vec()),
                prop::collection::vec(any::<u8>(), 0..20),
            ];
            prop::collection::vec(piece, 0..8).prop_map(|pieces| pieces.concat())
        }

        /// Text for a shell, rich in what a shell treats specially. No NUL,
        /// which no argument can hold.
        fn shell_text() -> impl Strategy<Value = String> {
            let special = ["'", "\"", "\\", "$HOME", "`id`", "\n", " ", "~/", "~", "*", "-", "!", ";"];
            let special = prop::sample::select(special.to_vec());
            prop::collection::vec(prop_oneof![special.prop_map(String::from), "[^\0]{0,4}"], 0..8)
                .prop_map(|pieces| pieces.concat())
        }

        /// What a real sh makes of a quoted word.
        fn through_sh(word: &str) -> String {
            let output = std::process::Command::new("sh")
                .args(["-c", &format!("printf %s {word}")])
                .env("HOME", "/home/o'brien $x")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        }

        proptest! {
            #![proptest_config(cases(512))]

            #[test]
            fn any_reply_leaves_a_documented_state(
                kind in prop::sample::select(vec!["ssh", "ec2", "git", "kaggle", "local", "later", ""]),
                before in prop::sample::select(STATES.to_vec()),
                code in prop_oneof![Just(0), any::<i32>()],
                (out, err) in (output(), output()),
                now in any::<i64>(),
                stall_minutes in any::<i64>(),
            ) {
                let mut job = Job { state: before.into(), stall_minutes, ..job(kind, json!({})) };
                evaluate(&mut job, code, &out, &err, now);
                prop_assert!(STATES.contains(&job.state.as_str()), "{}", job.state);
                prop_assert_eq!(job.checked, now);
                // A log can hold NULs, and notify-send cannot be given one. A
                // commit subject may keep a tab.
                prop_assert!(!job.detail.contains(|c: char| c.is_control() && c != '\t'), "{:?}", job.detail);
                prop_assert!(job.detail.chars().count() <= 230, "{:?}", job.detail);
            }

            #[test]
            fn an_ssh_reply_gives_the_state_its_ages_imply(
                now in 1_700_000_000..2_000_000_000_i64,
                skew in -100_000..100_000_i64,
                age in prop_oneof![-5..10_000_i64, 0..1_600_000_000_i64],
                stall_minutes in 1..200_i64,
                process in prop::sample::select(vec!["alive", "dead", "-"]),
                banner in "[a-z \n]{0,30}",
            ) {
                let mut job = Job { stall_minutes, ..ssh() };
                let remote = now + skew;
                let reply = format!("{banner}\n@deadbeat\n{remote}\n{}\n{process}\nstep 9\n", remote - age);
                evaluate(&mut job, 0, reply.as_bytes(), b"", now);
                let expected = match process {
                    "dead" => "ended",
                    _ if age > stall_minutes * 60 => "stalled",
                    _ => "running",
                };
                prop_assert_eq!((job.state.as_str(), job.detail.as_str()), (expected, "step 9"));
                prop_assert_eq!(job.activity, now - age);
            }

            #[test]
            fn a_line_is_short_and_on_one_line(text in prop::collection::vec(any::<u8>(), 0..2000)) {
                let line = last_line(&text);
                prop_assert!(line.chars().count() <= 200);
                prop_assert!(!line.contains(['\n', '\r', '\0']), "{:?}", line);
            }

            #[test]
            fn a_line_is_clean_and_cleaning_it_again_changes_nothing(
                pieces in prop::collection::vec(
                    prop_oneof![
                        prop::sample::select(vec![
                            "\x1b", "\x1b[", "\x1b]0;", "\x1b\\", "\x1bP", "\x07", "\t", "\r", "\n", "\0", "\u{9b}", " ",
                            "31", ";", "m", "(", "B", "\\", "]", "k",
                        ]).prop_map(String::from),
                        "[ -~é]{0,60}",
                        any::<String>(),
                    ],
                    0..30,
                ),
            ) {
                let line = last_line(pieces.concat().as_bytes());
                prop_assert!(!line.contains(char::is_control), "{:?}", line);
                prop_assert_eq!(line.trim(), line.as_str());
                prop_assert_eq!(last_line(line.as_bytes()), line);
            }

            #[test]
            fn a_line_keeps_its_text_and_loses_its_colours(
                pieces in prop::collection::vec(("[a-zé\\[;0-9]{1,6}", "\x1b\\[[0-?]{0,8}[ -/]{0,2}[@-~]"), 1..20),
                before in "[a-z\n\r]{0,20}",
            ) {
                let coloured: String = pieces.iter().flat_map(|(text, code)| [code.as_str(), text.as_str()]).collect();
                let plain: String = pieces.iter().flat_map(|(text, _)| text.chars()).take(200).collect();
                prop_assert_eq!(last_line(format!("{before}\r{coloured}\x1b[0m\n\n").as_bytes()), plain);
            }

            #[test]
            fn a_commit_subject_survives_tsv(subject in "([a-zé \\\\tnr]|\t){0,40}") {
                let mut job = job("git", json!({"repo": "o/r", "branch": "b"}));
                let escaped = subject.replace('\\', r"\\").replace('\t', r"\t");
                evaluate(&mut job, 0, format!("2026-11-09T07:14:28Z\t{escaped}\n").as_bytes(), b"", now());
                prop_assert_eq!(job.detail, subject.trim());
            }

            #[test]
            fn suspended_time_fits_between_the_write_and_now(
                // For each check: seconds awake and asleep since the last one,
                // and how long before it the log was written, if it was.
                checks in prop::collection::vec((1..2000_i64, 0..20_000_i64, prop::option::of(0..3000_i64)), 1..20),
                slept_before in 0..100_000_i64,
            ) {
                let started = 1_800_000_000;
                let (mut now, mut asleep, mut wrote) = (started, slept_before, started);
                let mut job = Job { activity: started, suspend_seen: slept_before, ..Job::default() };
                let mut slept_since_seen_write = 0;
                for (awake, slept, written) in checks {
                    let previous = now;
                    now += awake + slept;
                    asleep += slept;
                    slept_since_seen_write += slept;
                    if let Some(ago) = written {
                        wrote = (now - ago).max(previous + 1);
                        slept_since_seen_write = slept;
                    }
                    track_suspend(&mut job, wrote, now, asleep);
                    job.activity = wrote; // as mark_activity does
                    prop_assert!(job.suspended >= 0);
                    prop_assert!(job.suspended <= now - wrote, "{} of {}", job.suspended, now - wrote);
                    // Nor more than the machine slept, and all of it if the
                    // log has been quiet throughout.
                    prop_assert!(job.suspended <= slept_since_seen_write);
                    if written.is_none() && wrote == started {
                        prop_assert_eq!(job.suspended, asleep - slept_before);
                    }
                }
            }

            #[test]
            fn any_stored_job_can_be_tracked(
                (created, activity, stall_minutes) in (any::<i64>(), any::<i64>(), any::<i64>()),
                (suspended, suspend_seen) in (any::<i64>(), any::<i64>()),
                same in any::<bool>(),
                (now, asleep) in (any::<i64>(), any::<i64>()),
            ) {
                let created = if same { activity } else { created };
                let mut job =
                    Job { created, stall_minutes, activity, suspended, suspend_seen, ..alive(Path::new("/nonexistent")) };
                evaluate_local(&mut job, now, asleep);
                prop_assert!(["running", "stalled"].contains(&job.state.as_str()), "{}", job.state);
                prop_assert_eq!((job.activity, job.checked, job.suspend_seen), (created.max(activity), now, asleep));
            }

            #[test]
            fn suspended_time_is_never_negative_whatever_the_clocks_do(
                checks in prop::collection::vec((0..4_000_000_000_i64, 0..4_000_000_000_i64, 0..1_000_000_i64), 1..10),
            ) {
                let mut job = Job::default();
                for (wrote, now, asleep) in checks {
                    track_suspend(&mut job, wrote, now, asleep);
                    job.activity = wrote;
                    prop_assert!(job.suspended >= 0);
                    prop_assert_eq!(job.suspend_seen, asleep);
                }
            }
        }

        proptest! {
            #![proptest_config(cases(64))]

            #[test]
            fn a_quoted_word_survives_a_shell(text in shell_text()) {
                prop_assert_eq!(through_sh(&shell_quote(&text)), text);
            }

            #[test]
            fn a_remote_path_changes_only_its_home(text in shell_text()) {
                let home = "/home/o'brien $x";
                let expected = match text.strip_prefix('~') {
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
                    _ => text.clone(),
                };
                prop_assert_eq!(through_sh(&remote_path(&text)), expected);
            }

            #[test]
            fn a_log_with_any_name_is_found_through_any_login_shell(text in shell_text(), in_home in any::<bool>()) {
                let name = format!("x{}", text.replace('/', "|"));
                let dir = tempfile::tempdir().unwrap();
                fs::write(dir.path().join(&name), "step 9\n").unwrap();
                let path = if in_home { format!("~/{name}") } else { dir.path().join(&name).to_str().unwrap().into() };
                for shell in LOGIN_SHELLS {
                    let mut job = job("ssh", json!({"host": "box", "log": path}));
                    let Some(output) = through_login_shell(shell, &job, dir.path()) else { continue };
                    evaluate(&mut job, output.status.code().unwrap(), &output.stdout, &output.stderr, now());
                    prop_assert_eq!((job.state.as_str(), job.detail.as_str()), ("running", "step 9"), "{}", shell);
                }
            }

            #[test]
            fn tail_is_the_end_of_the_file(
                content in prop::collection::vec(any::<u8>(), 0..200),
                bytes in 0..250_usize,
            ) {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("x");
                fs::write(&path, &content).unwrap();
                let expected = &content[content.len().saturating_sub(bytes)..];
                prop_assert_eq!(tail(path.to_str().unwrap(), bytes as u64), expected);
            }
        }
    }
}
