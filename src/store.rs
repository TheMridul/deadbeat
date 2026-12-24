//! The watched jobs and the one JSON file they live in.
//!
//! The timer's `deadbeat check`, agents' `deadbeat add` and the bar plugin all
//! touch jobs.json, so every change goes through `Store::update`, which holds
//! an flock across the read and an atomic save.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One watched job. `kind` is "local", "ssh", "ec2", "git" or "kaggle", and `spec` holds
/// what the probe for that kind needs. The fields after `stall_minutes` are the
/// result of the latest check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub spec: Map<String, Value>,
    pub created: i64,
    pub stall_minutes: i64,
    /// running, stalled, done, failed, ended or unknown
    pub state: String,
    /// the latest log line, commit, instance state or error
    pub detail: String,
    /// last sign of life, in epoch seconds
    pub activity: i64,
    pub checked: i64,
    /// local jobs: seconds the machine has been suspended since `activity`,
    /// which do not count towards a stall
    pub suspended: i64,
    /// local jobs: the machine's total suspended time at the last check, or
    /// -1 before the first
    pub suspend_seen: i64,
    /// the state a notification last went out for
    pub notified: String,
    /// the state whose notification has yet to be shown, set when the change
    /// is saved and cleared once notify-send has shown it. Each check tries it
    /// while the job stays in that state.
    pub unsent: String,
    /// when the checks that fail now began to, or 0 if the last one worked
    pub unknown_since: i64,
    /// how many have failed since
    pub unknown_checks: i64,
    /// whether a notification went out for that
    pub unknown_notified: bool,
    /// kaggle jobs: the output has yet to be fetched, set when the kernel ends
    /// and cleared when the job that fetches it is saved
    pub download_pending: bool,
    /// kaggle jobs: the job that fetches the output, saved before its command
    /// may start. A check that dies before saving that job leaves it here,
    /// and the next one adopts it if it started, or starts it again if not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_claim: Option<Box<Job>>,
}

impl Default for Job {
    fn default() -> Self {
        Job {
            id: String::new(),
            name: String::new(),
            kind: String::new(),
            spec: Map::new(),
            created: 0,
            stall_minutes: 20,
            state: "unknown".into(),
            detail: String::new(),
            activity: 0,
            checked: 0,
            suspended: 0,
            suspend_seen: -1,
            notified: String::new(),
            unsent: String::new(),
            unknown_since: 0,
            unknown_checks: 0,
            unknown_notified: false,
            download_pending: false,
            download_claim: None,
        }
    }
}

