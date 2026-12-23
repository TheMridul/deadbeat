//! Drives the real binary against a scratch state directory.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use deadbeat::clock::{Clock, System};
use serde_json::Value;

fn deadbeat(state: &Path, args: &[&str]) -> (bool, Value, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_deadbeat"))
        .args(args)
        .env("DEADBEAT_STATE_DIR", state)
        // Keep the test from showing desktop notifications.
        .env("PATH", "/usr/bin:/bin")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let json = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (output.status.success(), json, String::from_utf8_lossy(&output.stderr).to_string())
}

#[test]
fn a_run_job_goes_from_running_to_done_and_can_be_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (ok, job, _) = deadbeat(dir.path(), &["run", "--name", "greet", "--json", "--", "sh", "-c", "echo hello there"]);
    assert!(ok);
    let id = job["id"].as_str().unwrap().to_string();
    assert_eq!(job["state"], "running");

    let deadline = Instant::now() + Duration::from_secs(10);
    let state = loop {
        let (_, jobs, _) = deadbeat(dir.path(), &["check", "--json"]);
        let state = jobs[0]["state"].as_str().unwrap().to_string();
        if state != "running" || Instant::now() > deadline {
            break jobs[0].clone();
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(state["state"], "done");
    assert_eq!(state["detail"], "hello there");
    assert_eq!(state["notified"], "done");
    assert_eq!(state["source"], "sh -c 'echo hello there'");

    let (ok, removed, _) = deadbeat(dir.path(), &["remove", &id, "--json"]);
    assert!(ok);
    assert_eq!(removed["removed"], id.as_str());
    let (_, jobs, _) = deadbeat(dir.path(), &["list", "--json"]);
    assert_eq!(jobs, Value::Array(vec![]));
}

#[test]
fn a_command_that_takes_dash_h_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (ok, job, err) = deadbeat(dir.path(), &["run", "--name", "sizes", "--json", "--", "echo", "-h"]);
    assert!(ok, "{err}");
    assert_eq!(job["source"], "echo -h");
    let (_, jobs, _) = deadbeat(dir.path(), &["list", "--json"]);
    assert_eq!(jobs.as_array().unwrap().len(), 1);
}

#[test]
fn version_answers_every_way_it_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!("deadbeat {}\n", env!("CARGO_PKG_VERSION"));
    let sandbox = Sandbox::new();
    // Like --help, it runs nothing.
    for args in [&["--version"][..], &["version"], &["list", "--version"], &["run", "--version", "--", "touch", "x"]] {
        assert_eq!(finish(&mut sandbox.command(args)), (Some(0), text.clone(), String::new()), "{args:?}");
    }
    assert!(!sandbox.path("work/x").exists());
    let (ok, version, _) = deadbeat(dir.path(), &["version", "--json"]);
    assert!(ok);
    assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn a_kaggle_cli_found_through_a_relative_path_is_saved_absolute() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("kaggle");
    std::fs::write(&cli, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deadbeat"))
        .args(["add", "kaggle", "--name", "k", "--kernel", "me/k", "--json"])
        .current_dir(dir.path())
        .env("DEADBEAT_STATE_DIR", dir.path().join("state"))
        .env("PATH", ".:/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let job: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(job["spec"]["cli"], cli.to_str().unwrap());
}

#[test]
fn bad_input_fails_with_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let (ok, _, err) = deadbeat(dir.path(), &["add", "git", "--name", "x", "--repo", "noslash"]);
    assert!(!ok);
    assert_eq!(err.trim(), "deadbeat: add git needs --repo OWNER/REPO");
    let (ok, _, err) = deadbeat(dir.path(), &["remove", "ffffff"]);
    assert!(!ok);
    assert_eq!(err.trim(), "deadbeat: no job ffffff");
}

