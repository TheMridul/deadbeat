// Tests the plugin's pure helpers. Run with: node --test tests/
import { test } from "node:test"
import assert from "node:assert/strict"
import { spawn, spawnSync } from "node:child_process"
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import vm from "node:vm"

const source = readFileSync(new URL("../Model.js", import.meta.url), "utf8").replace(".pragma library", "")
const inner = vm.runInNewContext(source + "; ({ parseJobs, summary, sorted, finishedIds, ago, followCommand, parseAws, remotePath, backend, installCommand })")
// Values from another context fail strict deep equality, so copy them out.
const plain = (value) => (value === null || value === undefined ? value : JSON.parse(JSON.stringify(value)))
const Model = Object.fromEntries(Object.entries(inner).map(([name, fn]) => [name, (...args) => plain(fn(...args))]))

const file = (jobs) => JSON.stringify({ jobs })

test("bad files are no jobs, never a crash", () => {
  assert.deepEqual(Model.parseJobs("not json"), [])
  assert.deepEqual(Model.parseJobs(""), [])
  assert.deepEqual(Model.parseJobs('{"jobs": "nope"}'), [])
  assert.deepEqual(Model.parseJobs(file([null, 3, { name: "no id" }])), [])
})

test("fields are typed and capped", () => {
  const [job] = Model.parseJobs(file([{
    id: "abc123", name: "x".repeat(500), kind: "local", state: "exploded",
    detail: 42, activity: "soon", spec: { command: "make", log: "/tmp/a.log" }
  }]))
  assert.equal(job.name.length, 120)
  assert.equal(job.state, "unknown")
  assert.equal(job.detail, "")
  assert.equal(job.activity, 0)
  assert.equal(job.source, "make")
})

test("markup in a job stays text for the plain-text labels", () => {
  const evil = '<img src="https://example.invalid/tracker">'
  const [job] = Model.parseJobs(file([{ id: "a", name: evil, kind: "local", detail: evil, spec: {} }]))
  assert.equal(job.name, evil)
  assert.equal(job.detail, evil)
})

test("text of many lines takes one line of the panel", () => {
  // Agents start whole scripts: each of these lines made the row a line taller.
  const [job] = Model.parseJobs(file([{
    id: "a", name: "night\nrun", kind: "local", detail: "\tstep 1\r\n\u2028step\u00a02 \u001b\u0085",
    spec: { command: "sh -c 'set -e\n  make\n\n  make check\n'" }
  }]))
  assert.deepEqual([job.name, job.detail, job.source], ["night run", "step 1 step 2", "sh -c 'set -e make make check '"])
})

test("clear finished reaches every finished job of a long list", () => {
  const old = (state) => Array.from({ length: 300 }, (_, i) => ({ id: `${state}${i}`, state, activity: i + 1 }))
  const jobs = Model.parseJobs(file([...old("failed"), ...old("done"), { id: "train", state: "running" }]))
  assert.equal(Model.finishedIds(jobs).length, 600)
  assert.equal(Model.summary(jobs).running, 1)
})

test("every string the panel asks for is in every language", () => {
  const read = (path) => readFileSync(new URL("../" + path, import.meta.url), "utf8")
  const [en, hi] = ["en", "hi"].map((language) => JSON.parse(read(`i18n/${language}.json`)))
  assert.deepEqual(Object.keys(hi).sort(), Object.keys(en).sort())
  for (const [, key] of read("Panel.qml").matchAll(/strings\.tn?\("([\w.]+)"[,)]/g)) assert.ok(key in en, key)
  for (const state of ["stalled", "failed", "unknown", "running"]) assert.ok(`status.${state}` in en, state)
})

