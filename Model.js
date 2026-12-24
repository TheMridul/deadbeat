.pragma library

// Pure helpers for Panel.qml. jobs.json is written by the deadbeat binary,
// but anything on disk is untrusted here, so every field is typed and capped
// before the panel shows it.

var MAX_JOBS = 200
var MAX_TEXT = 300
// The oldest backend the panel works with, and the release its install steps
// build. Older ones can leave a stopped job's command running.
var BACKEND = "0.4.2"
// That release's commit. The steps name it because a tag can be moved.
var BACKEND_COMMIT = "df36ef1e4167d291ba9812524a7f95fde67a16e4"
var STATES = ["running", "stalled", "done", "failed", "ended", "unknown"]

function text(value, limit) {
  if (typeof value !== "string") return ""
  // An emoji is two units of a string, and half of one shows as a box.
  return value.slice(0, limit || MAX_TEXT).replace(/[\ud800-\udbff]$/, "")
}

// Text that names a file, host, page or job. Cut short it would name another,
// so past the limit it is as good as missing. So is one with half a character
// in it, which no file or page has.
function exact(value, limit) {
  if (typeof value !== "string" || value.length > limit) return ""
  try {
    encodeURIComponent(value)
  } catch (e) {
    return ""
  }
  return value
}

// Text for a label, which would grow by a line for each newline in it. A
// command is often a whole script.
function line(value, limit) {
  return typeof value === "string" ? text(value.replace(/[\s\u0000-\u001f\u007f-\u009f]+/g, " ").trim(), limit) : ""
}

function number(value) {
  return typeof value === "number" && isFinite(value) ? Math.floor(value) : 0
}

// What `deadbeat version` printed: "ok", "old", or "missing" when it is not a
// release version at all.
function backend(raw) {
  var found = /^deadbeat (\d+)\.(\d+)\.(\d+)\s*$/.exec(text(raw))
  if (!found) return "missing"
  var least = BACKEND.split(".")
  for (var i = 0; i < 3; i++) {
    var difference = Number(found[i + 1]) - Number(least[i])
    if (difference !== 0) return difference > 0 ? "ok" : "old"
  }
  return "ok"
}

// Its own directory, so that an older clone is not in the way. Every step needs
// the one before it, so that nothing but the pinned commit is ever built.
function installCommand() {
  var dir = "deadbeat-" + BACKEND
  return "git clone https://github.com/TheMridul/deadbeat " + dir + " &&\n"
    + "cd " + dir + " && git checkout --detach " + BACKEND_COMMIT + " &&\n"
    + "test \"$(git rev-parse HEAD)\" = " + BACKEND_COMMIT + " &&\n"
    + "cd pkgbuild && makepkg -si"
}

function source(kind, s) {
  if (kind === "local") return line(s.command)
  if (kind === "ssh") return line(s.host) + ":" + line(s.log)
  if (kind === "ec2") return line(s.instance)
  if (kind === "git") return line(s.repo) + "@" + line(s.branch)
  if (kind === "kaggle") return line(s.kernel)
  return kind
}

// jobs.json text to a clean list. Bad JSON is no jobs, never an exception.
function parseJobs(raw) {
  var parsed
  try {
    parsed = JSON.parse(raw || "{}")
  } catch (e) {
    return []
  }
  var list = parsed && Array.isArray(parsed.jobs) ? parsed.jobs : []
  var jobs = []
  for (var i = 0; i < list.length; i++) {
    var j = list[i]
    if (!j || typeof j !== "object") continue
    var spec = j.spec && typeof j.spec === "object" ? j.spec : {}
    var job = {
      id: exact(j.id, 255),
      name: line(j.name, 120),
      kind: line(j.kind, 16),
      spec: {
        // PATH_MAX is 4096
        host: exact(spec.host, 255), log: exact(spec.log, 4096),
        instance: exact(spec.instance, 64), region: exact(spec.region, 32),
        repo: exact(spec.repo, 200), branch: exact(spec.branch, 255),
        kernel: exact(spec.kernel, 200)
      },
      state: STATES.indexOf(j.state) >= 0 ? j.state : "unknown",
      detail: line(j.detail),
      activity: number(j.activity),
      checked: number(j.checked),
      created: number(j.created)
    }
    if (job.id === "") continue
    job.source = source(job.kind, spec)
    jobs.push(job)
  }
  if (jobs.length <= MAX_JOBS) return jobs
  // Finished jobs stay until someone clears them, and new ones are added at
  // the end, so the ones to leave out are the oldest that are over.
  return ordered(jobs, ["stalled", "running", "unknown", "failed", "done", "ended"]).slice(0, MAX_JOBS)
}