fn run_until_finished(state: &Path, command: &[&str]) -> Value {
    let mut args = vec!["run", "--json", "--"];
    args.extend_from_slice(command);
    let (ok, _, err) = deadbeat(state, &args);
    assert!(ok, "{err}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, jobs, _) = deadbeat(state, &["check", "--json"]);
        let job = jobs.as_array().unwrap().last().unwrap().clone();
        if job["state"] != "running" || Instant::now() > deadline {
            return job;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn shell_builtins_still_leave_an_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let job = run_until_finished(dir.path(), &["exit", "3"]);
    assert_eq!((&job["state"], &job["detail"]), (&Value::from("failed"), &Value::from("Exit code 3")));
    let job = run_until_finished(dir.path(), &["exec", "true"]);
    assert_eq!(job["state"], "done");
}

#[test]
fn a_command_that_cannot_be_recorded_is_never_started() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    std::fs::create_dir(&odd).unwrap();
    let state = dir.path().join("state");
    let output = Command::new(env!("CARGO_BIN_EXE_deadbeat"))
        .args(["run", "--", "touch", "started"])
        .current_dir(&odd)
        .env("DEADBEAT_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("is not UTF-8"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!odd.join("started").exists());
    assert_eq!(std::fs::read_dir(state.join("logs")).unwrap().count(), 0);
}

#[test]
fn a_damaged_jobs_file_is_reported_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let damaged = r#"{"jobs": [{"id": "a", "name": "keep", "kind": "git", "checked": null}]}"#;
    std::fs::write(dir.path().join("jobs.json"), damaged).unwrap();
    for args in [&["list"][..], &["check"], &["add", "git", "--name", "x", "--repo", "o/r"]] {
        let (ok, _, err) = deadbeat(dir.path(), args);
        assert!(!ok, "{args:?} should fail");
        assert!(err.contains("is damaged"), "{err}");
    }
    assert_eq!(std::fs::read_to_string(dir.path().join("jobs.json")).unwrap(), damaged);
}

#[test]
fn the_skill_installs_where_asked() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deadbeat"))
        .args(["skill", "install"])
        .env("DEADBEAT_SKILL_DIR", dir.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let skill = std::fs::read_to_string(dir.path().join("deadbeat/SKILL.md")).unwrap();
    assert!(skill.starts_with("---\nname: deadbeat"));
}

#[test]
fn a_notification_that_fails_is_sent_by_a_later_check() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    // Stands in for notify-send: fails while a "fail" file sits beside it,
    // as when no notification daemon is up yet, and logs every call.
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(
        bin.join("notify-send"),
        "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/calls\"\n[ ! -e \"$d/fail\" ]\n",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("notify-send"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(bin.join("fail"), "").unwrap();
    let check = || {
        let output = Command::new(env!("CARGO_BIN_EXE_deadbeat"))
            .args(["check", "--json"])
            .env("DEADBEAT_STATE_DIR", &state)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()[0].clone()
    };
    let calls = || std::fs::read_to_string(bin.join("calls")).unwrap_or_default().lines().count();

    let (ok, _, err) = deadbeat(&state, &["run", "--name", "greet", "--", "true"]);
    assert!(ok, "{err}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let job = loop {
        let job = check();
        if job["state"] != "running" || Instant::now() > deadline {
            break job;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!((&job["state"], &job["unsent"]), (&Value::from("done"), &Value::from("done")));
    assert_eq!(calls(), 1);

    // Still failing: tried again, still owed.
    assert_eq!(check()["unsent"], "done");
    assert_eq!(calls(), 2);

    // The daemon is up: sent once, then never again.
    std::fs::remove_file(bin.join("fail")).unwrap();
    assert_eq!(check()["unsent"], "");
    assert_eq!(calls(), 3);
    check();
    assert_eq!(calls(), 3);
}

#[test]
fn a_kaggle_kernel_that_completes_fetches_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    // Stands in for the kaggle CLI: the kernel is complete, and "output"
    // writes a file where it was asked to.
    let cli = dir.path().join("kaggle");
    std::fs::write(
        &cli,
        concat!(
            "#!/bin/sh\n",
            "case \"$2\" in\n",
            "  status) echo \"$3 has status \\\"KernelWorkerStatus.COMPLETE\\\"\" ;;\n",
            "  output) echo fetched > \"$5/result.txt\" ;;\n",
            "esac\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let bad_slug = ["add", "kaggle", "--name", "k", "--kernel", "me/train;rm"];
    let (ok, _, err) = deadbeat(&state, &bad_slug);
    assert!(!ok);
    assert!(err.contains("--kernel OWNER/SLUG"), "{err}");
    let no_cli = ["add", "kaggle", "--name", "k", "--kernel", "me/train", "--kaggle", "/nonexistent/kaggle"];
    let (ok, _, err) = deadbeat(&state, &no_cli);
    assert!(!ok);
    assert_eq!(err.trim(), "deadbeat: no kaggle CLI at /nonexistent/kaggle");

    let (cli, out_dir) = (cli.to_str().unwrap(), out.to_str().unwrap());
    let add = ["add", "kaggle", "--name", "train", "--kernel", "me/train", "--kaggle", cli, "--output", out_dir, "--json"];
    let (ok, job, err) = deadbeat(&state, &add);
    assert!(ok, "{err}");
    assert_eq!(job["source"], "me/train");

    let (_, jobs, _) = deadbeat(&state, &["check", "--json"]);
    assert_eq!(jobs[0]["state"], "done");
    assert_eq!(jobs[0]["notified"], "done");
    // The download is a job of its own, started in the output directory.
    assert_eq!(jobs[1]["name"], "train output");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !out.join("result.txt").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(std::fs::read_to_string(out.join("result.txt")).unwrap(), "fetched\n");

    // A second check announces nothing new and starts no second download.
    let (_, jobs, _) = deadbeat(&state, &["check", "--json"]);
    assert_eq!(jobs.as_array().unwrap().len(), 2);
}

#[test]
fn the_timer_leaves_jobs_that_a_check_starts_running() {
    // With systemd's default KillMode, a Kaggle download that the timer's
    // check starts dies when the check exits, and is reported as failed.
    let unit = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/pkgbuild/deadbeat.service")).unwrap();
    assert!(unit.lines().any(|line| line.trim() == "KillMode=process"), "{unit}");
}

/// A directory of its own for one test: state, home and working directory,
/// with stand-ins for every tool that would reach the network or the desktop.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let sandbox = Sandbox { dir: tempfile::tempdir().unwrap() };
        for dir in ["bin", "home", "work"] {
            std::fs::create_dir(sandbox.path(dir)).unwrap();
        }
        for tool in ["notify-send", "ssh", "aws", "gh"] {
            sandbox.script(&format!("bin/{tool}"), "exit 1");
        }
        // Every kernel is complete, and "output" writes a file where asked.
        sandbox.script(
            "bin/kaggle",
            "case $2 in\n\
             status) echo \"$3 has status \\\"KernelWorkerStatus.COMPLETE\\\"\" ;;\n\
             output) echo fetched > \"$5/result.txt\" ;;\n\
             esac",
        );
        sandbox
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn script(&self, name: &str, body: &str) {
        std::fs::write(self.path(name), format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(self.path(name), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_deadbeat"));
        command
            .args(args)
            .current_dir(self.path("work"))
            .env("DEADBEAT_STATE_DIR", self.path("state"))
            .env("HOME", self.path("home"))
            .env("PATH", format!("{}:/usr/bin:/bin", self.path("bin").display()))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove("XDG_STATE_HOME")
            .env_remove("DEADBEAT_SKILL_DIR");
        command
    }
}

/// Runs a command to its end: its exit code, stdout and stderr.
fn finish(command: &mut Command) -> (Option<i32>, String, String) {
    let output = command.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
    (output.status.code(), text(&output.stdout), text(&output.stderr))
}

fn json_of(command: &mut Command) -> Value {
    let (code, out, err) = finish(command);
    assert_eq!(code, Some(0), "{err}");
    serde_json::from_str(&out).unwrap()
}

/// What a file holds once something is written to it.
fn wait_for(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) if !text.is_empty() => return text,
            _ if Instant::now() > deadline => panic!("nothing in {} after 10 seconds", path.display()),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// What `kill -s SIGNAL PID` does with the pid that `deadbeat run` prints.
fn signal_pid(job: &Value, signal: i32) {
    let pid = libc::pid_t::try_from(job["spec"]["pid"].as_i64().unwrap()).unwrap();
    assert!(pid > 1);
    // SAFETY: kill has no memory effects.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

#[test]
fn a_command_keeps_every_variable_it_was_started_with() {
    let sandbox = Sandbox::new();
    let mut run = sandbox.command(&["run", "--json", "--", "sh", "-c", "echo \"$log $exitf\""]);
    let job = json_of(run.env("log", "debug").env("exitf", "mine"));
    wait_for(job["spec"]["exit"].as_str().unwrap());
    assert_eq!(wait_for(job["spec"]["log"].as_str().unwrap()), "debug mine\n");
}

#[test]
fn a_relative_state_directory_still_works_from_another_directory() {
    // The download runs in the output directory, where a log path relative to
    // this one leads nowhere.
    let sandbox = Sandbox::new();
    let add = ["add", "kaggle", "--name", "k", "--kernel", "me/k", "--output", "out"];
    assert_eq!(finish(sandbox.command(&add).env("DEADBEAT_STATE_DIR", "state")).0, Some(0));
    let jobs = json_of(sandbox.command(&["check", "--json"]).env("DEADBEAT_STATE_DIR", "state"));
    let exit = Path::new(jobs[1]["spec"]["exit"].as_str().unwrap());
    assert!(exit.starts_with(sandbox.path("work/state/logs")), "{}", exit.display());
    assert_eq!(wait_for(exit), "0\n");
    assert_eq!(wait_for(sandbox.path("work/out/result.txt")), "fetched\n");
}

#[test]
fn an_empty_skill_directory_variable_counts_as_unset() {
    let sandbox = Sandbox::new();
    let (code, _, err) = finish(sandbox.command(&["skill", "install"]).env("DEADBEAT_SKILL_DIR", ""));
    assert_eq!(code, Some(0), "{err}");
    assert!(sandbox.path("home/.agents/skills/deadbeat/SKILL.md").exists());
    assert_eq!(std::fs::read_dir(sandbox.path("work")).unwrap().count(), 0);
}

#[test]
fn a_path_that_is_not_utf8_never_panics_or_is_saved_wrong() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = Sandbox::new();
    let odd = sandbox.path("work").join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    std::fs::create_dir(&odd).unwrap();
    std::fs::copy(sandbox.path("bin/kaggle"), odd.join("kaggle")).unwrap();
    for option in [["--output", "out"], ["--kaggle", "./kaggle"]] {
        let mut args = vec!["add", "kaggle", "--name", "k", "--kernel", "me/k"];
        args.extend(option);
        let (code, _, err) = finish(sandbox.command(&args).current_dir(&odd));
        assert_eq!(code, Some(1), "{option:?}: {err}");
        assert!(err.starts_with("deadbeat: ") && err.contains("is not UTF-8"), "{option:?}: {err}");
    }
    assert_eq!(json_of(&mut sandbox.command(&["list", "--json"])), Value::Array(vec![]));
    // The skill needs no path in jobs.json, so it installs all the same.
    let installed = json_of(sandbox.command(&["skill", "install", "--json"]).env("DEADBEAT_SKILL_DIR", &odd));
    assert!(installed["installed"].as_str().unwrap().ends_with("/deadbeat/SKILL.md"));
    assert!(odd.join("deadbeat/SKILL.md").exists());
}

#[test]
fn a_run_with_an_empty_name_is_named_after_its_command() {
    let sandbox = Sandbox::new();
    let job = json_of(&mut sandbox.command(&["run", "--name", "", "--json", "--", "true"]));
    assert_eq!(job["name"], "true");
}

#[test]
fn a_repository_given_as_a_url_is_refused() {
    // GitHub's API has no such repository, so the job would stay unknown and
    // never notify.
    let sandbox = Sandbox::new();
    for repo in ["https://github.com/me/lab", "git@github.com:me/lab.git", "me/", "/lab", "me/lab/tree", "/", "mé/lab"]
    {
        let (code, _, err) = finish(&mut sandbox.command(&["add", "git", "--name", "g", "--repo", repo]));
        assert_eq!((code, err.as_str()), (Some(1), "deadbeat: add git needs --repo OWNER/REPO\n"), "{repo}");
    }
    let job = json_of(&mut sandbox.command(&["add", "git", "--name", "g", "--repo", "my-org/my_lab.js", "--json"]));
    assert_eq!(job["spec"]["repo"], "my-org/my_lab.js");
}

#[test]
fn output_nobody_can_read_never_panics() {
    let sandbox = Sandbox::new();
    for args in [&["list"][..], &["list", "--json"], &["help"], &["version"], &["skill", "install"]] {
        // As in deadbeat list | head -1: the reader has gone, which is no error.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let (code, _, err) = finish(sandbox.command(args).stdout(writer));
        assert_eq!((code, err.as_str()), (Some(0), ""), "{args:?}");
        // As in deadbeat list > file on a full disk: the output is lost.
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let (code, _, err) = finish(sandbox.command(args).stdout(full));
        assert_eq!(code, Some(1), "{args:?}: {err}");
        assert!(err.starts_with("deadbeat: cannot write the output: "), "{args:?}: {err}");
    }
}

#[test]
fn an_argument_that_is_not_utf8_fails_with_a_message() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = Sandbox::new();
    let mut run = sandbox.command(&["run", "--name", "x", "--", "touch"]);
    let (code, _, err) = finish(run.arg(std::ffi::OsStr::from_bytes(b"caf\xe9")));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.starts_with("deadbeat: ") && err.contains("not UTF-8"), "{err}");
}

#[test]
fn an_empty_home_is_not_the_working_directory() {
    assert_eq!(jobs_seen_from_a_directory_like_a_home(Some("")), Value::Array(vec![]));
}

#[test]
fn add_saves_what_each_kind_needs_with_its_default_stall_time() {
    use serde_json::json;
    let sandbox = Sandbox::new();
    let cli = sandbox.path("bin/kaggle");
    let out = sandbox.path("work/out");
    for (args, spec, source, stall) in [
        (&["ssh", "--host", "box", "--log", "~/x"][..], json!({"host": "box", "log": "~/x"}), "box:~/x", 20),
        (
            &["ssh", "--host", "box", "--log", "x", "--pid", "42", "--stall", "5"],
            json!({"host": "box", "log": "x", "pid": 42}),
            "box:x",
            5,
        ),
        // The job itself, in a container.
        (
            &["ssh", "--host", "box", "--log", "x", "--pid", "1"],
            json!({"host": "box", "log": "x", "pid": 1}),
            "box:x",
            20,
        ),
        (&["ec2", "--instance", "i-1"], json!({"instance": "i-1"}), "i-1", 20),
        (&["ec2", "--instance", "i-1", "--region", "r"], json!({"instance": "i-1", "region": "r"}), "i-1", 20),
        (&["git", "--repo", "me/lab"], json!({"repo": "me/lab", "branch": "main"}), "me/lab@main", 180),
        (
            &["git", "--repo", "me/lab", "--branch", "a/b", "--stall", "240"],
            json!({"repo": "me/lab", "branch": "a/b"}),
            "me/lab@a/b",
            240,
        ),
        (&["kaggle", "--kernel", "me/k"], json!({"kernel": "me/k", "cli": cli}), "me/k", 20),
        (
            &["kaggle", "--kernel", "me/k", "--output", "out", "--kaggle", "../bin/kaggle"],
            json!({"kernel": "me/k", "cli": sandbox.path("work/../bin/kaggle"), "output": out}),
            "me/k",
            20,
        ),
    ] {
        let before = System.now();
        let job = json_of(sandbox.command(&["add", "--name", "n", "--json"]).args(args));
        assert!((before..=System.now()).contains(&job["created"].as_i64().unwrap()), "{args:?}: {job}");
        assert_eq!((&job["spec"], &job["source"]), (&spec, &json!(source)), "{args:?}");
        assert_eq!(job["stallMinutes"], stall, "{args:?}");
        assert_eq!((&job["kind"], &job["name"], &job["state"]), (&json!(args[0]), &json!("n"), &json!("unknown")));
        // Only Kaggle, which reports no progress, starts with a sign of life.
        let activity = if args[0] == "kaggle" { &job["created"] } else { &json!(0) };
        assert_eq!(&job["activity"], activity, "{args:?}");
        // What was printed is what was saved.
        let jobs = json_of(&mut sandbox.command(&["list", "--json"]));
        assert_eq!(jobs.as_array().unwrap().last(), Some(&job));
    }
}

#[test]
fn a_bad_command_line_says_what_is_wrong_and_changes_nothing() {
    let sandbox = Sandbox::new();
    let ssh = ["add", "ssh", "--host", "box", "--log", "x"];
    let with = |more: &[&'static str]| [&ssh[..], more].concat();
    for (args, message) in [
        (vec!["add"], "add takes ssh, ec2, git or kaggle"),
        (vec!["add", "slurm", "--name", "n"], "add takes ssh, ec2, git or kaggle"),
        (vec!["add", "ssh", "--name", "n", "--host", "box"], "add ssh needs --host and --log"),
        (vec!["add", "ssh", "--name", "n", "--log", "x"], "add ssh needs --host and --log"),
        (vec!["add", "ssh", "--name", "n", "--log", "x", "--host", ""], "add ssh needs --host and --log"),
        (with(&["--name", "n", "--pid", "abc"]), "--pid takes a number from 1"),
        // As from --pid "$(pgrep train)" when nothing matched.
        (with(&["--name", "n", "--pid", ""]), "--pid takes a number from 1"),
        // The check would skip such a pid, so nobody would hear it had ended.
        (with(&["--name", "n", "--pid", "0"]), "--pid takes a number from 1"),
        (with(&["--name", "n", "--pid", "-42"]), "--pid takes a number from 1"),
        (with(&[]), "--name is required"),
        (with(&["--name", ""]), "--name is required"),
        (with(&["--name", "n", "--stall", "0"]), "--stall takes a number of minutes"),
        (with(&["--name"]), "--name needs a value"),
        (with(&["--nme", "n"]), "unknown option --nme"),
        (vec!["add", "ec2", "--name", "n"], "add ec2 needs --instance"),
        // As from --region "$REGION" when it is not set. Any other region or
        // branch would be a guess, and an empty one fails every check.
        (vec!["add", "ec2", "--name", "n", "--instance", "i-1", "--region", ""], "--region needs a value"),
        (vec!["add", "git", "--name", "n", "--repo", "me/lab", "--branch", ""], "--branch needs a value"),
        (vec!["add", "git", "--name", "n"], "add git needs --repo OWNER/REPO"),
        (
            vec!["add", "kaggle", "--name", "n", "--kernel", "k"],
            "add kaggle needs --kernel OWNER/SLUG, as in kaggle.com/code/OWNER/SLUG",
        ),
        (vec!["remove"], "which job? deadbeat remove ID"),
        (vec!["run"], "nothing to run; put the command after --"),
        (vec!["run", "touch", "started"], "nothing to run; put the command after --"),
        (vec!["run", "--"], "nothing to run; put the command after --"),
        (vec!["run", "--stall", "0", "--", "touch", "started"], "--stall takes a number of minutes"),
        (vec!["lst"], "unknown command lst; see deadbeat help"),
        (vec!["skill"], "unknown command skill; see deadbeat help"),
    ] {
        // Errors are text on stderr, with --json too.
        for json in [&[][..], &["--json"]] {
            let args = [json, &args[..]].concat();
            let (code, out, err) = finish(&mut sandbox.command(&args));
            assert_eq!((code, out.as_str(), err), (Some(1), "", format!("deadbeat: {message}\n")), "{args:?}");
        }
    }
    assert!(!sandbox.path("state").exists());
    assert!(!sandbox.path("work/started").exists());
}

#[test]
fn a_word_no_command_takes_is_refused() {
    let sandbox = Sandbox::new();
    let add = |name: &str| {
        let job = json_of(&mut sandbox.command(&["add", "ec2", "--name", name, "--instance", "i-1", "--json"]));
        job["id"].as_str().unwrap().to_string()
    };
    let [a, b] = ["a", "b"].map(add);
    let before = std::fs::read_to_string(sandbox.path("state/jobs.json")).unwrap();
    for (args, word) in [
        // Only the first would be removed.
        (&["remove", &a, &b][..], b.as_str()),
        // Would answer for every job, not the one asked about.
        (&["check", &a], &a),
        (&["list", &a], &a),
        // A name without its quotes.
        (&["run", "--name", "my", "job", "--", "touch", "started"], "job"),
        (&["add", "ec2", "--name", "my", "job", "--instance", "i-1"], "job"),
        // A missing value: --stall is taken for the name.
        (&["run", "--name", "--stall", "5", "--", "touch", "started"], "5"),
        (&["add", "ssh", "--name", "n", "--host", "box", "--log", "--pid", "42"], "42"),
        (&["list", "-j"], "-j"),
        // Would install somewhere else.
        (&["skill", "install", "here"], "here"),
    ] {
        let expected = (Some(1), String::new(), format!("deadbeat: unexpected word {word}; see deadbeat help\n"));
        assert_eq!(finish(&mut sandbox.command(args)), expected, "{args:?}");
    }
    assert_eq!(std::fs::read_to_string(sandbox.path("state/jobs.json")).unwrap(), before);
    assert!(!sandbox.path("work/started").exists());
    assert!(!sandbox.path("home/.agents").exists());
}

#[test]
fn help_goes_to_stdout_when_asked_for_and_to_stderr_when_not() {
    let sandbox = Sandbox::new();
    let (code, usage, err) = finish(&mut sandbox.command(&["help"]));
    assert_eq!((code, err.as_str()), (Some(0), ""));
    for command in ["run", "add ssh", "add ec2", "add git", "add kaggle", "list", "check", "remove", "skill install"] {
        assert!(usage.contains(&format!("\n  deadbeat {command} ")), "{command}");
    }
    // Asking for help runs nothing.
    for args in [&["-h"][..], &["--help"], &["remove", "-h"], &["run", "--help", "--", "touch", "started"]] {
        assert_eq!(finish(&mut sandbox.command(args)), (Some(0), usage.clone(), String::new()), "{args:?}");
    }
    assert!(!sandbox.path("state").exists());
    assert_eq!(finish(&mut sandbox.command(&[])), (Some(1), String::new(), usage));
}

#[test]
fn the_kaggle_cli_is_the_one_on_the_path_else_in_the_virtualenv() {
    let sandbox = Sandbox::new();
    // Not /usr/bin: this machine may have a kaggle of its own.
    let path = format!("{}:{}", sandbox.path("odd").display(), sandbox.path("bin").display());
    let add = || {
        let mut add = sandbox.command(&["add", "kaggle", "--name", "k", "--kernel", "me/k", "--json"]);
        add.env("PATH", &path);
        add
    };
    std::fs::create_dir_all(sandbox.path("work/.venv/bin")).unwrap();
    sandbox.script("work/.venv/bin/kaggle", "");
    // A directory of that name is no CLI.
    std::fs::create_dir_all(sandbox.path("odd/kaggle")).unwrap();
    assert_eq!(json_of(&mut add())["spec"]["cli"], sandbox.path("bin/kaggle").to_str().unwrap());
    std::fs::remove_file(sandbox.path("bin/kaggle")).unwrap();
    let venv = sandbox.path("work/.venv/bin/kaggle");
    assert_eq!(json_of(&mut add())["spec"]["cli"], venv.to_str().unwrap());
    assert_eq!(json_of(add().env_remove("PATH"))["spec"]["cli"], venv.to_str().unwrap());
    std::fs::remove_file(venv).unwrap();
    let (code, _, err) = finish(&mut add());
    assert_eq!((code, err.as_str()), (Some(1), "deadbeat: cannot find the kaggle CLI; pass --kaggle PATH\n"));
}

#[test]
fn list_shows_each_job_and_touches_nothing() {
    let sandbox = Sandbox::new();
    let list = |args: &[&str]| finish(&mut sandbox.command(args));
    let empty = "No jobs. Add one with deadbeat run or deadbeat add.\n";
    assert_eq!(list(&["list"]), (Some(0), empty.into(), String::new()));
    assert_eq!(list(&["list", "--json"]), (Some(0), "[]\n".into(), String::new()));
    assert!(!sandbox.path("state").exists());

    std::fs::create_dir(sandbox.path("state")).unwrap();
    let saved = r#"{"jobs": [
        {"id": "aaaaaa", "name": "loop", "kind": "git", "spec": {"repo": "me/lab", "branch": "b"}, "state": "stalled",
         "detail": "Tune it"},
        {"id": "bbbbbb", "name": "box", "kind": "ec2", "spec": {"instance": "i-1"}}]}"#;
    std::fs::write(sandbox.path("state/jobs.json"), saved).unwrap();
    let text = "aaaaaa  stalled loop  (me/lab@b)\n        Tune it\nbbbbbb  unknown box  (i-1)\n";
    assert_eq!(list(&["list"]), (Some(0), text.into(), String::new()));
    assert_eq!(std::fs::read_to_string(sandbox.path("state/jobs.json")).unwrap(), saved);
}

#[test]
fn check_prints_what_it_found_and_notifies() {
    let sandbox = Sandbox::new();
    sandbox.script("bin/notify-send", "echo \"$*\" >> \"$0.calls\"; echo noise");
    sandbox.script("bin/ssh", "echo 'box: Permission denied' >&2; exit 255");
    sandbox.script("bin/aws", "echo '{\"state\": \"stopped\"}'");
    let add = |args: &[&str]| {
        let job = json_of(sandbox.command(&["add", "--json"]).args(args));
        job["id"].as_str().unwrap().to_string()
    };
    let export = add(&["ssh", "--name", "export", "--host", "box", "--log", "x"]);
    let machine = add(&["ec2", "--name", "machine", "--instance", "i-1"]);

    let (code, text, err) = finish(&mut sandbox.command(&["check"]));
    assert_eq!(code, Some(0), "{err}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], format!("{export}  unknown export  (box:x)"));
    assert!(lines[1].contains("Permission denied"), "{text}");
    assert_eq!(lines[2], format!("{machine}  ended   machine  (i-1)"));
    assert_eq!(finish(&mut sandbox.command(&["list"])).1, text);
    // A job whose check failed is not news; the one that ended is, once.
    let calls = || std::fs::read_to_string(sandbox.path("bin/notify-send.calls")).unwrap();
    assert_eq!(calls().lines().count(), 1);
    assert!(calls().contains("machine has ended"), "{}", calls());
    assert!(err.contains("notified \"machine has ended\""), "{err}");

    // Nothing but JSON on stdout.
    let jobs = json_of(&mut sandbox.command(&["check", "--json"]));
    assert_eq!((&jobs[0]["state"], &jobs[1]["state"]), (&Value::from("unknown"), &Value::from("ended")));
    assert_eq!(json_of(&mut sandbox.command(&["list", "--json"])), jobs);
    assert_eq!(calls().lines().count(), 1);
}

#[test]
fn a_removed_job_keeps_running() {
    let sandbox = Sandbox::new();
    // It also stops once a failed test has removed its directory.
    let script = "until [ -e go ] || [ ! -d \"$PWD\" ]; do sleep 0.02; done; echo finished";
    let job = json_of(&mut sandbox.command(&["run", "--json", "--", "sh", "-c", script]));
    assert_eq!((&job["name"], &job["stallMinutes"]), (&Value::from("sh"), &Value::from(20)));
    let kept = json_of(&mut sandbox.command(&["add", "ec2", "--name", "e", "--instance", "i-1", "--json"]));
    let id = job["id"].as_str().unwrap();
    // As from remove "$ID" when it is not set: only a whole ID is a match.
    for part in ["", &id[..5]] {
        let expected = (Some(1), String::new(), format!("deadbeat: no job {part}\n"));
        assert_eq!(finish(&mut sandbox.command(&["remove", part])), expected);
    }
    let removed = finish(&mut sandbox.command(&["remove", id]));
    assert_eq!(removed, (Some(0), format!("Stopped watching {id}\n"), String::new()));
    assert_eq!(json_of(&mut sandbox.command(&["list", "--json"])), Value::Array(vec![kept]));
    std::fs::write(sandbox.path("work/go"), "").unwrap();
    assert_eq!(wait_for(job["spec"]["exit"].as_str().unwrap()), "0\n");
    assert_eq!(wait_for(job["spec"]["log"].as_str().unwrap()), "finished\n");
}

#[test]
fn a_job_killed_as_soon_as_run_answers_is_stopped() {
    let sandbox = Sandbox::new();
    // A shell that dawdles between its first command, the trap, and the rest.
    let paused = sandbox.path("paused");
    sandbox.script(
        "bin/sh",
        &format!(
            "script=$(printf '%s' \"$2\" | sed 's|;|; echo > \"{}\"; sleep 0.5;|')\n\
             shift 2\n\
             exec /bin/sh -c \"$script\" \"$@\"",
            paused.display()
        ),
    );
    let job = json_of(&mut sandbox.command(&["run", "--json", "--", "sleep", "5"]));
    wait_for(&paused);
    signal_pid(&job, libc::SIGTERM);
    assert_eq!(wait_for(job["spec"]["exit"].as_str().unwrap()), "143\n");
}

#[test]
fn a_command_never_reads_what_is_typed_to_deadbeat() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("typed"), "for someone else\n").unwrap();
    let typed = std::fs::File::open(sandbox.path("typed")).unwrap();
    let job = json_of(sandbox.command(&["run", "--json", "--", "cat"]).stdin(typed));
    assert_eq!(wait_for(job["spec"]["exit"].as_str().unwrap()), "0\n");
    assert_eq!(std::fs::read_to_string(job["spec"]["log"].as_str().unwrap()).unwrap(), "");
}

#[test]
fn a_command_that_lives_through_sigquit_still_leaves_an_exit_code() {
    // As a JVM does: it prints its threads and carries on. No sleep here,
    // because SIGQUIT would end that, with a core dump.
    // A script that runs the tests with & ignores SIGQUIT in them, and a shell
    // cannot trap a signal it was started ignoring.
    // SAFETY: the default action runs no code of ours.
    unsafe { libc::signal(libc::SIGQUIT, libc::SIG_DFL) };
    let sandbox = Sandbox::new();
    let script = "trap 'echo threads' QUIT; echo ready; until [ -e go ] || [ ! -d \"$PWD\" ]; do :; done";
    let job = json_of(&mut sandbox.command(&["run", "--json", "--", "sh", "-c", script]));
    let [log, exit] = ["log", "exit"].map(|key| job["spec"][key].as_str().unwrap());
    assert_eq!(wait_for(log), "ready\n");
    signal_pid(&job, libc::SIGQUIT);
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(log).unwrap() == "ready\n" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::write(sandbox.path("work/go"), "").unwrap();
    assert_eq!(wait_for(exit), "0\n");
    assert_eq!(std::fs::read_to_string(log).unwrap(), "ready\nthreads\n");
}

#[test]
fn add_and_skill_install_say_what_they_did() {
    let sandbox = Sandbox::new();
    let (code, text, err) = finish(&mut sandbox.command(&["add", "ec2", "--name", "my box", "--instance", "i-1"]));
    assert_eq!((code, err.as_str()), (Some(0), ""));
    let job = &json_of(&mut sandbox.command(&["list", "--json"]))[0];
    assert_eq!(text, format!("Watching my box as {}\n", job["id"].as_str().unwrap()));
    let installed = format!("Installed {}\n", sandbox.path("home/.agents/skills/deadbeat/SKILL.md").display());
    assert_eq!(finish(&mut sandbox.command(&["skill", "install"])), (Some(0), installed, String::new()));
}

#[test]
fn a_check_that_cannot_be_saved_fails() {
    let sandbox = Sandbox::new();
    // The jobs file is damaged after it is read and before it is saved.
    let jobs = sandbox.path("state/jobs.json");
    sandbox.script("bin/ssh", &format!("echo '{{' > '{}'", jobs.display()));
    json_of(&mut sandbox.command(&["add", "ssh", "--name", "n", "--host", "box", "--log", "x", "--json"]));
    let (code, out, err) = finish(&mut sandbox.command(&["check"]));
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.contains("is damaged"), "{err}");
}

#[test]
fn a_command_keeps_the_umask_it_was_started_with() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    for (umask, mode) in [("022", 0o644), ("002", 0o664), ("077", 0o600)] {
        let made = dir.path().join(umask);
        let output = Command::new("sh")
            .args(["-c", r#"umask "$1"; shift; exec "$@""#, "sh", umask, env!("CARGO_BIN_EXE_deadbeat")])
            .args(["run", "--json", "--", "touch"])
            .arg(&made)
            .env("DEADBEAT_STATE_DIR", dir.path().join("state"))
            .output()
            .unwrap();
        let job: Value = serde_json::from_slice(&output.stdout).unwrap();
        let exit = job["spec"]["exit"].as_str().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(exit).is_ok_and(|code| code == "0\n") {
            assert!(Instant::now() < deadline, "no exit code");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_of(&made), mode, "umask {umask}");
        // Deadbeat's own files stay private whatever the umask.
        for file in [exit, job["spec"]["log"].as_str().unwrap()] {
            assert_eq!(mode_of(Path::new(file)), 0o600, "umask {umask}: {file}");
        }
    }
}

#[test]
fn run_says_where_to_look() {
    let sandbox = Sandbox::new();
    let (code, text, err) = finish(&mut sandbox.command(&["run", "--name", "greet", "--stall", "3", "--", "true"]));
    assert_eq!((code, err.as_str()), (Some(0), ""));
    let job = &json_of(&mut sandbox.command(&["list", "--json"]))[0];
    let field = |value: &Value| value.as_str().map_or(value.to_string(), String::from);
    let [id, pid, log] = [&job["id"], &job["spec"]["pid"], &job["spec"]["log"]].map(field);
    assert_eq!(text, format!("Started greet as {id} (pid {pid})\nLog: {log}\n"));
    assert_eq!(job["stallMinutes"], 3);
    wait_for(job["spec"]["exit"].as_str().unwrap());
}

#[test]
fn the_environment_chooses_the_state_directory() {
    // An empty variable counts as unset. Each case keeps its own directory
    // apart, so a job in the wrong place is seen.
    for (own, xdg, expected) in [
        (Some("own"), Some("xdg"), "own"),
        (Some(""), Some("xdg"), "xdg/deadbeat"),
        (None, Some("xdg"), "xdg/deadbeat"),
        (None, Some(""), "home/.local/state/deadbeat"),
        (Some(""), None, "home/.local/state/deadbeat"),
    ] {
        let sandbox = Sandbox::new();
        let mut add = sandbox.command(&["add", "ec2", "--name", "e", "--instance", "i-1"]);
        for (key, value) in [("DEADBEAT_STATE_DIR", own), ("XDG_STATE_HOME", xdg)] {
            match value {
                None => add.env_remove(key),
                Some("") => add.env(key, ""),
                Some(name) => add.env(key, sandbox.path(name)),
            };
        }
        let (code, _, err) = finish(&mut add);
        assert_eq!(code, Some(0), "{err}");
        let holders: Vec<_> = ["own", "xdg", "xdg/deadbeat", "home/.local/state/deadbeat", "work"]
            .into_iter()
            .filter(|dir| sandbox.path(dir).join("jobs.json").exists())
            .collect();
        assert_eq!(holders, [expected], "{own:?} {xdg:?}");
    }
}

/// What list finds with this HOME in a directory laid out like a home, whose
/// jobs it should not take for its own. Only list: with no home the state
/// directory is under /, no place for a test to write.
fn jobs_seen_from_a_directory_like_a_home(home: Option<&str>) -> Value {
    let sandbox = Sandbox::new();
    let planted = sandbox.path("work/.local/state/deadbeat");
    std::fs::create_dir_all(&planted).unwrap();
    std::fs::write(planted.join("jobs.json"), r#"{"jobs": [{"id": "planted"}]}"#).unwrap();
    let mut list = sandbox.command(&["list", "--json"]);
    list.env_remove("DEADBEAT_STATE_DIR").env_remove("HOME");
    json_of(list.envs(home.map(|home| ("HOME", home))))
}

#[test]
fn without_a_home_the_working_directory_is_not_used() {
    assert_eq!(jobs_seen_from_a_directory_like_a_home(None), Value::Array(vec![]));
}

#[test]
fn errors_nobody_can_read_never_panic() {
    let sandbox = Sandbox::new();
    for (args, code) in [(&["lst"][..], 1), (&[], 1), (&["remove", "ffffff"], 1)] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        assert_eq!(finish(sandbox.command(args).stderr(writer)).0, Some(code), "{args:?}");
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        assert_eq!(finish(sandbox.command(args).stderr(full)).0, Some(code), "{args:?}");
    }
}

#[test]
fn every_notification_goes_out_though_nobody_reads_what_check_says() {
    // As in deadbeat check 2>&1 | head -1. Each is claimed before the first is
    // sent, so one that is not sent now never is.
    let sandbox = Sandbox::new();
    sandbox.script("bin/notify-send", "echo \"$*\" >> \"$0.calls\"");
    sandbox.script("bin/aws", "echo '{\"state\": \"stopped\"}'");
    for name in ["one", "two"] {
        json_of(&mut sandbox.command(&["add", "ec2", "--name", name, "--instance", "i-1", "--json"]));
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let (code, _, _) = finish(sandbox.command(&["check"]).stderr(writer));
    let calls = std::fs::read_to_string(sandbox.path("bin/notify-send.calls")).unwrap();
    assert!(calls.contains("one has ended") && calls.contains("two has ended"), "{calls}");
    assert_eq!(code, Some(0));
}

#[test]
fn a_parent_that_ignores_its_children_changes_nothing() {
    use std::os::unix::process::CommandExt;
    // An ignored SIGCHLD is inherited, and then the kernel reaps every child
    // itself: nobody can learn how the probe or notify-send ended.
    let sandbox = Sandbox::new();
    sandbox.script("bin/notify-send", "echo \"$*\" >> \"$0.calls\"");
    sandbox.script("bin/aws", "echo '{\"state\": \"stopped\"}'");
    json_of(&mut sandbox.command(&["add", "ec2", "--name", "box", "--instance", "i-1", "--json"]));
    for _ in 0..2 {
        let mut check = sandbox.command(&["check", "--json"]);
        // SAFETY: signal is async-signal-safe, which is all pre_exec requires.
        unsafe {
            check.pre_exec(|| {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                Ok(())
            });
        }
        let (code, out, err) = finish(&mut check);
        assert_eq!(code, Some(0), "{err}");
        let job = &serde_json::from_str::<Value>(&out).unwrap()[0];
        assert_eq!((&job["state"], &job["unsent"]), (&Value::from("ended"), &Value::from("")), "{job} {err}");
    }
    let calls = std::fs::read_to_string(sandbox.path("bin/notify-send.calls")).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
}

#[test]
fn no_message_carries_an_escape_sequence() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = Sandbox::new();
    let odd = "a\x1b]0;title\x07b\u{202e}\x1b[2J";
    let host = format!("{odd}host");
    let safe = |text: &str| !text.chars().any(|c| (c.is_control() && c != '\n') || c == '\u{202e}');
    for args in [
        &["run", "--name", odd, "--", "true"][..],
        &["add", "ssh", "--name", odd, "--host", &host, "--log", "x"],
        &["add", "kaggle", "--name", "k", "--kernel", "me/k", "--kaggle", odd],
        &["remove", odd],
        &["list", odd],
        &["--"],
        &[odd],
        &[&format!("--{odd}")],
        // Its job has ended, so the check announces it, and then cannot.
        &["check"],
        &["list"],
    ] {
        if args == ["check"] {
            let jobs = json_of(&mut sandbox.command(&["list", "--json"]));
            wait_for(jobs[0]["spec"]["exit"].as_str().unwrap());
        }
        let (_, out, err) = finish(&mut sandbox.command(args));
        assert!(safe(&out) && safe(&err), "{args:?}: {out:?} {err:?}");
        assert!(args == ["--"] || out.contains("ab") || err.contains("ab"), "{args:?}: {out:?} {err:?}");
    }
    let (_, _, err) = finish(sandbox.command(&[]).arg(std::ffi::OsStr::from_bytes(b"\x1b[2J\xe9")));
    assert!(safe(&err), "{err:?}");
}

#[test]
fn a_failure_message_with_a_nul_is_still_announced() {
    // No argument can hold a NUL, so notify-send would never start.
    let sandbox = Sandbox::new();
    sandbox.script("bin/notify-send", "echo \"$*\" >> \"$0.calls\"");
    sandbox.script(
        "bin/kaggle",
        r#"printf 'me/k has status "KernelWorkerStatus.ERROR"\nFailure message: "Bad\0 byte \033[31mhere"\n'"#,
    );
    json_of(&mut sandbox.command(&["add", "kaggle", "--name", "k", "--kernel", "me/k", "--json"]));
    let (_, _, err) = finish(&mut sandbox.command(&["check"]));
    let calls = std::fs::read_to_string(sandbox.path("bin/notify-send.calls")).unwrap_or_default();
    assert!(calls.ends_with("k failed Bad byte here\n"), "{calls:?} {err}");
}

#[test]
fn an_option_the_command_does_not_take_is_refused() {
    let sandbox = Sandbox::new();
    let ssh = ["add", "ssh", "--name", "n", "--host", "box", "--log", "x"];
    for (args, option, command) in [
        // Meant for add ssh: this would run it here.
        (&["run", "--host", "box", "--", "touch", "started"][..], "--host", "run"),
        // Would list every job, not the one asked about.
        (&["list", "--name", "x"], "--name", "list"),
        (&["check", "--name", "x"], "--name", "check"),
        (&["remove", "ffffff", "--name", "x"], "--name", "remove"),
        (&["skill", "install", "--output", "here"], "--output", "skill install"),
        (&[&ssh[..], &["--branch", "b"]].concat(), "--branch", "add ssh"),
        (&["add", "git", "--name", "n", "--repo", "me/lab", "--region", "r"], "--region", "add git"),
        // These two never stall.
        (&["add", "ec2", "--name", "n", "--instance", "i-1", "--stall", "5"], "--stall", "add ec2"),
        (&["add", "kaggle", "--name", "n", "--kernel", "me/k", "--stall", "5"], "--stall", "add kaggle"),
        // Said before what is missing, which the option may be a slip for.
        (&["add", "ec2", "--name", "n", "--host", "box"], "--host", "add ec2"),
    ] {
        let message = format!("deadbeat: {option} does not apply to {command}; see deadbeat help\n");
        assert_eq!(finish(&mut sandbox.command(args)), (Some(1), String::new(), message), "{args:?}");
    }
    for args in [&["list", "--", "touch", "started"][..], &[&ssh[..], &["--", "touch", "started"]].concat()] {
        let message = "deadbeat: only run takes a command after --\n".to_string();
        assert_eq!(finish(&mut sandbox.command(args)), (Some(1), String::new(), message), "{args:?}");
    }
    assert!(!sandbox.path("state").exists());
    assert!(!sandbox.path("home/.agents").exists());
    assert!(!sandbox.path("work/started").exists());
}

#[test]
fn help_and_version_answer_whatever_else_is_asked() {
    // Nothing is at stake, and deadbeat help run is a fair question.
    let sandbox = Sandbox::new();
    let help = finish(&mut sandbox.command(&["help"]));
    for args in [&["help", "run"][..], &["help", "--name", "x"], &["list", "--name", "x", "--help"]] {
        assert_eq!(finish(&mut sandbox.command(args)), help, "{args:?}");
    }
    let version = finish(&mut sandbox.command(&["version"]));
    for args in [&["version", "x"][..], &["list", "--name", "x", "--version"]] {
        assert_eq!(finish(&mut sandbox.command(args)), version, "{args:?}");
    }
}

#[test]
fn a_kaggle_on_the_path_that_cannot_run_is_passed_over() {
    // As a shell does; each check would fail with Permission denied.
    let sandbox = Sandbox::new();
    std::fs::create_dir(sandbox.path("notes")).unwrap();
    std::fs::write(sandbox.path("notes/kaggle"), "a list of kernels").unwrap();
    let mut add = sandbox.command(&["add", "kaggle", "--name", "k", "--kernel", "me/k", "--json"]);
    add.env("PATH", format!("{}:{}", sandbox.path("notes").display(), sandbox.path("bin").display()));
    assert_eq!(json_of(&mut add)["spec"]["cli"], sandbox.path("bin/kaggle").to_str().unwrap());
}