test("a value too long to keep whole is never used cut short", () => {
  const parse = (kind, spec) => Model.parseJobs(file([{ id: "a", kind, spec }]))[0]
  const open = (kind, spec) => Model.followCommand(parse(kind, spec))
  // Each of these cut short is another job, file, host or page. Paths may have 4096 bytes.
  const long = "/" + "d/".repeat(2000) + "run.log"
  assert.ok(open("local", { log: long })[3] === long, "the path of a local log was cut")
  assert.ok(open("ssh", { host: "box", log: long })[4].endsWith("/run.log'"))
  assert.equal(open("local", { log: "/" + "x".repeat(5000) }), null)
  assert.equal(open("ssh", { host: "box", log: "/" + "x".repeat(5000) }), null)
  assert.equal(open("ssh", { host: "h".repeat(300), log: "/a" }), null)
  assert.equal(open("git", { repo: "o/" + "r".repeat(300), branch: "main" }), null)
  assert.equal(open("git", { repo: "o/r", branch: "b".repeat(300) }), null)
  assert.equal(open("ec2", { instance: "i-" + "0".repeat(100) }), null)
  assert.equal(open("kaggle", { kernel: "me/" + "k".repeat(300) }), null)
  assert.ok(open("ec2", { instance: "i-0abc", region: "r".repeat(100) })[1].includes("home#Instance"))
  // What it watches is still shown.
  assert.equal(parse("ssh", { host: "box", log: "/" + "x".repeat(5000) }).source.length, 4 + 300)

  const ids = ["abcdef", "abcdef".repeat(8), "abcdef".repeat(8) + "x"]
  assert.deepEqual(Model.parseJobs(file(ids.map((id) => ({ id })))).map((job) => job.id), ids)
})

test("a branch that is not proper text has no page, and opening it does not throw", () => {
  const [job] = Model.parseJobs(file([{ id: "a", kind: "git", spec: { repo: "o/r", branch: "a\ud83d" } }]))
  assert.equal(Model.followCommand(job), null)
})

test("a label is not cut inside a character", () => {
  const [job] = Model.parseJobs(file([{ id: "a", name: "x" + "🚀".repeat(100), detail: "🚀".repeat(200) }]))
  assert.deepEqual([job.name, job.detail], ["x" + "🚀".repeat(59), "🚀".repeat(150)])
})

test("problems sort first and the bar counts them", () => {
  const jobs = Model.parseJobs(file([
    { id: "a", state: "done", activity: 5 },
    { id: "b", state: "running", activity: 9 },
    { id: "c", state: "stalled", activity: 1 },
    { id: "d", state: "failed", activity: 2, checked: 70 }
  ]))
  assert.deepEqual(Model.sorted(jobs).map((j) => j.id), ["c", "d", "b", "a"])
  const s = Model.summary(jobs)
  assert.equal(s.attention, 2)
  assert.equal(s.running, 1)
  assert.equal(s.checked, 70)
})

test("ago picks a unit", () => {
  assert.equal(Model.ago(0, 100), null)
  assert.equal(Model.ago(100, 130).key, "time.justNow")
  assert.deepEqual({ ...Model.ago(0 + 1, 1 + 300) }, { key: "time.minutes", count: 5 })
  assert.deepEqual({ ...Model.ago(1, 1 + 7200) }, { key: "time.hours", count: 2 })
  assert.deepEqual({ ...Model.ago(1, 1 + 3 * 86400) }, { key: "time.days", count: 3 })
})

test("follow commands are argv lists that refuse odd input", () => {
  const job = (kind, spec) => Model.parseJobs(file([{ id: "a", kind, spec }]))[0]
  assert.deepEqual([...Model.followCommand(job("local", { log: "/s/a.log" }))], ["xdg-terminal-exec", "less", "+F", "/s/a.log"])
  assert.equal(Model.followCommand(job("local", { log: "relative.log" })), null)
  assert.equal(Model.followCommand(job("ssh", { host: "-oProxyCommand=evil", log: "x" })), null)
  const ssh = Model.followCommand(job("ssh", { host: "box", log: "~/a 'b'.log" }))
  assert.equal(ssh[4], `tail -n 50 -f -- "$HOME"/'a '\\''b'\\''.log'`)
  assert.equal(Model.followCommand(job("git", { repo: "o/r;rm -rf", branch: "main" })), null)
  assert.equal(Model.followCommand(job("git", { repo: "o/r", branch: "a/b" }))[1], "https://github.com/o/r/commits/a%2Fb")
  assert.equal(Model.followCommand(job("ec2", { instance: "i-0abc", region: "us-east-1" }))[1],
    "https://console.aws.amazon.com/ec2/home?region=us-east-1#InstanceDetails:instanceId=i-0abc")
  assert.equal(Model.followCommand(job("ec2", { instance: "i-0abc&x=1" })), null)
  assert.equal(Model.followCommand(job("kaggle", { kernel: "me/train-1" }))[1], "https://www.kaggle.com/code/me/train-1")
  assert.equal(Model.followCommand(job("kaggle", { kernel: "me/../../x" })), null)
  assert.equal(job("kaggle", { kernel: "me/train-1" }).source, "me/train-1")
})

