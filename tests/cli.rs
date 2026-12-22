//! Drives the real binary against a scratch state directory.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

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
    let (ok, _, err) = deadbeat(dir.path(), &["--version"]);
    assert!(ok, "{err}");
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
    for repo in ["https://github.com/me/lab", "git@github.com:me/lab.git", "me/", "/lab", "me/lab/tree", "/"] {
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
#[ignore = "bug: src/main.rs reads its arguments with std::env::args, which panics"]
fn an_argument_that_is_not_utf8_fails_with_a_message() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = Sandbox::new();
    let mut run = sandbox.command(&["run", "--name", "x", "--", "touch"]);
    let (code, _, err) = finish(run.arg(std::ffi::OsStr::from_bytes(b"caf\xe9")));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.starts_with("deadbeat: ") && err.contains("not UTF-8"), "{err}");
}

#[test]
#[ignore = "bug: home() in src/store.rs takes an empty HOME as the working directory"]
fn an_empty_home_is_not_the_working_directory() {
    let sandbox = Sandbox::new();
    // Jobs in the working directory that nothing should find. Only list: the
    // right answer, /, is no place for a test to write.
    let planted = sandbox.path("work/.local/state/deadbeat");
    std::fs::create_dir_all(&planted).unwrap();
    std::fs::write(planted.join("jobs.json"), r#"{"jobs": [{"id": "planted"}]}"#).unwrap();
    let jobs = json_of(sandbox.command(&["list", "--json"]).env_remove("DEADBEAT_STATE_DIR").env("HOME", ""));
    assert!(!jobs.to_string().contains("planted"), "{jobs}");
}
