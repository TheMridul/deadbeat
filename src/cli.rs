//! The command line: parsing it, and what each command does.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde_json::{Map, Value, json};

use crate::clock::{Clock, System};
use crate::store::{self, Job, Store};
use crate::{check, probe};

const USAGE: &str = "\
deadbeat watches long jobs and tells you when they stall, finish or fail.

  deadbeat run --name N [--stall MIN] -- COMMAND...
                                        start COMMAND in the background and watch it
  deadbeat add ssh --name N --host H --log PATH [--pid PID] [--stall MIN]
                                        watch a log (and process) on an ssh host
  deadbeat add ec2 --name N --instance ID [--region R]
                                        watch an EC2 instance until it stops
  deadbeat add git --name N --repo OWNER/REPO [--branch B] [--stall MIN]
                                        watch a branch that a loop pushes to
  deadbeat add kaggle --name N --kernel OWNER/SLUG [--output DIR] [--kaggle PATH]
                                        watch a Kaggle kernel run, and fetch its
                                        output into DIR when it ends
  deadbeat list                         the jobs as last checked
  deadbeat check                        check every job now and notify
  deadbeat remove ID                    stop watching a job (it keeps running)
  deadbeat skill install                install the agent skill

Every command takes --json. A job is stalled when its log, or the branch,
has been quiet longer than --stall minutes (20, or 180 for git).
";

const SKILL: &str = include_str!("../skill/SKILL.md");

const VALUED: [&str; 12] = [
    "--name", "--stall", "--host", "--log", "--pid", "--instance", "--region", "--repo", "--branch", "--kernel",
    "--output", "--kaggle",
];

#[derive(Default)]
struct Options {
    positional: Vec<String>,
    values: HashMap<String, String>,
    /// everything after --
    command: Vec<String>,
    json: bool,
    help: bool,
}

impl Options {
    fn value(&self, key: &str) -> &str {
        self.values.get(key).map(String::as_str).unwrap_or("")
    }

    fn stall(&self) -> Result<Option<i64>, String> {
        match self.values.get("stall") {
            None => Ok(None),
            Some(text) => match text.parse::<i64>() {
                Ok(minutes) if minutes >= 1 => Ok(Some(minutes)),
                _ => Err("--stall takes a number of minutes".into()),
            },
        }
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            o.command = args[i + 1..].to_vec();
            break;
        } else if arg == "--json" {
            o.json = true;
        } else if arg == "--help" || arg == "-h" {
            o.help = true;
        } else if arg == "--version" {
            o.positional.insert(0, "version".into());
        } else if VALUED.contains(&arg) {
            let value = args.get(i + 1).ok_or(format!("{arg} needs a value"))?;
            o.values.insert(arg[2..].to_string(), value.clone());
            i += 1;
        } else if arg.starts_with("--") {
            return Err(format!("unknown option {arg}"));
        } else {
            o.positional.push(arg.to_string());
        }
        i += 1;
    }
    Ok(o)
}

/// Prints to stdout. A reader that stopped early, as head does, is no error.
fn say(text: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(format!("cannot write the output: {e}")),
        _ => Ok(()),
    }
}

fn print_json(value: &Value) -> Result<(), String> {
    say(&format!("{value}\n"))
}

fn job_json(job: &Job) -> Value {
    let mut value = serde_json::to_value(job).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.insert("source".into(), json!(job.source()));
    }
    value
}

fn print_jobs(jobs: &[Job], as_json: bool) -> Result<(), String> {
    if as_json {
        return print_json(&Value::Array(jobs.iter().map(job_json).collect()));
    }
    if jobs.is_empty() {
        return say("No jobs. Add one with deadbeat run or deadbeat add.\n");
    }
    let mut text = String::new();
    for job in jobs {
        text += &format!("{}  {:<8}{}  ({})\n", job.id, job.state, job.name, job.source());
        if !job.detail.is_empty() {
            text += &format!("        {}\n", job.detail);
        }
    }
    say(&text)
}