test("aws badge data", () => {
  assert.equal(Model.parseAws(""), null)
  const aws = Model.parseAws('{"active": true, "seconds_left": 600}')
  assert.equal(aws.active, true)
  assert.equal(aws.secondsLeft, 600)
})

test("clear finished includes hidden rows and preserves active or uncertain jobs", () => {
  const jobs = Array.from({ length: 15 }, (_, i) => ({ id: String(i), state: "failed" }))
  jobs.push({ id: "done", state: "done" }, { id: "ended", state: "ended" },
    { id: "running", state: "running" }, { id: "stalled", state: "stalled" },
    { id: "unknown", state: "unknown" })
  assert.deepEqual(Model.finishedIds(jobs), [...Array.from({ length: 15 }, (_, i) => String(i)), "done", "ended"])
  assert.equal(jobs.length, 20)
  assert.deepEqual(Model.finishedIds([]), [])
})

test("only a backend from this release or later is good enough", () => {
  for (const good of ["deadbeat 0.4.4\n", "deadbeat 0.4.10\n", "deadbeat 0.5.0\n", "deadbeat 0.10.0", "deadbeat 1.0.0\n"])
    assert.equal(Model.backend(good), "ok", good)
  for (const old of ["deadbeat 0.4.3\n", "deadbeat 0.4.2\n", "deadbeat 0.4.1\n", "deadbeat 0.4.0\n", "deadbeat 0.3.9\n", "deadbeat 0.0.99\n"])
    assert.equal(Model.backend(old), "old", old)
  for (const none of ["", undefined, "deadbeat", "0.4.4", "deadbeat 0.4.4-rc1\n", "sh: deadbeat: not found\n"])
    assert.equal(Model.backend(none), "missing", String(none))
})

test("the version and the pinned install steps agree everywhere", () => {
  const read = (path) => readFileSync(new URL("../" + path, import.meta.url), "utf8")
  const { version } = JSON.parse(read("manifest.json"))
  assert.match(read("Cargo.toml"), new RegExp(`^version = "${version}"$`, "m"))
  assert.match(read("Cargo.lock"), new RegExp(`name = "deadbeat"\nversion = "${version}"`))
  assert.match(read("pkgbuild/PKGBUILD"), new RegExp(`^pkgver=${version}$`, "m"))
  assert.equal(Model.backend(`deadbeat ${version}\n`), "ok")
  const steps = Model.installCommand()
  assert.ok(steps.includes(` deadbeat-${version} `), steps)
  assert.match(steps, /\b[0-9a-f]{40}\b/)
  assert.doesNotMatch(steps, /--branch|\bv\d/, "a tag can be moved")
  assert.ok(read("README.md").includes(steps), "README has other install steps")
  assert.doesNotMatch(read("Panel.qml") + read("README.md"), /yay/)
})

