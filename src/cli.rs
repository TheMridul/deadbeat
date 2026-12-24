//! The command line: parsing it, and what each command does.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::ops::RangeInclusive;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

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
        self.values.get(key).map_or("", String::as_str)
    }

    /// An option that may be left out, but not be empty.
    fn optional(&self, key: &str) -> Result<Option<&str>, String> {
        match self.values.get(key).map(String::as_str) {
            Some("") => Err(format!("--{key} needs a value")),
            value => Ok(value),
        }
    }

    /// Fails on an option that `command` would ignore, and on a command after
    /// -- for any but run.
    fn takes(&self, command: &str, options: &[&str]) -> Result<(), String> {
        let given = |option: &&str| self.values.contains_key(&option[2..]);
        if let Some(option) = VALUED.into_iter().filter(given).find(|option| !options.contains(option)) {
            return Err(format!("{option} does not apply to {command}; see deadbeat help"));
        }
        if command != "run" && !self.command.is_empty() {
            return Err("only run takes a command after --".into());
        }
        Ok(())
    }

    /// Fails on a word after the first `count`: one the command would ignore
    /// is most often a value without its quotes, or a second ID.
    fn at_most(&self, count: usize) -> Result<(), String> {
        match self.positional.get(count) {
            Some(word) => Err(format!("unexpected word {word}; see deadbeat help")),
            None => Ok(()),
        }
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

/// Prints one line to stderr. Nobody reading it is no reason to stop: a check
/// may still have notifications to send.
pub fn complain(message: &str) {
    let _ = writeln!(io::stderr(), "deadbeat: {}", terminal_text(message));
}

/// Text from a job as it is safe to print: without escape sequences, which can
/// move the cursor or set the title, other control characters, and those that
/// show the text around them in another order. A sequence without its end
/// takes nothing else with it.
pub(crate) fn terminal_text(text: &str) -> String {
    /// Drops the characters in a range from the start of some text.
    fn past(text: &str, range: RangeInclusive<char>) -> &str {
        text.trim_start_matches(|c| range.contains(&c))
    }
    /// Drops one such character, if it is there.
    fn past_one(text: &str, range: RangeInclusive<char>) -> &str {
        text.strip_prefix(|c| range.contains(&c)).unwrap_or(text)
    }

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        // What an escape starts is told by the character after it, or by one
        // control character that stands for the two.
        let escape = match c {
            // One space for a run of these, so a script's lines stay apart.
            '\t' | '\n' | '\r' => {
                rest = rest.trim_start_matches(['\t', '\n', '\r']);
                out.push(' ');
                continue;
            }
            '\x1b' => {
                let next = rest.chars().next().filter(|next| (' '..='~').contains(next));
                rest = &rest[next.map_or(0, char::len_utf8)..];
                next
            }
            '\u{80}'..='\u{9f}' => char::from_u32(u32::from(c) - 0x40),
            _ => None,
        };
        match escape {
            // Colours and cursor moves.
            Some('[') => {
                rest = past(past(rest, '0'..='?'), ' '..='/');
                rest = past_one(rest, '@'..='~');
            }
            // A title, a link or an image, up to a BEL or the next escape.
            // Those are dropped in their turn.
            Some(']' | 'P' | 'X' | '^' | '_') => {
                if let Some(end) = rest.find(['\x07', '\x1b', '\u{9c}']) {
                    rest = &rest[end..];
                }
            }
            // A character set, say.
            Some(' '..='/') => {
                rest = past(rest, ' '..='/');
                rest = past_one(rest, '0'..='~');
            }
            Some(_) => {}
            None => {
                let reorders = matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
                if !c.is_control() && !reorders {
                    out.push(c);
                }
            }
        }
    }
    out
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
    let mut lines = Vec::new();
    for job in jobs {
        lines.push(format!(
            "{}  {:<8}{}  ({})\n",
            terminal_text(&job.id),
            terminal_text(&job.state),
            terminal_text(&job.name),
            terminal_text(&job.source()),
        ));
        if !job.detail.is_empty() {
            lines.push(format!("        {}\n", terminal_text(&job.detail)));
        }
    }
    say(&lines.concat())
}