fn spec(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn add(o: &Options) -> Result<(), String> {
    let mut job = Job { kind: o.positional.get(1).cloned().unwrap_or_default(), ..Job::default() };
    match job.kind.as_str() {
        "ssh" => {
            if o.value("host").is_empty() || o.value("log").is_empty() {
                return Err("add ssh needs --host and --log".into());
            }
            job.spec = spec(json!({"host": o.value("host"), "log": o.value("log")}));
            if let Some(pid) = o.values.get("pid") {
                let pid: i64 = pid.parse().map_err(|_| "--pid takes a number")?;
                job.spec.insert("pid".into(), json!(pid));
            }
        }
        "ec2" => {
            if o.value("instance").is_empty() {
                return Err("add ec2 needs --instance".into());
            }
            job.spec = spec(json!({"instance": o.value("instance")}));
            if let Some(region) = o.values.get("region") {
                job.spec.insert("region".into(), json!(region));
            }
        }
        "git" => {
            if !owner_and_name(o.value("repo")) {
                return Err("add git needs --repo OWNER/REPO".into());
            }
            let branch = o.values.get("branch").map(String::as_str).unwrap_or("main");
            job.spec = spec(json!({"repo": o.value("repo"), "branch": branch}));
            job.stall_minutes = 180;
        }
        "kaggle" => {
            let kernel = o.value("kernel");
            if !owner_and_name(kernel) {
                return Err("add kaggle needs --kernel OWNER/SLUG, as in kaggle.com/code/OWNER/SLUG".into());
            }
            let cli = kaggle_cli(o.values.get("kaggle").map(String::as_str))?;
            job.spec = spec(json!({"kernel": kernel, "cli": cli}));
            if let Some(output) = o.values.get("output") {
                job.spec.insert("output".into(), json!(utf8(&absolute(output)?)?));
            }
        }
        _ => return Err("add takes ssh, ec2, git or kaggle".into()),
    }
    job.name = o.value("name").to_string();
    if job.name.is_empty() {
        return Err("--name is required".into());
    }
    if let Some(minutes) = o.stall()? {
        job.stall_minutes = minutes;
    }
    job.id = store::new_id();
    job.created = System.now();
    if job.kind == "kaggle" {
        // Kaggle reports no progress, so activity is when watching began.
        job.activity = job.created;
    }
    Store::open().update(|jobs| jobs.push(job.clone()))?;
    if o.json {
        print_json(&job_json(&job))
    } else {
        say(&format!("Watching {} as {}\n", job.name, job.id))
    }
}

/// Whether `text` is OWNER/NAME, as GitHub and Kaggle write them.
fn owner_and_name(text: &str) -> bool {
    let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    text.split_once('/').is_some_and(|(owner, name)| word(owner) && word(name))
}

fn absolute(path: impl AsRef<Path>) -> Result<PathBuf, String> {
    let path = path.as_ref();
    std::path::absolute(path).map_err(|e| format!("bad path {}: {e}", path.display()))
}

/// A path as jobs.json can hold it.
fn utf8(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_string).ok_or(format!("{} is not UTF-8", path.display()))
}

/// The kaggle CLI to check with, as an absolute path, because the timer's
/// PATH rarely has the virtualenv that holds it: --kaggle if given, else
/// kaggle on PATH, else ./.venv/bin/kaggle.
fn kaggle_cli(given: Option<&str>) -> Result<String, String> {
    let found = match given {
        Some(path) => Some(absolute(path)?),
        None => std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join("kaggle"))
            .chain(std::path::absolute(".venv/bin/kaggle").ok())
            .find(|path| path.is_file()),
    };
    match found {
        // A relative PATH entry such as . gives a relative path, which the
        // timer would resolve against its own directory.
        Some(path) if path.is_file() => utf8(&absolute(path)?),
        Some(path) => Err(format!("no kaggle CLI at {}", path.display())),
        None => Err("cannot find the kaggle CLI; pass --kaggle PATH".into()),
    }
}