// Counts per state, plus the two the bar cares about.
function summary(jobs) {
  var counts = { running: 0, stalled: 0, done: 0, failed: 0, ended: 0, unknown: 0 }
  var checked = 0
  for (var i = 0; i < jobs.length; i++) {
    counts[jobs[i].state]++
    checked = Math.max(checked, jobs[i].checked)
  }
  counts.attention = counts.stalled + counts.failed
  counts.total = jobs.length
  counts.checked = checked
  return counts
}

// In the order of these states, newest activity first within each.
function ordered(jobs, states) {
  return jobs.slice().sort(function(a, b) {
    return (states.indexOf(a.state) - states.indexOf(b.state)) || (b.activity - a.activity)
  })
}

// Problems first, then live jobs, then finished ones; newest activity first.
function sorted(jobs) {
  return ordered(jobs, ["stalled", "failed", "unknown", "running", "done", "ended"])
}

function finishedIds(jobs) {
  return jobs.filter(function(job) {
    return job.state === "done" || job.state === "failed" || job.state === "ended"
  }).map(function(job) { return job.id })
}

// How long ago, as a catalog key and a count, so the caller translates it.
function ago(then, now) {
  if (then <= 0) return null
  var s = Math.max(0, now - then)
  if (s < 60) return { key: "time.justNow", count: 0 }
  if (s < 3600) return { key: "time.minutes", count: Math.floor(s / 60) }
  if (s < 86400) return { key: "time.hours", count: Math.floor(s / 3600) }
  return { key: "time.days", count: Math.floor(s / 86400) }
}

// Quotes for whatever shell a remote user logs in with. fish reads a backslash
// inside single quotes as an escape and sh does not, so every backslash goes
// outside them, where both read two as one.
function shellQuote(value) {
  return "'" + String(value).replace(/['\\]/g, "'\\$&'") + "'"
}

// A path for a remote shell, keeping a leading ~/ working.
function remotePath(path) {
  if (path === "~") return "\"$HOME\""
  if (path.indexOf("~/") === 0) return "\"$HOME\"/" + shellQuote(path.slice(2))
  return shellQuote(path)
}

// Where Enter takes a job: its log in a terminal, or its web page. An argv
// list, never a shell string, so a job's fields cannot run as commands here.
function followCommand(job) {
  var s = job.spec
  if (job.kind === "local" && s.log.charAt(0) === "/")
    return ["xdg-terminal-exec", "less", "+F", s.log]
  // No variable for the path: fish has no f=... to set one.
  if (job.kind === "ssh" && s.host && s.log && s.host.charAt(0) !== "-")
    return ["xdg-terminal-exec", "ssh", "-t", s.host, "tail -n 50 -f -- " + remotePath(s.log)]
  if (job.kind === "git" && s.branch && /^[\w.-]+\/[\w.-]+$/.test(s.repo))
    return ["xdg-open", "https://github.com/" + s.repo + "/commits/" + encodeURIComponent(s.branch)]
  if (job.kind === "ec2" && /^i-[0-9a-f]+$/.test(s.instance)) {
    var region = /^[a-z0-9-]+$/.test(s.region) ? "?region=" + s.region : ""
    return ["xdg-open", "https://console.aws.amazon.com/ec2/home" + region + "#InstanceDetails:instanceId=" + s.instance]
  }
  if (job.kind === "kaggle" && /^[\w.-]+\/[\w.-]+$/.test(s.kernel))
    return ["xdg-open", "https://www.kaggle.com/code/" + s.kernel]
  return null
}

// aws-session --json to badge data, or null when there is nothing to show.
function parseAws(raw) {
  var o
  try {
    o = JSON.parse(raw || "")
  } catch (e) {
    return null
  }
  if (!o || typeof o !== "object") return null
  return { active: o.active === true, secondsLeft: number(o.seconds_left), error: text(o.error, 200) }
}