// Runs the install steps against a local repository whose release tag was moved
// to another commit, with a makepkg that only says which source it was given.
for (const shell of ["sh", "fish"]) {
  const missing = spawnSync(shell, ["-c", "true"]).error ? `${shell} is not installed` : false
  test(`the install steps build only the pinned commit in ${shell}`, { skip: missing }, () => {
    const home = mkdtempSync(join(tmpdir(), "deadbeat-"))
    try {
      const origin = join(home, "origin")
      const env = {
        HOME: home, PATH: join(home, "bin") + ":" + process.env.PATH, GIT_CONFIG_NOSYSTEM: "1",
        GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@example.com", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@example.com"
      }
      const git = (...args) => {
        const ran = spawnSync("git", ["-C", origin, ...args], { env, encoding: "utf8" })
        assert.equal(ran.status, 0, ran.stderr)
        return ran.stdout.trim()
      }
      const commit = (source) => {
        writeFileSync(join(origin, "pkgbuild", "PKGBUILD"), source)
        git("add", ".")
        git("commit", "-qm", source)
        return git("rev-parse", "HEAD")
      }
      mkdirSync(join(home, "bin"))
      writeFileSync(join(home, "bin", "makepkg"), "#!/bin/sh\necho \"built $(cat PKGBUILD)\"\n", { mode: 0o755 })
      mkdirSync(join(origin, "pkgbuild"), { recursive: true })
      git("init", "-q")
      const reviewed = commit("reviewed")
      commit("other")
      git("tag", "v" + JSON.parse(readFileSync(new URL("../manifest.json", import.meta.url), "utf8")).version)
      writeFileSync(join(home, ".gitconfig"), `[url "${origin}"]\n\tinsteadOf = https://github.com/TheMridul/deadbeat\n`)

      const install = (name, pin) => {
        const cwd = join(home, name)
        mkdirSync(cwd, { recursive: true })
        const steps = Model.installCommand().replace(/\b[0-9a-f]{40}\b/g, pin)
        return spawnSync(shell, ["-c", steps], { cwd, env, encoding: "utf8" })
      }
      const good = install("good", reviewed)
      assert.equal(good.stdout.trim(), "built reviewed", good.stderr)
      assert.doesNotMatch(install("absent", "0".repeat(40)).stdout, /built/)
      // The clone fails when its directory exists, and what is in there is not built.
      writeFileSync(join(home, "good", Model.installCommand().match(/deadbeat-[\d.]+/)[0], "pkgbuild", "PKGBUILD"), "changed")
      assert.doesNotMatch(install("good", reviewed).stdout, /built/)
    } finally {
      rmSync(home, { recursive: true, force: true })
    }
  })
}

// Runs a command as sshd does for a user whose login shell is `shell`, and
// resolves to the first text it prints. tail -f never ends, so then it is killed.
const firstOutput = (shell, command, home) => new Promise((resolve, reject) => {
  const child = spawn(shell, ["-c", command], {
    cwd: home, env: { HOME: home, PATH: process.env.PATH }, detached: true, stdio: ["ignore", "pipe", "pipe"]
  })
  let complaint = ""
  child.stderr.on("data", (data) => complaint += data)
  child.stdout.once("data", (data) => {
    process.kill(-child.pid, "SIGKILL")
    resolve(String(data))
  })
  child.once("error", reject)
  child.once("close", (code) => reject(new Error(`${shell} exited with ${code}: ${complaint}`)))
})