/// Quotes only the words that need it, so the command reads naturally.
fn display_command(command: &[String]) -> String {
    let plain = |word: &str| {
        !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "_./:=@%+,-".contains(c))
    };
    command
        .iter()
        .map(|word| if plain(word) { word.clone() } else { probe::shell_quote(word) })
        .collect::<Vec<_>>()
        .join(" ")
}

fn run(o: &Options) -> Result<(), String> {
    let first = o.command.first().ok_or("nothing to run; put the command after --")?;
    let name = o.values.get("name").filter(|name| !name.is_empty()).unwrap_or(first);
    let cwd = std::env::current_dir().map_err(|e| format!("no working directory: {e}"))?;
    let job = start(&Store::open(), name, &o.command, &cwd, o.stall()?.unwrap_or(20), &System)?;
    if o.json {
        print_json(&job_json(&job))
    } else {
        say(&format!("Started {} as {} (pid {})\nLog: {}\n", job.name, job.id, job.number("pid"), job.text("log")))
    }
}

/// Starts `command` in `cwd` in the background and adds it as a local job.
pub fn start(
    store: &Store,
    name: &str,
    command: &[String],
    cwd: &Path,
    stall: i64,
    clock: &impl Clock,
) -> Result<Job, String> {
    // Also creates the directories.
    let id = store.update(|jobs| unused_id(jobs, &store.log_dir(), store::new_id))?;
    // Absolute, because the shell that writes them runs in `cwd`.
    let logs = absolute(store.log_dir())?;
    let log = logs.join(format!("{id}.log"));
    let exit = logs.join(format!("{id}.exit"));
    // Everything that can fail is settled before the command starts, so a
    // failure never leaves it running unwatched.
    let (cwd_text, log_text, exit_text) = (utf8(cwd)?, utf8(&log)?, utf8(&exit)?);

    // A small shell owns the command so its exit code lands in a file, which
    // is how a later `deadbeat check` tells done from failed. Its own session
    // keeps it alive when the terminal or agent that started it goes away.
    let mut shell = Command::new("sh");
    shell
        // The subshell keeps a builtin such as exit or exec from ending this
        // shell before it writes the exit code. No variables: assigning one
        // that the environment already has would change it for the command.
        .args(["-c", r#"(shift 2; "$@") >"$1" 2>&1 </dev/null; echo $? >"$2""#, "deadbeat-run"])
        .arg(&log)
        .arg(&exit)
        .args(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, which is all pre_exec requires.
    unsafe {
        shell.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = shell.spawn().map_err(|e| format!("could not start sh: {e}"))?;
    let pid = child.id() as i64;

    let started = clock.now();
    let job = Job {
        id,
        name: name.to_string(),
        kind: "local".into(),
        spec: spec(json!({
            "command": display_command(command),
            "cwd": cwd_text,
            "pid": pid,
            "ticks": probe::start_ticks(pid),
            "log": log_text,
            "exit": exit_text,
        })),
        created: started,
        stall_minutes: stall,
        state: "running".into(),
        activity: started,
        suspend_seen: clock.asleep(),
        ..Job::default()
    };
    if let Err(message) = store.update(|jobs| jobs.push(job.clone())) {
        // Unwatched, nobody would hear about it; stop it rather than leave it.
        // SAFETY: kill has no memory effects; -pid is the job's own session.
        unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
        return Err(message);
    }
    Ok(job)
}

/// An id no job has, and whose log and exit files do not exist: a removed
/// job's exit file left in place would otherwise be read as the new job's.
fn unused_id(jobs: &[Job], logs: &Path, mut next: impl FnMut() -> String) -> String {
    loop {
        let id = next();
        let taken = jobs.iter().any(|job| job.id == id)
            || logs.join(format!("{id}.log")).exists()
            || logs.join(format!("{id}.exit")).exists();
        if !taken {
            return id;
        }
    }
}

fn check(o: &Options) -> Result<(), String> {
    let store = Store::open();
    let results = check::probe_all(store.read()?, &System);
    check::record(&store, &results, &System)?;
    print_jobs(&store.load(), o.json)
}

fn remove(o: &Options) -> Result<(), String> {
    let id = o.positional.get(1).ok_or("which job? deadbeat remove ID")?;
    let found = Store::open().update(|jobs| {
        let before = jobs.len();
        jobs.retain(|job| &job.id != id);
        jobs.len() < before
    })?;
    if !found {
        return Err(format!("no job {id}"));
    }
    if o.json {
        print_json(&json!({"removed": id}))
    } else {
        say(&format!("Stopped watching {id}\n"))
    }
}

fn install_skill(o: &Options) -> Result<(), String> {
    let root = std::env::var_os("DEADBEAT_SKILL_DIR")
        .filter(|dir| !dir.is_empty())
        .map(Into::into)
        .unwrap_or_else(|| store::home().join(".agents/skills"));
    let dir = root.join("deadbeat");
    let path = dir.join("SKILL.md");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    fs::write(&path, SKILL).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    if o.json {
        print_json(&json!({"installed": path.to_string_lossy()}))
    } else {
        say(&format!("Installed {}\n", path.display()))
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let o = parse(args)?;
    if o.help {
        return say(USAGE);
    }
    match o.positional.first().map(String::as_str) {
        None => {
            eprint!("{USAGE}");
            Err(String::new())
        }
        Some("help") => say(USAGE),
        Some("version") => {
            let version = env!("CARGO_PKG_VERSION");
            if o.json {
                print_json(&json!({"version": version}))
            } else {
                say(&format!("deadbeat {version}\n"))
            }
        }
        Some("run") => run(&o),
        Some("add") => add(&o),
        Some("list") => print_jobs(&Store::open().read()?, o.json),
        Some("check") => check(&o),
        Some("remove") => remove(&o),
        Some("skill") if o.positional.get(1).map(String::as_str) == Some("install") => install_skill(&o),
        Some(other) => Err(format!("unknown command {other}; see deadbeat help")),
    }
}

/// Runs one command line, without the program's name.
pub fn main(args: &[String]) -> ExitCode {
    match dispatch(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("deadbeat: {message}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_split_at_the_double_dash() {
        let o = parse(&strings(&["run", "--name", "x", "--json", "--", "echo", "--name"])).unwrap();
        assert_eq!(o.positional, ["run"]);
        assert_eq!(o.value("name"), "x");
        assert!(o.json);
        assert_eq!(o.command, ["echo", "--name"]);
        assert!(parse(&strings(&["--bogus"])).is_err());
        assert!(parse(&strings(&["add", "--name"])).is_err());
    }

    #[test]
    fn help_after_the_double_dash_belongs_to_the_command() {
        let o = parse(&strings(&["run", "--json", "--", "ls", "-h", "--help"])).unwrap();
        assert!(!o.help);
        assert_eq!(o.command, ["ls", "-h", "--help"]);
        assert!(parse(&strings(&["run", "-h"])).unwrap().help);
        assert_eq!(parse(&strings(&["--version"])).unwrap().positional, ["version"]);
    }

    #[test]
    fn commands_are_quoted_only_where_needed() {
        assert_eq!(display_command(&strings(&["python3", "train.py", "--lr", "a b"])), "python3 train.py --lr 'a b'");
    }

    #[test]
    fn a_new_id_skips_ones_in_use_or_with_leftover_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bbbbbb.exit"), "0\n").unwrap();
        let jobs = [Job { id: "aaaaaa".into(), ..Job::default() }];
        let mut candidates = ["aaaaaa", "bbbbbb", "cccccc"].into_iter().map(String::from);
        assert_eq!(unused_id(&jobs, dir.path(), || candidates.next().unwrap()), "cccccc");
    }
}