fn spec(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn add(o: &Options) -> Result<(), String> {
    let mut job = Job { kind: o.positional.get(1).cloned().unwrap_or_default(), ..Job::default() };
    match job.kind.as_str() {
        "ssh" => {
            o.takes("add ssh", &["--name", "--host", "--log", "--pid", "--stall"])?;
            if o.value("host").is_empty() || o.value("log").is_empty() {
                return Err("add ssh needs --host and --log".into());
            }
            job.spec = spec(json!({"host": o.value("host"), "log": o.value("log")}));
            if let Some(pid) = o.values.get("pid") {
                let pid = pid.parse::<i64>().ok().filter(|&pid| pid >= 1).ok_or("--pid takes a number from 1")?;
                job.spec.insert("pid".into(), json!(pid));
            }
        }
        "ec2" => {
            o.takes("add ec2", &["--name", "--instance", "--region"])?;
            if o.value("instance").is_empty() {
                return Err("add ec2 needs --instance".into());
            }
            job.spec = spec(json!({"instance": o.value("instance")}));
            if let Some(region) = o.optional("region")? {
                job.spec.insert("region".into(), json!(region));
            }
        }
        "git" => {
            o.takes("add git", &["--name", "--repo", "--branch", "--stall"])?;
            if !owner_and_name(o.value("repo")) {
                return Err("add git needs --repo OWNER/REPO".into());
            }
            let branch = o.optional("branch")?.unwrap_or("main");
            job.spec = spec(json!({"repo": o.value("repo"), "branch": branch}));
            job.stall_minutes = 180;
        }
        "kaggle" => {
            o.takes("add kaggle", &["--name", "--kernel", "--output", "--kaggle"])?;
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
    o.at_most(2)?;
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
        say(&format!("Watching {} as {}\n", terminal_text(&job.name), job.id))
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
    let runs = |path: &PathBuf| fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let found = match given {
        Some(path) => Some(absolute(path)?),
        None => std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join("kaggle"))
            .chain(std::path::absolute(".venv/bin/kaggle").ok())
            .find(runs),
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
    o.takes("run", &["--name", "--stall"])?;
    let first = o.command.first().ok_or("nothing to run; put the command after --")?;
    o.at_most(1)?;
    let name = o.values.get("name").filter(|name| !name.is_empty()).unwrap_or(first);
    let cwd = std::env::current_dir().map_err(|e| format!("no working directory: {e}"))?;
    let job = start(&Store::open(), name, &o.command, &cwd, o.stall()?.unwrap_or(20), &System)?;
    if o.json {
        print_json(&job_json(&job))
    } else {
        let [name, log] = [&job.name, job.text("log")].map(terminal_text);
        say(&format!("Started {name} as {} (pid {})\nLog: {log}\n", job.id, job.number("pid")))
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
    start_and_save(store, name, command, cwd, stall, clock, None, |jobs, job| {
        jobs.push(job);
        Ok(())
    })
}

/// What `claim` is given: the stored jobs, and the job about to start.
pub(crate) type Claim<'a> = &'a dyn Fn(&mut Vec<Job>, &Job) -> Result<(), String>;

/// As `start`, but `save` adds the job to the stored ones, under the lock. If
/// it refuses, the command is stopped.
///
/// With `claim`, the job is first recorded with it, under the lock, while its
/// command waits to start. If that fails, the command never runs; if this
/// process dies after it, the record says what may be running.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_and_save(
    store: &Store,
    name: &str,
    command: &[String],
    cwd: &Path,
    stall: i64,
    clock: &impl Clock,
    claim: Option<Claim>,
    save: impl FnOnce(&mut Vec<Job>, Job) -> Result<(), String>,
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
    //
    // timeout's pid is the job's, because a shell cannot pass a signal on while
    // it waits for a command: kill PID would end the shell and leave the
    // command running unwatched. timeout signals the whole group, and with a
    // limit of 0 it does nothing else. Running the command with & instead would
    // make some shells ignore SIGINT in it for good.
    let mut shell = Command::new("timeout");
    shell
        .args(["0", "sh"])
        // The subshell keeps a builtin such as exit or exec from ending this
        // shell before it writes the exit code. No variables: assigning one
        // that the environment already has would change it for the command.
        // The trap lets this shell outlive such a signal, to write the code
        // once the command has ended; the command does not inherit it.
        // The log and exit files are private, but the command gets back the
        // umask it was started with, so its own files are as it expects.
        // Nothing runs until this process writes a 1 to the shell's stdin: if
        // it dies first, the pipe closes and the shell leaves without one.
        .args([
            "-c",
            r#"trap : TERM INT HUP QUIT; [ "$(head -c 1)" = 1 ] || exit 0; set -- "$(umask)" "$@"; umask 077
(umask "$1"; shift 3; "$@") >"$2" 2>&1 </dev/null; echo $? >"$3""#,
        ])
        .arg("deadbeat-run")
        .arg(&log)
        .arg(&exit)
        .args(command)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, which is all pre_exec requires.
    unsafe {
        shell.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = shell.spawn().map_err(|e| format!("could not start timeout: {e}"))?;
    let gate = child.stdin.take();
    let pid = i64::from(child.id());
    let job = || {
        let started = clock.now();
        Job {
            id: id.clone(),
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
        }
    };
    let release = || {
        gate.ok_or("no pipe to the shell")?
            .write_all(b"1")
            .map_err(|e| format!("the shell that runs the command is gone: {e}"))?;
        // A signal between the trap and the subshell would be lost, and the
        // command would start all the same. The subshell opens the log once it
        // has dropped the trap, so nobody learns the pid, or stops the job
        // below, before that. It takes milliseconds; the limit is for a log
        // that cannot be opened.
        for _ in 0..1000 {
            if log.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok::<(), String>(())
    };
    let job = match claim {
        None => {
            release()?;
            job()
        }
        Some(claim) => {
            let job = job();
            if let Err(message) = store.update(|jobs| claim(jobs, &job)).and_then(|claimed| claimed) {
                // The pipe closes, and the shell leaves without running anything.
                drop(release);
                let _ = child.wait();
                return Err(message);
            }
            release()?;
            job
        }
    };
    if let Err(message) = store.update(|jobs| save(jobs, job.clone())).and_then(|saved| saved) {
        // Unwatched, nobody would hear about it; stop it rather than leave it.
        // SAFETY: kill has no memory effects; -pid is the job's own session,
        // and nothing else can have that pid before the child is waited for.
        let signal = |signal| unsafe { libc::kill(-(pid as libc::pid_t), signal) };
        signal(libc::SIGTERM);
        // Two seconds to clean up, for a command that does not just stop.
        for _ in 0..200 {
            if !matches!(child.try_wait(), Ok(None)) {
                return Err(message);
            }
            thread::sleep(Duration::from_millis(10));
        }
        signal(libc::SIGKILL);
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

fn list(o: &Options) -> Result<(), String> {
    o.takes("list", &[])?;
    o.at_most(1)?;
    print_jobs(&Store::open().read()?, o.json)
}

fn check(o: &Options) -> Result<(), String> {
    o.takes("check", &[])?;
    o.at_most(1)?;
    let store = Store::open();
    let jobs = store.read().inspect_err(|message| check::report_damage(&store, message))?;
    let results = check::probe_all(jobs, &System);
    check::record(&store, &results, &System)?;
    print_jobs(&store.load(), o.json)
}

fn remove(o: &Options) -> Result<(), String> {
    o.takes("remove", &[])?;
    let id = o.positional.get(1).ok_or("which job? deadbeat remove ID")?;
    o.at_most(2)?;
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
        say(&format!("Stopped watching {}\n", terminal_text(id)))
    }
}

fn install_skill(o: &Options) -> Result<(), String> {
    o.takes("skill install", &[])?;
    o.at_most(2)?;
    let root = std::env::var_os("DEADBEAT_SKILL_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| store::home().join(".agents/skills"), PathBuf::from);
    let dir = root.join("deadbeat");
    let path = dir.join("SKILL.md");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    fs::write(&path, SKILL).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    if o.json {
        print_json(&json!({"installed": path.to_string_lossy()}))
    } else {
        say(&format!("Installed {}\n", terminal_text(&path.to_string_lossy())))
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let o = parse(args)?;
    if o.help {
        return say(USAGE);
    }
    match o.positional.first().map(String::as_str) {
        None => {
            let _ = io::stderr().write_all(USAGE.as_bytes());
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
        Some("list") => list(&o),
        Some("check") => check(&o),
        Some("remove") => remove(&o),
        Some("skill") if o.positional.get(1).map(String::as_str) == Some("install") => install_skill(&o),
        Some(other) => Err(format!("unknown command {other}; see deadbeat help")),
    }
}

/// Runs one command line, without the program's name.
pub fn main(args: &[String]) -> ExitCode {
    // A parent that ignores SIGCHLD passes that on, and then no probe or
    // notify-send could be waited for: every one would count as failed.
    // SAFETY: the default action runs no code of ours.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    match dispatch(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            if !message.is_empty() {
                complain(&message);
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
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

    fn message<T>(result: Result<T, String>) -> String {
        result.err().expect("an error")
    }

    #[test]
    fn every_valued_option_keeps_its_value_as_typed() {
        for option in VALUED {
            // A value may look like an option, or be the double dash, as
            // getopt has it.
            for value in ["x", "", "--json", "-h", "--"] {
                let o = parse(&strings(&["add", option, value, "ssh"])).unwrap();
                assert_eq!(o.values.get(&option[2..]).map(String::as_str), Some(value), "{option}");
                assert_eq!(o.positional, ["add", "ssh"], "{option} {value}");
                assert!(!o.json && !o.help && o.command.is_empty(), "{option} {value}");
            }
            assert_eq!(message(parse(&strings(&["add", option]))), format!("{option} needs a value"));
        }
    }

    #[test]
    fn the_last_of_a_repeated_option_counts() {
        let o = parse(&strings(&["run", "--name", "a", "--stall", "x", "--name", "b", "--stall", "5"])).unwrap();
        assert_eq!((o.value("name"), o.stall()), ("b", Ok(Some(5))));
    }

    #[test]
    fn an_unknown_option_is_named() {
        assert_eq!(message(parse(&strings(&["list", "--jsn"]))), "unknown option --jsn");
        // Values come as the next argument only.
        assert_eq!(message(parse(&strings(&["run", "--name=x", "--", "ls"]))), "unknown option --name=x");
    }

    #[test]
    fn terminal_text_removes_control_characters() {
        assert_eq!(terminal_text("safe\x1b[31mred\x07\tline\nnext"), "safered line next");
    }

    #[test]
    fn terminal_text_keeps_words_apart() {
        for (text, shown) in [
            ("sh -c 'set -e\n\tmake\r\n'", "sh -c 'set -e make '"),
            ("Add\tthe loader", "Add the loader"),
            ("epoch 1\x1b[K\n\x1b[1mepoch 2", "epoch 1 epoch 2"),
        ] {
            assert_eq!(terminal_text(text), shown, "{text:?}");
        }
    }

    #[test]
    fn terminal_text_keeps_what_follows_a_broken_sequence() {
        for (text, shown) in [
            // Cut short, as a detail is after 200 characters.
            ("epoch 3 \x1b[31", "epoch 3 "),
            ("epoch 3 \x1b", "epoch 3 "),
            ("a\x1b[31नमस्ते duniya", "aनमस्ते duniya"),
            ("a\x1b[\x1b[1mbold", "abold"),
            ("a\x1béb", "aéb"),
            // No terminator, so what follows is as likely the text as a title.
            ("\x1b]0;title and the rest", "0;title and the rest"),
            ("\u{9d}0;title and the rest", "0;title and the rest"),
        ] {
            assert_eq!(terminal_text(text), shown, "{text:?}");
        }
    }

    #[test]
    fn terminal_text_drops_whole_sequences() {
        for (text, shown) in [
            ("\x1b[1;38:5:9mred\x1b[0m", "red"),
            ("\x1b[?25l\x1b[2 qon", "on"),
            // tput sgr0 switches the character set first.
            ("a\x1b(B\x1b[mb", "ab"),
            ("a\x1b7b\x1b8", "ab"),
            ("a\x1b]0;title\x07b", "ab"),
            ("a\x1b]8;;http://x\x1b\\b\x1b]8;;\x1b\\", "ab"),
            ("a\x1bPq#0\x1b\\b", "ab"),
            // The same with the one-character introducers and terminator.
            ("a\u{9b}31mb", "ab"),
            ("a\u{9d}0;title\u{9c}b", "ab"),
            ("a\x1b]0;title\u{9c}b", "ab"),
            ("a\u{90}q#0\x1b\\b", "ab"),
        ] {
            assert_eq!(terminal_text(text), shown, "{text:?}");
        }
    }

    #[test]
    fn terminal_text_keeps_every_script_but_no_reordering() {
        // Shown as "(box:x)  done" on a terminal that reorders text.
        assert_eq!(terminal_text("\u{202e}enod\u{202c} \u{2067}x\u{2069}"), "enod x");
        // Joiners and direction marks belong to the text in these.
        for text in ["क्‍ष र्‌क नमस्ते", "שלום\u{200f}! עולם", "سلام دنیا می‌خواهم", "naïve 日本語 👩‍🔬 — ½"] {
            assert_eq!(terminal_text(text), text);
        }
    }

    #[test]
    fn json_and_help_count_on_either_side_of_the_command() {
        for args in [["--json", "list"], ["list", "--json"]] {
            let o = parse(&strings(&args)).unwrap();
            assert!(o.json);
            assert_eq!(o.positional, ["list"]);
        }
        for args in [["-h", "list"], ["list", "--help"]] {
            assert!(parse(&strings(&args)).unwrap().help);
        }
    }

    #[test]
    fn a_double_dash_alone_leaves_no_command() {
        let o = parse(&strings(&["--"])).unwrap();
        assert!(o.positional.is_empty() && o.command.is_empty());
        // Only the first one splits.
        assert_eq!(parse(&strings(&["run", "--", "--", "x", "--"])).unwrap().command, ["--", "x", "--"]);
    }

    #[test]
    fn a_stall_time_is_a_whole_number_of_minutes_from_one() {
        let stall = |text: &str| parse(&strings(&["run", "--stall", text])).unwrap().stall();
        assert_eq!(parse(&[]).unwrap().stall(), Ok(None));
        assert_eq!(stall("1"), Ok(Some(1)));
        assert_eq!(stall("9223372036854775807"), Ok(Some(i64::MAX)));
        for bad in ["0", "-1", "", " 5", "5m", "1.5", "9223372036854775808", "-9223372036854775809"] {
            assert_eq!(stall(bad), Err("--stall takes a number of minutes".into()), "{bad:?}");
        }
    }

    #[test]
    fn a_job_in_json_has_its_stored_fields_and_its_source() {
        let spec = spec(json!({"host": "box", "log": "x"}));
        let job = Job { id: "a".into(), kind: "ssh".into(), spec, ..Job::default() };
        let mut value = job_json(&job);
        assert_eq!(value.as_object_mut().unwrap().remove("source"), Some(json!("box:x")));
        // Nothing else is added, lost or renamed: it reads back as the job.
        assert_eq!(value, serde_json::to_value(&job).unwrap());
    }

    #[test]
    fn a_word_a_shell_would_change_is_quoted() {
        let shown = |word: &str| display_command(&strings(&[word]));
        assert_eq!(shown(""), "''");
        assert_eq!(shown("it's"), r"'it'\''s'");
        assert_eq!(shown("say \"hi\""), "'say \"hi\"'");
        assert_eq!(shown("a\nb"), "'a\nb'");
        assert_eq!(shown("~/x"), "'~/x'");
        assert_eq!(shown("café"), "'café'");
        assert_eq!(shown("--lr=1e-3,50%"), "--lr=1e-3,50%");
        assert_eq!(display_command(&[]), "");
    }

    #[test]
    fn a_leftover_log_or_exit_file_rules_an_id_out() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("aaaaaa.log"), "").unwrap();
        fs::write(dir.path().join("bbbbbb.exit"), "").unwrap();
        fs::write(dir.path().join("cccccc.txt"), "").unwrap();
        let mut candidates = ["aaaaaa", "bbbbbb", "cccccc"].into_iter().map(String::from);
        assert_eq!(unused_id(&[], dir.path(), || candidates.next().unwrap()), "cccccc");
        // No log directory yet, and nothing taken: the first will do.
        assert_eq!(unused_id(&[], &dir.path().join("none"), || "dddddd".into()), "dddddd");
    }

    #[test]
    fn a_relative_path_is_taken_from_the_working_directory() {
        assert_eq!(absolute("/a/b").unwrap(), Path::new("/a/b"));
        assert_eq!(absolute("a/b").unwrap(), std::env::current_dir().unwrap().join("a/b"));
        assert!(message(absolute("")).starts_with("bad path "));
    }

    #[test]
    fn a_kaggle_cli_given_by_path_must_be_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("kaggle");
        let given = cli.to_str().unwrap();
        assert_eq!(message(kaggle_cli(Some(given))), format!("no kaggle CLI at {given}"));
        fs::create_dir(&cli).unwrap();
        assert_eq!(message(kaggle_cli(Some(given))), format!("no kaggle CLI at {given}"));
        fs::remove_dir(&cli).unwrap();
        fs::write(&cli, "").unwrap();
        assert_eq!(kaggle_cli(Some(given)).unwrap(), given);
        assert!(message(kaggle_cli(Some(""))).starts_with("bad path "));
    }

    /// A clock that runs `now` whenever it is read.
    struct Hook<F>(F);

    impl<F: Fn() -> i64> Clock for Hook<F> {
        fn now(&self) -> i64 {
            self.0()
        }

        fn asleep(&self) -> i64 {
            77
        }
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}: not after 10 seconds");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_started_job_is_saved_with_all_a_check_needs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"));
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        // Waits, so that it is still alive to be compared with /proc.
        let script = "until [ -e go ]; do sleep 0.02; done; pwd; echo oops >&2; exit 4";
        let job = start(&store, "wait", &strings(&["sh", "-c", script]), &work, 7, &Hook(|| 5000)).unwrap();
        assert_eq!(store.load(), std::slice::from_ref(&job));
        assert_eq!((job.kind.as_str(), job.state.as_str(), job.stall_minutes), ("local", "running", 7));
        assert_eq!((job.created, job.activity, job.suspend_seen), (5000, 5000, 77));
        assert_eq!(job.text("cwd"), work.to_str().unwrap());
        assert_ne!(job.text("ticks"), "");
        let pid = job.number("pid");
        assert_eq!(job.text("ticks"), probe::start_ticks(pid));
        // Its own session, so that it has no terminal to lose, and no limit on
        // how long it may take.
        // SAFETY: getsid has no memory effects.
        assert_eq!(i64::from(unsafe { libc::getsid(pid as libc::pid_t) }), pid);
        let running = fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap();
        assert!(running.starts_with("timeout\x000\0sh\0"), "{running:?}");
        fs::write(work.join("go"), "").unwrap();
        wait_until("an exit code", || fs::read_to_string(job.text("exit")).is_ok_and(|code| code == "4\n"));
        // Both streams, from the directory asked for.
        assert_eq!(fs::read_to_string(job.text("log")).unwrap(), format!("{}\noops\n", work.display()));
        for path in [job.text("log"), job.text("exit")] {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn starting_a_job_does_not_wait_for_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"));
        // It takes milliseconds. Any of a few tries will do, for a machine
        // that is busy during one of them.
        let quick = (0..5).any(|_| {
            let begun = Instant::now();
            let job = start(&store, "x", &strings(&["sleep", "10"]), dir.path(), 20, &Hook(|| 5000)).unwrap();
            let took = begun.elapsed();
            // SAFETY: kill has no memory effects; -pid is the job's own session.
            unsafe { libc::kill(-(job.number("pid") as libc::pid_t), libc::SIGKILL) };
            took < Duration::from_millis(500)
        });
        assert!(quick);
    }

    #[test]
    fn a_job_that_cannot_be_saved_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"));
        let pid_file = dir.path().join("pid");
        let pid = || fs::read_to_string(&pid_file).ok().and_then(|text| text.strip_suffix('\n')?.parse::<i64>().ok());
        // The clock is read once the command runs and before the job is
        // saved, which is when the jobs file gets damaged.
        let clock = Hook(|| {
            wait_until("the command's pid", || pid().is_some());
            fs::write(store.path(), "{").unwrap();
            5000
        });
        // Ignores SIGHUP, as under nohup.
        let command = strings(&["sh", "-c", "trap '' HUP; echo $$ > pid; exec sleep 30"]);
        assert!(message(start(&store, "x", &command, dir.path(), 20, &clock)).contains("is damaged"));
        wait_until("the command stopping", || probe::start_ticks(pid().unwrap()).is_empty());
    }

    #[test]
    fn a_job_that_cannot_be_saved_is_stopped_even_if_it_ignores_being_asked() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"));
        let pid_file = dir.path().join("pid");
        let pid = || fs::read_to_string(&pid_file).ok().and_then(|text| text.strip_suffix('\n')?.parse::<i64>().ok());
        let clock = Hook(|| {
            wait_until("the command's pid", || pid().is_some());
            fs::write(store.path(), "{").unwrap();
            5000
        });
        let command = strings(&["sh", "-c", "trap '' HUP TERM; echo $$ > pid; exec sleep 30"]);
        assert!(message(start(&store, "x", &command, dir.path(), 20, &clock)).contains("is damaged"));
        let pid = pid().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !probe::start_ticks(pid).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let stopped = probe::start_ticks(pid).is_empty();
        if !stopped {
            // SAFETY: kill has no memory effects; this is the command above.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        assert!(stopped, "it runs on, and nobody watches it");
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// No regression files, and fewer cases for tests that start a shell.
        fn cases(cases: u32) -> ProptestConfig {
            ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() }
        }

        /// Any argument, often one that means something to deadbeat.
        fn argument() -> impl Strategy<Value = String> {
            let known = ["--", "--json", "--help", "-h", "--version", "--name", "--stall", "--log", "run", "-", "---"];
            prop_oneof![prop::sample::select(known.to_vec()).prop_map(String::from), any::<String>()]
        }

        /// Arguments that parse, none of them a double dash that splits.
        fn before_the_split() -> impl Strategy<Value = Vec<String>> {
            let group = prop_oneof![
                prop::sample::select(vec!["--json", "-h", "--version", "run", "-x", ""]).prop_map(|s| strings(&[s])),
                (prop::sample::select(VALUED.to_vec()), argument())
                    .prop_map(|(option, value)| vec![option.into(), value]),
            ];
            prop::collection::vec(group, 0..6).prop_map(|groups| groups.concat())
        }

        proptest! {
            #![proptest_config(cases(512))]

            #[test]
            fn any_arguments_parse_or_fail_with_a_message(args in prop::collection::vec(argument(), 0..10)) {
                if let Err(message) = parse(&args) {
                    prop_assert!(!message.is_empty());
                }
            }

            #[test]
            fn terminal_text_never_reaches_past_its_own_letters(
                text in prop_oneof![
                    any::<String>(),
                    "[\x1b\x07\n\u{80}-\u{9f}\u{202a}-\u{202e}\u{2066}-\u{2069}\\[\\]P(;0-9mé\\\\ ]{0,24}",
                ],
                plain in "[^\\p{C}]{0,12}",
            ) {
                let shown = terminal_text(&text);
                let reorders = |c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
                prop_assert!(!shown.chars().any(|c| c.is_control() || reorders(c)), "{:?}", shown);
                // What is left holds nothing more to drop.
                prop_assert_eq!(terminal_text(&shown), &shown[..]);
                // Plain text comes through whole, also ahead of anything else.
                prop_assert_eq!(terminal_text(&plain), &plain[..]);
                prop_assert_eq!(terminal_text(&(plain.clone() + &text)), plain + &shown);
            }

            #[test]
            fn everything_after_the_split_is_the_command(
                before in before_the_split(),
                command in prop::collection::vec(argument(), 0..6),
            ) {
                let alone = parse(&before).unwrap();
                prop_assert!(alone.command.is_empty());
                let o = parse(&[&before[..], &["--".into()], &command[..]].concat()).unwrap();
                prop_assert_eq!(o.command, command);
                // And it changes nothing about what came before.
                prop_assert_eq!((o.positional, o.values), (alone.positional, alone.values));
                prop_assert_eq!((o.json, o.help), (alone.json, alone.help));
            }
        }

        proptest! {
            #![proptest_config(cases(64))]

            #[test]
            fn a_displayed_command_pastes_back_as_the_same_words(
                words in prop::collection::vec(
                    prop_oneof!["[^\0]{0,6}", "[a-z~$`'\"\\\\ \n*?!#&;|<>(){}\\[\\]=:,-]{0,8}"],
                    1..6,
                ),
            ) {
                let output = Command::new("sh")
                    .args(["-c", &format!(r"printf '%s\0' {}", display_command(&words))])
                    .output()
                    .unwrap();
                prop_assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
                let expected: String = words.iter().flat_map(|word| [word, "\0"]).collect();
                prop_assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
            }
        }
    }
}