for (const shell of ["sh", "fish"]) {
  const missing = spawnSync(shell, ["-c", "true"]).error ? `${shell} is not installed` : false
  test(`an ssh log is followed when the login shell is ${shell}`, { skip: missing }, async () => {
    const home = mkdtempSync(join(tmpdir(), "deadbeat-"))
    try {
      const names = ["run.log", "a b.log", "it's.log", 'say "hi".log', "back\\slash.log", "two\\\\.log", "\\'.log",
        "end\\", "$HOME `id` $(id).log", "*.log", "a;b&c|d.log", "नमस्ते.log", "-n.log", "~/deep/x.log", "~/it's \\'.log",
        "~/~/x.log", home + "/full path.log"]
      for (const log of names) {
        const path = log.startsWith("/") ? log : join(home, log.replace(/^~\//, ""))
        mkdirSync(dirname(path), { recursive: true })
        writeFileSync(path, `this is ${log}\n`)
        const [job] = Model.parseJobs(file([{ id: "a", kind: "ssh", spec: { host: "box", log } }]))
        const command = Model.followCommand(job)
        assert.deepEqual(command.slice(0, 4), ["xdg-terminal-exec", "ssh", "-t", "box"])
        assert.equal(command.length, 5)
        assert.equal(await firstOutput(shell, command[4], home), `this is ${log}\n`, log)
      }
    } finally {
      rmSync(home, { recursive: true })
    }
  })
}

test("whatever is in the file, the jobs are typed, capped and safe to open", () => {
  // mulberry32: the same numbers on every run.
  let seed = 20261224
  const random = () => {
    seed = (seed + 0x6d2b79f5) | 0
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed)
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
    return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32
  }
  const below = (n) => Math.floor(random() * n)
  const pick = (list) => list[below(list.length)]
  const pieces = ["a", "/", "~/", "-", "'", "\\", '"', "$(id)", "\n", "\u0000", "\u001b[1m", "\u202e", "\u2028", "🚀", "\ud83d", "\ude80",
    "%", "#", " ", "i-0abc", "o/r", "..", "x".repeat(299), "🚀".repeat(130)]
  const words = () => Array.from({ length: random() < 0.6 ? 1 : below(6) }, () => pick(pieces)).join("")
  const odd = [null, true, 0, -1, 1.5, 1e308, -1e308, [], ["a"], {}, { length: 3 }, "", "__proto__", "constructor", "toString"]
  const value = () => (random() < 0.5 ? words() : pick(odd))
  const object = (keys) => Object.fromEntries(keys.filter(() => random() < 0.8).map((key) => [key, value()]))
  const job = () => {
    if (random() < 0.05) return pick(odd)
    const made = object(["id", "name", "kind", "state", "detail", "activity", "checked", "created", "spec"])
    if (random() < 0.8) made.kind = pick(["local", "ssh", "ec2", "git", "kaggle"])
    if (random() < 0.8) made.state = pick(["running", "stalled", "done", "failed", "ended", "unknown"])
    if (random() < 0.8) made.spec = object(["command", "host", "log", "instance", "region", "repo", "branch", "kernel"])
    return made
  }
  const limits = { id: 255, name: 120, kind: 16, state: 7, detail: 300, source: 601 }
  let opened = 0
  for (let round = 0; round < 1500; round++) {
    let raw = file(Array.from({ length: random() < 0.02 ? 250 : below(8) }, job)).replace(/1e\+308/g, () => pick(["1e308", "1e999"]))
    if (random() < 0.2) raw = raw.slice(0, below(raw.length))
    const jobs = Model.parseJobs(raw)
    for (const job of jobs) {
      for (const [key, limit] of Object.entries(limits)) {
        assert.equal(typeof job[key], "string", key)
        assert.ok(job[key].length <= limit, `${key} has ${job[key].length} characters`)
        if (key !== "id") assert.doesNotMatch(job[key], /[\u0000-\u001f\u007f-\u009f\u2028\u2029]/, key)
      }
      assert.ok(job.id !== "")
      for (const key of ["activity", "checked", "created"]) assert.ok(Number.isInteger(job[key]), key)
      for (const text of Object.values(job.spec)) assert.equal(typeof text, "string")
      const command = Model.followCommand(job)
      if (command === null) continue
      opened++
      assert.ok(command.every((word) => typeof word === "string" && word.isWellFormed()), String(command))
      if (command[0] === "xdg-open") {
        assert.equal(command.length, 2)
        assert.match(new URL(command[1]).host, /^(github\.com|console\.aws\.amazon\.com|www\.kaggle\.com)$/)
      } else {
        assert.ok(command[1] === "less" ? command[3].startsWith("/") : command[1] === "ssh" && !command[3].startsWith("-"), String(command))
      }
    }
    assert.deepEqual(Model.sorted(jobs).map((job) => job.id).sort(), jobs.map((job) => job.id).sort())
    const { attention, total, checked, ...counts } = Model.summary(jobs)
    assert.equal(total, jobs.length)
    assert.equal(Object.values(counts).reduce((sum, count) => sum + count), total)
  }
  assert.ok(opened > 50, `only ${opened} jobs could be opened`)
})