impl Job {
    pub fn text(&self, key: &str) -> &str {
        self.spec.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn number(&self, key: &str) -> i64 {
        self.spec.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    /// What the job watches, in one short line: a command, host:log, an
    /// instance, a branch or a kernel.
    pub fn source(&self) -> String {
        match self.kind.as_str() {
            "local" => self.text("command").to_string(),
            "ssh" => format!("{}:{}", self.text("host"), self.text("log")),
            "ec2" => self.text("instance").to_string(),
            "git" => format!("{}@{}", self.text("repo"), self.text("branch")),
            "kaggle" => self.text("kernel").to_string(),
            other => other.to_string(),
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct File_ {
    #[serde(default)]
    jobs: Vec<Job>,
}

pub struct Store {
    dir: PathBuf,
    /// how long to wait for another deadbeat to let go of the lock
    patience: Duration,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Store { dir: dir.into(), patience: Duration::from_secs(10) }
    }

    /// `$DEADBEAT_STATE_DIR`, else `$XDG_STATE_HOME/deadbeat`, else
    /// `~/.local/state/deadbeat`.
    pub fn open() -> Self {
        if let Some(dir) = std::env::var_os("DEADBEAT_STATE_DIR").filter(|d| !d.is_empty()) {
            return Store::new(dir);
        }
        let state = std::env::var_os("XDG_STATE_HOME")
            .filter(|d| !d.is_empty())
            .map_or_else(|| home().join(".local/state"), PathBuf::from);
        Store::new(state.join("deadbeat"))
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("jobs.json")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }

    /// The jobs as last saved. A missing or unreadable file is no jobs.
    pub fn load(&self) -> Vec<Job> {
        self.read().unwrap_or_default()
    }

    /// The jobs as last saved, or why they cannot be read. A missing file is
    /// no jobs; a file that will not parse is an error, so nothing saves an
    /// empty list over it.
    pub fn read(&self) -> Result<Vec<Job>, String> {
        let path = self.path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        serde_json::from_slice::<File_>(&bytes)
            .map(|file| file.jobs)
            .map_err(|e| format!("{} is damaged ({e}); fix or move it, then try again", path.display()))
    }

    /// Runs `change` on the stored jobs under the lock and saves the result.
    pub fn update<T>(&self, change: impl FnOnce(&mut Vec<Job>) -> T) -> Result<T, String> {
        // Private to the user: commands, logs and exit codes can hold secrets.
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.log_dir())
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        fs::set_permissions(self.log_dir(), Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot protect {}: {e}", self.log_dir().display()))?;
        fs::set_permissions(&self.dir, Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot protect {}: {e}", self.dir.display()))?;
        let _lock = self.lock("jobs.lock")?;
        let mut jobs = self.read()?;
        let result = change(&mut jobs);
        self.save(&jobs)?;
        Ok(result)
    }

    /// Keeps other checks from starting downloads until the file is dropped.
    /// Not the lock `update` takes, so it can be held across one; take it
    /// first, never inside an update.
    pub fn lock_downloads(&self) -> Result<File, String> {
        self.lock("downloads.lock")
    }

    /// Keeps other checks from sending notifications, in the same way.
    pub fn lock_notifications(&self) -> Result<File, String> {
        self.lock("notifications.lock")
    }

    /// Which damage to jobs.json the user has been told of.
    pub fn damage_path(&self) -> PathBuf {
        self.dir.join("damage-notified")
    }

    /// Holds a lock file in the state directory, which must exist.
    fn lock(&self, name: &str) -> Result<File, String> {
        let path = self.dir.join(name);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot protect {}: {e}", path.display()))?;
        acquire(&lock, &path, self.patience)?;
        Ok(lock)
    }

    fn save(&self, jobs: &[Job]) -> Result<(), String> {
        // Written beside the target and renamed over it, so a crash mid-write
        // never leaves a half-written jobs.json.
        let path = self.path();
        let tmp = self.dir.join(format!(".jobs.json.{}", std::process::id()));
        let mut text = serde_json::to_string_pretty(&File_ { jobs: jobs.to_vec() })
            .map_err(|e| e.to_string())?;
        text.push('\n');
        // Private from the start, not made so after: once the rename is done the
        // jobs are saved, and nothing may fail any more. A new file always,
        // because one that a crash left behind keeps the mode it had.
        let _ = fs::remove_file(&tmp);
        let saved = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))
            .and_then(|()| fs::rename(&tmp, &path).map_err(|e| format!("cannot save {}: {e}", path.display())));
        if saved.is_err() {
            // On a full disk every check would leave another one behind.
            let _ = fs::remove_file(&tmp);
        }
        saved
    }
}

/// An flock is dropped by the kernel when its holder dies, so unlike a lock
/// file it can never go stale.
fn acquire(lock: &File, path: &Path, patience: Duration) -> Result<(), String> {
    let deadline = Instant::now() + patience;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(format!("another deadbeat is holding {}", path.display()));
            }
            Err(TryLockError::Error(e)) => return Err(format!("cannot lock {}: {e}", path.display())),
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").filter(|home| !home.is_empty()).map_or_else(|| "/".into(), PathBuf::from)
}

/// Six hex digits, enough to tell a handful of jobs apart and short to type.
pub fn new_id() -> String {
    let random = RandomState::new().build_hasher().finish();
    format!("{:06x}", 0x10_0000 + random % 0xEF_FFFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    #[test]
    fn round_trips_and_makes_the_log_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let job = Job {
            id: "abc123".into(),
            name: "train".into(),
            kind: "ssh".into(),
            spec: json!({"host": "box", "log": "~/run.log"}).as_object().unwrap().clone(),
            ..Job::default()
        };
        store.update(|jobs| jobs.push(job.clone())).unwrap();
        let loaded = store.load();
        assert_eq!(loaded, vec![job]);
        assert_eq!(loaded[0].source(), "box:~/run.log");
        assert!(store.log_dir().is_dir());
    }

    #[test]
    fn reads_the_files_the_qt_version_wrote() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("jobs.json"),
            r#"{"jobs": [{"id": "a", "name": "n", "kind": "git", "spec": {"repo": "o/r", "branch": "b"},
                "created": 1, "stallMinutes": 180, "state": "running", "detail": "",
                "activity": 2, "checked": 3, "notified": ""}]}"#,
        )
        .unwrap();
        let jobs = Store::new(dir.path()).load();
        assert_eq!(jobs[0].stall_minutes, 180);
        assert_eq!(jobs[0].source(), "o/r@b");
    }

    #[test]
    fn a_damaged_file_is_never_saved_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        // One job with a field of the wrong type makes the whole file unparseable.
        let damaged = r#"{"jobs": [{"id": "a", "name": "keep", "kind": "git", "created": 1.5}]}"#;
        fs::write(store.path(), damaged).unwrap();
        let err = store.update(|jobs| jobs.push(Job { id: "b".into(), ..Job::default() })).unwrap_err();
        assert!(err.contains("is damaged"), "{err}");
        assert_eq!(fs::read_to_string(store.path()).unwrap(), damaged);
        assert_eq!(store.load(), Vec::<Job>::new());
    }

    #[test]
    fn the_state_directory_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("deadbeat"));
        store.update(|_| ()).unwrap();
        let mode = fs::metadata(dir.path().join("deadbeat")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn state_files_and_lock_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.update(|jobs| jobs.push(Job::default())).unwrap();
        for path in [store.path(), store.dir.join("jobs.lock")] {
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn ids_are_six_hex_digits() {
        let id = new_id();
        assert_eq!(id.len(), 6);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    fn job(kind: &str, spec: &Value) -> Job {
        Job { kind: kind.into(), spec: spec.as_object().unwrap().clone(), ..Job::default() }
    }

    fn mode(path: impl AsRef<Path>) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn each_kind_says_what_it_watches() {
        let spec = json!({
            "command": "make all", "host": "box", "log": "/tmp/x.log", "instance": "i-0abc",
            "repo": "o/r", "branch": "main", "kernel": "me/train",
        });
        let source = |kind: &str| job(kind, &spec).source();
        assert_eq!(source("local"), "make all");
        assert_eq!(source("ssh"), "box:/tmp/x.log");
        assert_eq!(source("ec2"), "i-0abc");
        assert_eq!(source("git"), "o/r@main");
        assert_eq!(source("kaggle"), "me/train");
        // A kind from a newer version is still listed.
        assert_eq!(source("slurm"), "slurm");
        // A spec edited by hand may lack its fields.
        assert_eq!(job("ssh", &json!({})).source(), ":");
        assert_eq!(job("local", &json!({})).source(), "");
    }

    #[test]
    fn a_missing_or_wrongly_typed_field_is_empty_or_zero() {
        let job = job(
            "ssh",
            &json!({
                "host": "box", "pid": 42, "low": i64::MIN,
                "text_pid": "42", "half": 1.5, "huge": u64::MAX, "none": null,
            }),
        );
        assert_eq!((job.text("host"), job.number("pid"), job.number("low")), ("box", 42, i64::MIN));
        assert_eq!((job.text("pid"), job.text("none"), job.text("missing")), ("", "", ""));
        // A pid that is not a whole number in range must not turn into another
        // process's.
        for key in ["text_pid", "half", "huge", "none", "missing"] {
            assert_eq!(job.number(key), 0, "{key}");
        }
    }

    #[test]
    fn a_short_entry_gets_defaults_and_unknown_fields_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        fs::write(store.path(), r#"{"version": 9, "jobs": [{"id": "a", "colour": "red"}]}"#).unwrap();
        assert_eq!(store.read().unwrap(), [Job { id: "a".into(), ..Job::default() }]);
        let job = &store.load()[0];
        // The defaults a check relies on: never suspended yet, nothing announced.
        assert_eq!((job.stall_minutes, job.suspend_seen, job.state.as_str()), (20, -1, "unknown"));
        fs::write(store.path(), "{}").unwrap();
        assert_eq!(store.read().unwrap(), []);
    }

    #[test]
    fn a_missing_file_is_no_jobs_but_an_unreadable_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("never-made"));
        assert_eq!(store.read(), Ok(Vec::new()));
        // Reading makes nothing.
        assert!(!dir.path().join("never-made").exists());

        // A directory in its place cannot be read, even by root.
        let store = Store::new(dir.path());
        fs::create_dir(store.path()).unwrap();
        let err = store.read().unwrap_err();
        assert!(err.starts_with("cannot read ") && err.contains("jobs.json"), "{err}");
        assert_eq!(store.load(), []);
        let mut called = false;
        assert_eq!(store.update(|_| called = true), Err(err));
        assert!(!called);
    }

    #[test]
    fn update_hands_back_what_the_change_returns() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.update(|jobs| jobs.push(Job { id: "a".into(), ..Job::default() })).unwrap();
        assert_eq!(store.update(|jobs| jobs.pop().map(|job| job.id)), Ok(Some("a".into())));
        assert_eq!(store.update(|jobs| jobs.len()), Ok(0));
    }

    #[test]
    fn a_directory_that_was_open_to_others_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
        let store = Store::new(dir.path());
        store.update(|_| ()).unwrap();
        assert_eq!((mode(dir.path()), mode(store.log_dir())), (0o700, 0o700));
    }

    #[test]
    fn a_save_leaves_only_its_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.update(|jobs| jobs.push(Job::default())).unwrap();
        store.update(Vec::clear).unwrap();
        assert_eq!(names(dir.path()), ["jobs.json", "jobs.lock", "logs"]);
    }

    #[test]
    fn a_save_that_fails_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        // A directory in the way stands in for a full disk: the save fails
        // after its temporary file exists. Each check is a new process with a
        // new file name, so leftovers would pile up until the disk has room.
        let err = store.update(|_| fs::create_dir(store.path()).unwrap()).unwrap_err();
        assert!(err.starts_with("cannot save "), "{err}");
        assert_eq!(names(dir.path()), ["jobs.json", "jobs.lock", "logs"]);
    }

    #[test]
    fn a_save_that_happened_is_never_reported_as_failed() {
        // `deadbeat run` stops the job it has just started when it cannot be
        // saved, so an error after the rename would cost a saved job its life.
        // Someone clearing the state directory by hand is what comes between.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let done = AtomicBool::new(false);
        let failures: Vec<String> = thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !done.load(Relaxed) {
                        let _ = fs::remove_file(store.path());
                    }
                });
            }
            let failures = (0..5000).filter_map(|_| store.update(|_| ()).err()).collect();
            done.store(true, Relaxed);
            failures
        });
        assert_eq!(failures, [""; 0]);
    }

    #[test]
    fn what_a_crash_left_behind_is_neither_read_nor_in_the_way() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.update(|jobs| jobs.push(Job { id: "a".into(), ..Job::default() })).unwrap();
        // One from another process, and one from a process that had this pid,
        // which is longer than the next save and open to others.
        let (other, own) = (".jobs.json.1", format!(".jobs.json.{}", std::process::id()));
        fs::write(dir.path().join(other), r#"{"jobs": [{"id": "ha"#).unwrap();
        fs::write(dir.path().join(&own), "x".repeat(100_000)).unwrap();
        fs::set_permissions(dir.path().join(&own), Permissions::from_mode(0o644)).unwrap();

        assert_eq!(store.update(|jobs| jobs.len()), Ok(1));
        assert_eq!(store.read().unwrap(), [Job { id: "a".into(), ..Job::default() }]);
        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(names(dir.path()), [other, "jobs.json", "jobs.lock", "logs"]);
    }

    #[test]
    fn a_linked_jobs_file_is_read_and_then_becomes_a_file_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"));
        let elsewhere = dir.path().join("dotfiles.json");
        let before = r#"{"jobs": [{"id": "a"}]}"#;
        fs::write(&elsewhere, before).unwrap();
        fs::create_dir(dir.path().join("state")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, store.path()).unwrap();

        // No job is lost, and commands do not end up in what may be a public
        // repository. To keep the jobs elsewhere, link the directory.
        store.update(|jobs| jobs.push(Job { id: "b".into(), ..Job::default() })).unwrap();
        assert_eq!(store.read().unwrap().iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(fs::symlink_metadata(store.path()).unwrap().is_file());
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), before);
    }

    #[test]
    fn a_linked_state_directory_stays_linked() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("disk");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.path().join("state")).unwrap();
        Store::new(dir.path().join("state")).update(|jobs| jobs.push(Job::default())).unwrap();
        assert_eq!(names(&elsewhere), ["jobs.json", "jobs.lock", "logs"]);
        assert_eq!(mode(&elsewhere), 0o700);
    }

    #[test]
    fn a_save_keeps_what_a_newer_version_put_in_a_spec() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        fs::write(store.path(), r#"{"jobs": [{"id": "a", "kind": "slurm", "spec": {"queue": ["gpu", 2]}}]}"#).unwrap();
        store.update(|_| ()).unwrap();
        let jobs = store.read().unwrap();
        assert_eq!((jobs[0].kind.as_str(), &jobs[0].spec["queue"]), ("slurm", &json!(["gpu", 2])));
    }

    #[test]
    fn one_field_of_the_wrong_type_is_an_error_that_says_where() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        for field in [r#""name": null"#, r#""spec": []"#, r#""spec": null"#, r#""activity": "5""#, r#""id": 7"#] {
            let text = format!("{{\"jobs\": [{{\"id\": \"ok\"}},\n{{{field}}}]}}");
            fs::write(store.path(), &text).unwrap();
            // Skipping the job would drop it at the next save.
            let err = store.update(Vec::clear).unwrap_err();
            assert!(err.contains("is damaged") && err.contains("at line 2"), "{field}: {err}");
            assert_eq!(fs::read_to_string(store.path()).unwrap(), text);
        }
    }

    /// Checks that an update is refused, before its change is even tried, with
    /// a message that starts with `why` and names `path`.
    fn assert_refused(store: &Store, why: &str, path: &Path) {
        let mut tried = false;
        let err = store.update(|_| tried = true).unwrap_err();
        assert!(err.starts_with(&format!("{why} {}", path.display())), "{err}");
        assert!(!tried);
    }

    #[test]
    fn a_state_directory_that_cannot_be_made_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // A file where a directory has to be, which stops even root.
        fs::write(dir.path().join("file"), "mine").unwrap();
        let state = dir.path().join("file/deadbeat");
        assert_refused(&Store::new(&state), "cannot create", &state);
        assert_eq!(fs::read_to_string(dir.path().join("file")).unwrap(), "mine");
    }

    #[test]
    fn a_lock_that_cannot_be_opened_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        fs::create_dir(dir.path().join("jobs.lock")).unwrap();
        assert_refused(&store, "cannot open", &dir.path().join("jobs.lock"));
        assert_eq!(names(dir.path()), ["jobs.lock", "logs"]);
    }

    #[test]
    fn a_lock_another_process_keeps_is_an_error_until_that_process_dies() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path());
        store.update(|jobs| jobs.push(Job { id: "a".into(), ..Job::default() })).unwrap();
        let lock_path = dir.path().join("jobs.lock");
        let lock = File::open(&lock_path).unwrap();
        lock.lock().unwrap();
        let patience = std::mem::replace(&mut store.patience, Duration::from_millis(100));
        assert_eq!(patience, Duration::from_secs(10));

        // The lock goes with the open file, which only this child has now.
        let mut holder = std::process::Command::new("sleep").arg("60").stdin(lock).spawn().unwrap();
        let (cleared, read) = (store.update(Vec::clear), store.read());
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert_eq!(cleared, Err(format!("another deadbeat is holding {}", lock_path.display())));
        // Reading needs no lock, so the jobs could still be listed.
        assert_eq!(read.unwrap().len(), 1);

        store.patience = patience;
        assert_eq!(store.update(|jobs| jobs.len()), Ok(1));
    }

    #[test]
    fn a_temporary_file_that_cannot_be_written_leaves_the_jobs_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.update(|jobs| jobs.push(Job { id: "a".into(), ..Job::default() })).unwrap();
        let tmp = dir.path().join(format!(".jobs.json.{}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let err = store.update(Vec::clear).unwrap_err();
        assert!(err.starts_with(&format!("cannot write {}: ", tmp.display())), "{err}");
        assert_eq!(store.read().unwrap(), [Job { id: "a".into(), ..Job::default() }]);
    }

    #[test]
    fn updates_from_many_threads_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (threads, each) = (6, 8);
        thread::scope(|scope| {
            for t in 0..threads {
                // A store each, as separate deadbeat processes have.
                let store = Store::new(dir.path());
                scope.spawn(move || {
                    for n in 0..each {
                        store.update(|jobs| jobs.push(Job { id: format!("{t}-{n}"), ..Job::default() })).unwrap();
                    }
                });
            }
        });
        let mut ids: Vec<String> = Store::new(dir.path()).read().unwrap().into_iter().map(|job| job.id).collect();
        ids.sort();
        let expected: Vec<String> = (0..threads).flat_map(|t| (0..each).map(move |n| format!("{t}-{n}"))).collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn an_update_waits_for_whoever_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.update(|_| ()).unwrap();
        let held = File::open(dir.path().join("jobs.lock")).unwrap();
        held.lock().unwrap();
        thread::scope(|scope| {
            let waiting = scope.spawn(|| store.update(|jobs| jobs.push(Job::default())));
            thread::sleep(Duration::from_millis(200));
            // Still waiting, and readers are not held up meanwhile.
            assert!(!waiting.is_finished());
            assert_eq!(store.read(), Ok(Vec::new()));
            drop(held);
            assert_eq!(waiting.join().unwrap(), Ok(()));
        });
        assert_eq!(store.load().len(), 1);
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn cases(cases: u32) -> ProptestConfig {
            ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() }
        }

        /// What a spec holds: text and whole numbers, or whatever a hand edit
        /// nests in it.
        fn value() -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                any::<String>().prop_map(Value::from),
                any::<i64>().prop_map(Value::from),
                any::<bool>().prop_map(Value::from),
                Just(Value::Null),
            ];
            leaf.prop_recursive(2, 8, 3, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..3).prop_map(Value::from),
                    prop::collection::btree_map(any::<String>(), inner, 0..3)
                        .prop_map(|map| Value::Object(map.into_iter().collect())),
                ]
            })
        }

        fn any_job() -> impl Strategy<Value = Job> {
            (
                any::<[String; 7]>(),
                any::<[i64; 8]>(),
                any::<[bool; 2]>(),
                prop::collection::btree_map(any::<String>(), value(), 0..5),
            )
                .prop_map(|(texts, numbers, flags, spec)| {
                    let [id, name, kind, state, detail, notified, unsent] = texts;
                    let [
                        created, stall_minutes, activity, checked, suspended, suspend_seen, unknown_since, unknown_checks,
                    ] = numbers;
                    let [unknown_notified, download_pending] = flags;
                    let spec = spec.into_iter().collect();
                    Job {
                        id, name, kind, spec, created, stall_minutes, state, detail, activity, checked, suspended,
                        suspend_seen, notified, unsent, unknown_since, unknown_checks, unknown_notified, download_pending,
                        download_claim: None,
                    }
                })
        }

        /// Bytes for jobs.json: noise, JSON pieces in any order, or a good
        /// file cut short, as a full disk or a bad edit leaves it.
        fn contents() -> impl Strategy<Value = Vec<u8>> {
            let pieces =
                ["{", "}", "[", "]", ":", ",", r#""jobs""#, r#""id""#, r#""a""#, "null", "1.5", r#""\ud800""#, " "];
            let good = r#"{"jobs": [{"id": "a", "spec": {"pid": 1}, "created": 5}]}"#.as_bytes();
            prop_oneof![
                prop::collection::vec(any::<u8>(), 0..60),
                prop::collection::vec(prop::sample::select(pieces.to_vec()), 0..12)
                    .prop_map(|pieces| pieces.concat().into_bytes()),
                (0..=good.len()).prop_map(move |end| good[..end].to_vec()),
                (0..good.len(), any::<u8>()).prop_map(move |(at, byte)| {
                    let mut bytes = good.to_vec();
                    bytes[at] = byte;
                    bytes
                }),
            ]
        }

        proptest! {
            #![proptest_config(cases(128))]

            #[test]
            fn any_jobs_survive_a_save(jobs in prop::collection::vec(any_job(), 0..4)) {
                let dir = tempfile::tempdir().unwrap();
                let store = Store::new(dir.path());
                store.update(|stored| stored.clone_from(&jobs)).unwrap();
                prop_assert_eq!(store.read(), Ok(jobs));
            }

            #[test]
            fn a_file_that_does_not_parse_is_kept_as_it_is(bytes in contents()) {
                let dir = tempfile::tempdir().unwrap();
                let store = Store::new(dir.path());
                fs::write(store.path(), &bytes).unwrap();
                let read = store.read();
                let updated = store.update(|jobs| {
                    jobs.push(Job::default());
                    jobs.len()
                });
                match read {
                    Ok(jobs) => {
                        // Only valid JSON may be replaced, and its jobs carry over.
                        prop_assert!(serde_json::from_slice::<Value>(&bytes).is_ok());
                        prop_assert_eq!(updated, Ok(jobs.len() + 1));
                        prop_assert_eq!(&store.load()[..jobs.len()], &jobs[..]);
                    }
                    Err(message) => {
                        prop_assert_eq!(store.load(), Vec::<Job>::new());
                        prop_assert_eq!(updated, Err(message));
                        prop_assert_eq!(fs::read(store.path()).unwrap(), bytes);
                    }
                }
            }
        }
    }
}
