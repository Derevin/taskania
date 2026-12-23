//! The binary from outside: every verb against a real tasks repo with its own
//! origin (each change pulls and pushes), run from a checkout naming its
//! project through `.find-project.conf`. PATH holds only the base system and
//! HOME is a temp dir, so nothing reaches an installed script or the real
//! tasks repo.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const BIN: &str = env!("CARGO_BIN_EXE_taskania");

const STATUSES: [&str; 7] = [
    "todo", "planning", "planned", "active", "stale", "done", "canceled",
];

struct Sandbox {
    root: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl Sandbox {
    /// A tasks repo holding projects `widget` and `proj`, and a checkout of
    /// `widget` to run in.
    fn new() -> Sandbox {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("taskania-cli-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["home", "elsewhere"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let s = Sandbox { root };
        git(&s.root, &["init", "-q", "--bare", "origin.git"]);
        git(&s.root, &["clone", "-q", "origin.git", "tasks"]);
        let tasks = s.tasks();
        git(&tasks, &["config", "user.email", "t@t"]);
        git(&tasks, &["config", "user.name", "T"]);
        for p in ["widget", "proj"] {
            for st in STATUSES {
                fs::create_dir_all(tasks.join(p).join(st)).unwrap();
            }
        }
        fs::write(tasks.join("README.md"), "tasks\n").unwrap();
        git(&tasks, &["add", "-A"]);
        git(&tasks, &["commit", "-qm", "init"]);
        git(&tasks, &["branch", "-M", "main"]);
        git(&tasks, &["push", "-qu", "origin", "main"]);
        s.checkout("widget", Some("project = widget\n"));
        s
    }

    fn tasks(&self) -> PathBuf {
        self.root.join("tasks")
    }

    /// A git checkout under the sandbox, its project named by an override
    /// file when given.
    fn checkout(&self, name: &str, conf: Option<&str>) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        if let Some(c) = conf {
            fs::write(dir.join(".find-project.conf"), c).unwrap();
        }
        dir
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.root.join("widget"), args)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("home"))
            .env("TASKS_ROOT", self.tasks())
            .env("TASKANIA_PROJECTS_CONF", self.root.join("projects.conf"))
            .env("PWD", cwd)
            .env_remove("VISUAL")
            .env_remove("EDITOR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .current_dir(cwd);
        cmd
    }

    /// Start a run in `widget` without waiting for it.
    fn start(&self, args: &[&str]) -> Child {
        self.command(&self.root.join("widget"), args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Hold the tasks repo's lock, as a verb mid-publish does, until dropped.
    fn hold_lock(&self) -> fs::File {
        let lock = fs::File::create(self.tasks().join(".git/taskania.lock")).unwrap();
        lock.lock().unwrap();
        lock
    }

    /// Run, expecting success; returns stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// Run with `input` on stdin, expecting success; returns stdout.
    fn ok_piped(&self, args: &[&str], input: &str) -> String {
        let mut child = self
            .command(&self.root.join("widget"), args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A run that never reads stdin may exit first: a broken pipe is fine.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// Run, expecting a refusal that says why and commits nothing; returns
    /// the error.
    fn refused(&self, args: &[&str]) -> String {
        let before = self.head();
        let out = self.run(args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?} succeeded");
        assert!(!err.trim().is_empty(), "{args:?} says why");
        assert_eq!(self.head(), before, "{args:?} commits nothing");
        err.trim_end().to_string()
    }

    /// A task file in `widget`, committed and pushed.
    fn seed(&self, status: &str, file: &str, body: &str) {
        self.seed_in("widget", status, file, body);
    }

    fn seed_in(&self, project: &str, status: &str, file: &str, body: &str) {
        let tasks = self.tasks();
        fs::write(tasks.join(project).join(status).join(file), body).unwrap();
        git(&tasks, &["add", "-A"]);
        git(&tasks, &["commit", "-qm", &format!("seed {file}")]);
        git(&tasks, &["push", "-q"]);
    }

    fn at(&self, status: &str, file: &str) -> bool {
        self.tasks()
            .join("widget")
            .join(status)
            .join(file)
            .is_file()
    }

    fn body(&self, status: &str, file: &str) -> String {
        fs::read_to_string(self.tasks().join("widget").join(status).join(file)).unwrap()
    }

    fn head(&self) -> String {
        git(&self.tasks(), &["rev-parse", "HEAD"])
    }

    fn subject(&self) -> String {
        git(&self.tasks(), &["log", "-1", "--format=%s"])
    }

    fn pushed(&self) -> bool {
        self.head() == git(&self.tasks(), &["rev-parse", "origin/main"])
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The output of a started run, killed should it hang.
fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("hung: {:?}", child.wait_with_output());
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn age(path: &Path, days: u64) {
    let t = SystemTime::now() - Duration::from_secs(days * 86_400);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

const VERBS: [&str; 13] = [
    "list",
    "claim",
    "planned",
    "unclaim",
    "done",
    "move",
    "reprioritize",
    "rename",
    "edit",
    "create",
    "next-id",
    "commit",
    "project",
];

// --- help ---------------------------------------------------------------------

#[test]
fn bare_and_help_print_the_help_and_open_nothing() {
    let s = Sandbox::new();
    for args in [&[][..], &["--help"], &["-h"]] {
        let out = s.run_in(&s.root.join("elsewhere"), args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        let help = text(&out.stdout);
        assert!(help.starts_with("Taskania"), "{help}");
        assert!(help.lines().any(|l| l.starts_with("Usage: taskania")));
        for verb in VERBS {
            assert!(help.contains(&format!("\n  {verb} ")), "{verb} listed");
        }
    }
}

#[test]
fn every_verb_explains_itself_without_a_project() {
    let s = Sandbox::new();
    for verb in VERBS {
        let out = s.run_in(&s.root.join("elsewhere"), &[verb, "--help"]);
        assert!(out.status.success(), "{verb}");
        let help = text(&out.stdout);
        let usage = format!("Usage: taskania {verb}");
        assert!(help.lines().nth(1).unwrap().starts_with(&usage), "{help}");
    }
    let out = s.run(&["--watch", "--help"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("Usage: taskania --watch"));
}

// --- the dashboard ------------------------------------------------------------

#[test]
fn the_dashboard_takes_only_with() {
    let s = Sandbox::new();
    for flag in [
        "--project",
        "--recent",
        "--poll",
        "--dates",
        "--labs",
        "--stale",
        "--once",
    ] {
        let out = s.run(&["--watch", flag, "1"]);
        assert_eq!(out.status.code(), Some(1), "{flag}");
        assert_eq!(
            text(&out.stderr),
            format!("taskania: unexpected argument: {flag}\n")
        );
    }
}

#[test]
fn the_dashboard_checks_its_projects_then_needs_a_terminal() {
    let s = Sandbox::new();
    let err = |args: &[&str], cwd: &Path| {
        let out = s.run_in(cwd, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        text(&out.stderr)
    };
    let widget = s.root.join("widget");
    assert!(err(&["--watch", "--with", "nope"], &widget).contains("tasks dir not found"));
    assert!(err(&["--watch"], &s.root.join("elsewhere")).contains("not in a git repo"));
    let gone = s.checkout("gone", Some("project = gone\n"));
    assert!(err(&["--watch"], &gone).contains("tasks dir not found"));
    assert!(err(&["--watch", "--with", "proj"], &widget).contains("not a terminal"));
}

#[test]
fn unknown_verbs_and_flags_are_errors() {
    let s = Sandbox::new();
    for (args, why) in [
        (&["bogus"][..], "taskania: unknown verb: bogus"),
        (&["--bogus"], "taskania: unexpected argument: --bogus"),
        (
            &["list", "widget"],
            "taskania: list: unexpected argument: widget",
        ),
        (
            &["list", "--no-workers"],
            "taskania: list: unexpected argument: --no-workers",
        ),
        (&["claim"], "taskania: claim needs FILE"),
        (
            &["commit", "--project", "widget", "m"],
            "taskania: commit: unexpected argument: --project",
        ),
        (
            &["project", "--project", "widget"],
            "taskania: project: unexpected argument: --project",
        ),
    ] {
        let out = s.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(
            text(&out.stderr).starts_with(why),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
}

// --- project ------------------------------------------------------------------

#[test]
fn project_names_the_cwds_project() {
    let s = Sandbox::new();
    assert_eq!(s.ok(&["project"]), "widget\n");
    fs::create_dir_all(s.root.join("widget/deep/er")).unwrap();
    let out = s.run_in(&s.root.join("widget/deep/er"), &["project"]);
    assert_eq!(text(&out.stdout), "widget\n");

    let lab = s.checkout("Gadget-hlab-054-some-slug", None);
    assert_eq!(text(&s.run_in(&lab, &["project"]).stdout), "gadget\n");
    fs::write(s.root.join("projects.conf"), "# map\nGadget = widget\n").unwrap();
    assert_eq!(text(&s.run_in(&lab, &["project"]).stdout), "widget\n");

    let out = s.run_in(&s.root.join("elsewhere"), &["project"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr), "error: not in a git repo\n");
}

#[test]
fn verbs_that_need_a_project_suggest_one_outside_a_checkout() {
    let s = Sandbox::new();
    for args in [&["list"][..], &["create", "first"]] {
        let out = s.run_in(&s.root.join("elsewhere"), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(
            text(&out.stderr),
            "error: not in a git repo; pass --project NAME\n",
            "{args:?}"
        );
    }
}

#[test]
fn the_projects_conf_defaults_to_the_xdg_config_dir() {
    let s = Sandbox::new();
    let lab = s.checkout("Gadget-dlab-007", None);
    let home = s.root.join("home");
    let xdg = s.root.join("xdg");
    for (dir, project) in [(home.join(".config"), "proj"), (xdg.clone(), "widget")] {
        fs::create_dir_all(dir.join("taskania")).unwrap();
        fs::write(
            dir.join("taskania/projects.conf"),
            format!("Gadget = {project}\n"),
        )
        .unwrap();
    }
    let project = |xdg_config_home: &Path| {
        let out = Command::new(BIN)
            .arg("project")
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("TASKS_ROOT", s.tasks())
            .env("XDG_CONFIG_HOME", xdg_config_home)
            .env_remove("TASKANIA_PROJECTS_CONF")
            .env_remove("PWD")
            .current_dir(&lab)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        text(&out.stdout)
    };
    assert_eq!(project(Path::new("")), "proj\n");
    assert_eq!(project(&xdg), "widget\n");
}

// --- list ---------------------------------------------------------------------

/// A task in every open status, done and canceled ones of different ages.
fn listed(s: &Sandbox) {
    let w = s.tasks().join("widget");
    for (status, file, body, days) in [
        ("todo", "H003-fix-sensor-bug.md", "# Sensor\n", 0),
        ("todo", "U012-update-readme.md", "# Readme\n", 0),
        ("planned", "N007-refactor-api.md", "# Api\n", 0),
        (
            "active",
            "H001-being-done.md",
            "# Being\n\nWorker: hlab-9\n",
            0,
        ),
        ("stale", "H002-paused.md", "# Paused\n\nWorker: hlab-5\n", 0),
        ("done", "N020-recent-done.md", "# Shipped\n", 2),
        ("done", "N021-old-done.md", "# Old\n", 30),
        ("canceled", "N022-recent-cancel.md", "# Dropped\n", 1),
    ] {
        fs::write(w.join(status).join(file), body).unwrap();
        age(&w.join(status).join(file), days);
    }
}

#[test]
fn list_shows_the_open_queue_under_a_header_without_workers() {
    let s = Sandbox::new();
    listed(&s);
    assert_eq!(
        s.ok(&["list"]),
        "Tasks: widget\n\nACTIVE (1)\n  H001 being-done\nPLANNED (1)\n  N007 refactor-api\n\
         STALE (1)\n  H002 paused\nTODO (2)\n  H003 fix-sensor-bug\n  U012 update-readme\n"
    );
    assert_eq!(
        s.ok(&[
            "list",
            "--no-header",
            "--no-stale",
            "--status",
            "active",
            "stale"
        ]),
        "ACTIVE (1)\n  H001 being-done\n"
    );
    assert_eq!(
        s.ok(&["list", "--status", "todo", "planned", "--ids"]),
        "H003-fix-sensor-bug\nU012-update-readme\nN007-refactor-api\n"
    );
    assert_eq!(
        s.ok(&["list", "--project", "proj"]),
        "Tasks: proj\n\n(none)\n"
    );
    assert_eq!(s.ok(&["list", "--project", "proj", "--ids"]), "");
}

#[test]
fn list_takes_the_view_flags() {
    let s = Sandbox::new();
    listed(&s);
    let recent = s.ok(&["list", "--no-header", "--recent", "7"]);
    assert!(
        recent.ends_with("  U012 update-readme\n\nDONE (1)\n  N020 recent-done\nCANCELED (1)\n  N022 recent-cancel\n"),
        "{recent}"
    );
    let all = s.ok(&["list", "--no-header", "--all"]);
    let labels: Vec<&str> = all.lines().filter(|l| !l.starts_with(' ')).collect();
    assert_eq!(
        labels,
        [
            "CANCELED (1)",
            "DONE (2)",
            "ACTIVE (1)",
            "PLANNED (1)",
            "STALE (1)",
            "TODO (2)"
        ]
    );
    let dated = s.ok(&["list", "--no-header", "--status", "planned", "--dates"]);
    assert!(
        dated.starts_with("PLANNED (1)\n  N007 refactor-api ("),
        "{dated}"
    );
    assert_eq!(
        s.ok(&["list", "--no-header", "--status", "planned", "--verbose"]),
        "PLANNED (1)\n  N007 refactor-api\n\n    # Api\n\n"
    );
    let out = s.run(&["list", "--project", "nope"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("error: tasks dir not found: "));
}

// --- claim, planned, unclaim, done --------------------------------------------

#[test]
fn claim_takes_todo_to_planning_and_planned_or_stale_to_active() {
    let s = Sandbox::new();
    s.seed("todo", "N001-raw.md", "# Raw\n\nbody\n");
    let out = s.ok(&["claim", "N001-raw"]);
    assert_eq!(
        out,
        "--- Claimed: widget/N001-raw.md ---\n\n# Raw\n\nbody\n"
    );
    assert!(s.at("planning", "N001-raw.md") && !s.at("todo", "N001-raw.md"));
    assert_eq!(
        s.body("planning", "N001-raw.md"),
        "# Raw\n\nbody\n",
        "no worker stamped"
    );
    assert_eq!(s.subject(), "Claim: raw");
    assert!(s.pushed());

    s.seed("planned", "N002-groomed.md", "");
    s.ok(&["claim", "N002-groomed.md"]);
    assert!(s.at("active", "N002-groomed.md"));

    s.seed("stale", "N003-paused.md", "# P\nWorker: hlab-5\n");
    s.ok(&["claim", "N003-paused"]);
    assert_eq!(
        s.body("active", "N003-paused.md"),
        "# P\nWorker: hlab-5\n",
        "an old worker line is body text, left alone"
    );

    assert_eq!(
        s.refused(&["claim", "N099-no-such-task"]),
        "error: N099-no-such-task.md not found in todo/, planned/, or stale/"
    );
    s.seed("done", "N004-finished.md", "");
    s.refused(&["claim", "N004-finished"]);
}

#[test]
fn planned_parks_a_planning_task() {
    let s = Sandbox::new();
    s.seed("planning", "N001-grilled.md", "# G\nWorker: hlab-1\n");
    assert_eq!(
        s.ok(&["planned", "N001-grilled"]),
        "--- Planned: widget/N001-grilled.md ---\n"
    );
    assert_eq!(
        s.body("planned", "N001-grilled.md"),
        "# G\nWorker: hlab-1\n"
    );
    assert_eq!(s.subject(), "Plan: grilled");
    assert!(s.pushed());
    let path = s.tasks().join("widget/planning/N001-grilled.md");
    assert_eq!(
        s.refused(&["planned", "N001-grilled.md"]),
        format!("error: not found: {}", path.display())
    );
}

#[test]
fn unclaim_returns_a_claim_where_it_came_from() {
    let s = Sandbox::new();
    s.seed("planning", "N001-mid-grill.md", "");
    assert_eq!(
        s.ok(&["unclaim", "N001-mid-grill"]),
        "--- Unclaimed: widget/N001-mid-grill.md ---\n"
    );
    assert!(s.at("todo", "N001-mid-grill.md"));
    assert_eq!(s.subject(), "Unclaim: mid-grill");

    s.seed("active", "N002-building.md", "");
    s.ok(&["unclaim", "N002-building.md"]);
    assert!(s.at("planned", "N002-building.md"));
    assert!(s.pushed());

    assert_eq!(
        s.refused(&["unclaim", "N002-building"]),
        "error: N002-building.md not found in planning/ or active/"
    );
}

#[test]
fn done_completes_an_active_task_or_any_with_force() {
    let s = Sandbox::new();
    s.seed("active", "N001-built.md", "");
    assert_eq!(
        s.ok(&["done", "N001-built"]),
        "--- Done: widget/N001-built.md ---\n"
    );
    assert!(s.at("done", "N001-built.md"));
    assert_eq!(s.subject(), "Done: built");
    assert!(s.pushed());

    s.seed("planned", "N002-skipped.md", "");
    let path = s.tasks().join("widget/active/N002-skipped.md");
    assert_eq!(
        s.refused(&["done", "N002-skipped"]),
        format!("error: not found: {}", path.display())
    );
    assert!(s.at("planned", "N002-skipped.md"));

    for (n, status) in ["active", "planned", "planning", "stale", "todo", "canceled"]
        .into_iter()
        .enumerate()
    {
        let file = format!("N1{n:02}-forced.md");
        s.seed(status, &file, "");
        assert_eq!(
            s.ok(&["done", "--force", &file]),
            format!("--- Done: widget/{file} ---\n")
        );
        assert!(s.at("done", &file), "--force from {status}");
    }
    assert_eq!(
        s.refused(&["done", "--force", "N001-built"]),
        "error: N001-built.md not found in any state"
    );
}

// --- move ---------------------------------------------------------------------

#[test]
fn move_lands_every_legal_target() {
    let s = Sandbox::new();
    let legal = |from: &str| -> &[&str] {
        match from {
            "todo" => &["planned", "done", "canceled"],
            "planning" | "stale" => &["todo", "planned", "done", "canceled"],
            "planned" => &["todo", "done", "canceled"],
            "active" => &["todo", "planned", "stale", "done", "canceled"],
            "done" => &["todo", "planned", "canceled"],
            "canceled" => &["todo", "planned", "done"],
            _ => unreachable!(),
        }
    };
    let mut n = 0;
    for from in STATUSES {
        for to in legal(from) {
            n += 1;
            let file = format!("N{n:03}-task-{n}.md");
            s.seed(from, &file, "# T\nWorker: hlab-5\n");
            let out = s.ok(&["move", file.strip_suffix(".md").unwrap(), to]);
            assert_eq!(
                out,
                format!("--- Moved: widget/{file} {from} -> {to} ---\n")
            );
            assert!(s.at(to, &file) && !s.at(from, &file), "{from} -> {to}");
            assert_eq!(s.subject(), format!("Move: task-{n} {from}->{to}"));
            assert_eq!(s.body(to, &file), "# T\nWorker: hlab-5\n", "{from} -> {to}");
        }
    }
    assert!(s.pushed());
}

#[test]
fn move_refuses_what_the_rule_forbids_and_changes_nothing() {
    let s = Sandbox::new();
    for (n, from) in ["todo", "planning", "planned", "done", "canceled"]
        .into_iter()
        .enumerate()
    {
        let file = format!("N{n:03}-x.md");
        s.seed(from, &file, "");
        assert_eq!(
            s.refused(&["move", &file, "stale"]),
            format!("error: only an active task goes stale ({file} is in {from}/)")
        );
        assert!(s.at(from, &file));
    }
    s.seed("todo", "N010-t.md", "");
    s.seed("active", "N011-a.md", "");
    for (args, err) in [
        (
            ["N010-t", "planning"],
            "error: planning/ is a claim, made by taskania claim",
        ),
        (
            ["N011-a", "active"],
            "error: active/ is a claim, made by taskania claim",
        ),
        (
            ["N099-none", "planning"],
            "error: planning/ is a claim, made by taskania claim",
        ),
        (["N010-t", "todo"], "error: N010-t.md is already in todo/"),
        (
            ["N010-t", "bogus"],
            "error: unknown status: bogus (todo, planned, stale, done, canceled)",
        ),
        (
            ["N099-none", "todo"],
            "error: N099-none.md not found in widget",
        ),
    ] {
        assert_eq!(s.refused(&["move", args[0], args[1]]), err);
    }
    assert!(s.at("todo", "N010-t.md") && s.at("active", "N011-a.md"));

    fs::copy(
        s.tasks().join("widget/todo/N010-t.md"),
        s.tasks().join("widget/done/N010-t.md"),
    )
    .unwrap();
    git(&s.tasks(), &["add", "-A"]);
    git(&s.tasks(), &["commit", "-qm", "dup"]);
    assert_eq!(
        s.refused(&["move", "N010-t", "planned"]),
        "error: N010-t.md is in more than one status: todo done"
    );
}

#[test]
fn project_flag_acts_from_anywhere_and_must_name_a_project() {
    let s = Sandbox::new();
    s.seed_in("proj", "todo", "N001-far.md", "");
    let out = s.run_in(
        &s.root.join("elsewhere"),
        &["move", "--project", "proj", "N001-far", "done"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "--- Moved: proj/N001-far.md todo -> done ---\n"
    );
    assert!(s.tasks().join("proj/done/N001-far.md").is_file());

    s.seed("todo", "N002-here.md", "");
    let err = s.refused(&["move", "N002-here", "done", "--project", "nope"]);
    let dir = s.tasks().join("nope");
    assert_eq!(
        err,
        format!("error: tasks dir not found: {}", dir.display())
    );
    assert!(s.at("todo", "N002-here.md"));
}

// --- reprioritize -------------------------------------------------------------

#[test]
fn reprioritize_rewrites_the_letter_by_filename_or_id() {
    let s = Sandbox::new();
    s.seed("planned", "N007-api.md", "");
    assert_eq!(
        s.ok(&["reprioritize", "N007-api", "h"]),
        "--- widget/N007-api.md -> H007-api.md (planned) ---\n"
    );
    assert!(s.at("planned", "H007-api.md"));
    assert_eq!(s.subject(), "Reprioritize: api N->H");
    assert!(s.pushed());

    s.ok(&["reprioritize", "7", "U"]);
    assert!(s.at("planned", "U007-api.md"));
    s.ok(&["reprioritize", "path/to/U007-api.md", "A"]);
    assert!(s.at("planned", "A007-api.md"));

    let before = s.head();
    assert_eq!(
        s.ok(&["reprioritize", "007", "A"]),
        "widget/A007-api.md already at priority A\n"
    );
    assert_eq!(s.head(), before);
}

#[test]
fn reprioritize_refuses_bad_letters_and_ambiguous_or_closed_tasks() {
    let s = Sandbox::new();
    s.seed("todo", "N001-a.md", "");
    s.seed("active", "H001-b.md", "");
    s.seed("done", "N002-c.md", "");
    s.seed("todo", "N003-d.md", "");
    s.seed("todo", "H003-d.md", "");
    let letter = "error: priority must be a single letter A-Z (see ~/repos/tasks/CLAUDE.md)";
    for bad in ["HH", "3", ""] {
        assert_eq!(s.refused(&["reprioritize", "N001-a", bad]), letter);
    }
    assert_eq!(
        s.refused(&["reprioritize", "1", "U"]),
        "error: 1 matches 2 tasks: N001-a.md H001-b.md"
    );
    assert_eq!(
        s.refused(&["reprioritize", "N002-c", "U"]),
        "error: N002-c not found in todo/, planning/, planned/, active/, or stale/"
    );
    assert_eq!(
        s.refused(&["reprioritize", "N003-d", "H"]),
        "error: H003-d.md already exists in todo/ (duplicate ID?)"
    );
    s.seed("todo", "notes.md", "");
    assert_eq!(
        s.refused(&["reprioritize", "notes", "H"]),
        "error: not a <letter><NNN>-slug.md task file: notes.md"
    );
}

// --- rename -------------------------------------------------------------------

#[test]
fn rename_rewrites_the_slug_by_filename_or_id() {
    let s = Sandbox::new();
    let body = "# A\n\nKeep this text.\n";
    s.seed("planned", "H007-a.md", body);
    assert_eq!(
        s.ok(&["rename", "path/to/H007-a.md", "B!"]),
        "--- widget/H007-a.md -> H007-b.md (planned) ---\n"
    );
    assert!(!s.at("planned", "H007-a.md"));
    assert_eq!(s.body("planned", "H007-b.md"), body);
    assert_eq!(s.subject(), "Rename: a->b");
    assert!(s.pushed());

    assert_eq!(
        s.ok(&["rename", "7", "New (API) title"]),
        "--- widget/H007-b.md -> H007-new-api-title.md (planned) ---\n"
    );
    assert!(!s.at("planned", "H007-b.md"));
    assert_eq!(s.body("planned", "H007-new-api-title.md"), body);
    assert_eq!(s.subject(), "Rename: b->new-api-title");
    assert!(s.pushed());
}

#[test]
fn rename_with_an_unchanged_slug_is_a_no_op() {
    let s = Sandbox::new();
    s.seed("stale", "N001-a.md", "body");
    let before = s.head();
    assert_eq!(
        s.ok(&["rename", "N001-a", "A!"]),
        "widget/N001-a.md already has slug a\n"
    );
    assert_eq!(s.head(), before);
    assert_eq!(s.body("stale", "N001-a.md"), "body");
}

#[test]
fn rename_refuses_an_empty_slug_or_an_existing_target() {
    let s = Sandbox::new();
    s.seed("todo", "N001-a.md", "source");
    s.seed("todo", "N001-b.md", "target");
    for title in ["", "  ", "?!"] {
        assert_eq!(
            s.refused(&["rename", "N001-a", title]),
            "error: title has no alphanumeric characters to slug"
        );
    }
    assert_eq!(
        s.refused(&["rename", "N001-a", "b"]),
        "error: N001-b.md already exists in todo/ (duplicate ID?)"
    );
    assert_eq!(s.body("todo", "N001-a.md"), "source");
    assert_eq!(s.body("todo", "N001-b.md"), "target");
}

#[test]
fn rename_refuses_closed_ambiguous_missing_and_invalid_tasks() {
    let s = Sandbox::new();
    s.seed("todo", "N001-a.md", "");
    s.seed("active", "H001-b.md", "");
    s.seed("done", "N002-c.md", "");
    s.seed("canceled", "N003-d.md", "");
    s.seed("todo", "notes.md", "");

    for task in ["N002-c", "3", "999"] {
        assert_eq!(
            s.refused(&["rename", task, "new"]),
            format!("error: {task} not found in todo/, planning/, planned/, active/, or stale/")
        );
    }
    assert_eq!(
        s.refused(&["rename", "1", "new"]),
        "error: 1 matches 2 tasks: N001-a.md H001-b.md"
    );
    assert_eq!(
        s.refused(&["rename", "notes", "new"]),
        "error: not a <letter><NNN>-slug.md task file: notes.md"
    );
}

// --- create, next-id ----------------------------------------------------------

#[test]
fn create_adds_an_empty_task_named_by_the_title() {
    let s = Sandbox::new();
    assert_eq!(
        s.ok(&["create", "Fix the thing"]),
        "--- Created: widget/N001-fix-the-thing.md ---\n"
    );
    assert_eq!(s.body("todo", "N001-fix-the-thing.md"), "");
    assert_eq!(s.subject(), "Add: fix-the-thing");
    assert!(s.pushed());
    s.ok(&["create", "-p", "H", "Urgent thing"]);
    assert!(s.at("todo", "H002-urgent-thing.md"));
    s.ok(&["create", "-p", "u", "Minor thing"]);
    assert!(s.at("todo", "U003-minor-thing.md"));
    s.ok(&["create", "Fix: the (API)!!"]);
    assert!(s.at("todo", "N004-fix-the-api.md"));
    s.ok(&["create", "these", "are", "loose", "words"]);
    assert!(s.at("todo", "N005-these-are-loose-words.md"));
}

#[test]
fn a_refused_create_writes_nothing_and_takes_no_id() {
    let s = Sandbox::new();
    for (args, err) in [
        (&["create", ""][..], "error: title required"),
        (&["create", "   "], "error: title required"),
        (&["create"], "error: title required"),
        (
            &["create", "-p", "HH", "two-letter prio"],
            "error: priority must be a single letter A-Z",
        ),
        (
            &["create", "-p", "3", "digit prio"],
            "error: priority must be a single letter A-Z",
        ),
        (
            &["create", "!!!"],
            "error: title has no alphanumeric characters to slug",
        ),
    ] {
        assert_eq!(s.refused(args), err);
    }
    assert_eq!(
        fs::read_dir(s.tasks().join("widget/todo")).unwrap().count(),
        0
    );
    s.ok(&["create", "After the failures"]);
    assert!(s.at("todo", "N001-after-the-failures.md"));
}

#[test]
fn create_requires_an_opt_in_to_start_a_project() {
    let s = Sandbox::new();
    let tasks = s.tasks();
    fs::create_dir(tasks.join(".hidden")).unwrap();
    fs::write(tasks.join("notes"), "").unwrap();

    let fresh = s.checkout("fresh", None);
    let before = s.head();
    let out = s.run_in(&fresh, &["create", "typo"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "error: no project 'fresh' under {} (has: proj widget); pass --project NAME, or --new-project to start it\n",
            tasks.display()
        )
    );
    assert!(!tasks.join("fresh").exists());
    assert_eq!(s.head(), before);

    let out = s.run_in(&fresh, &["create", "--new-project", "first"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "--- Created: fresh/N001-first.md ---\n");
    assert!(tasks.join("fresh/todo/N001-first.md").is_file());

    assert_eq!(
        s.refused(&["create", "--project", "nope", "typo"]),
        format!(
            "error: no project 'nope' under {} (has: fresh proj widget); pass --project NAME, or --new-project to start it",
            tasks.display()
        )
    );
    assert!(!tasks.join("nope").exists());
    assert_eq!(
        s.ok(&["create", "--project", "nope", "--new-project", "first"]),
        "--- Created: nope/N001-first.md ---\n"
    );
    assert!(tasks.join("nope/todo/N001-first.md").is_file());
    for project in ["fresh", "nope"] {
        for status in STATUSES {
            assert!(
                tasks.join(project).join(status).is_dir(),
                "{project}/{status}"
            );
        }
    }

    let out = s.run_in(
        &s.root.join("elsewhere"),
        &["create", "--project", "proj", "from afar"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "--- Created: proj/N001-from-afar.md ---\n"
    );
    assert!(tasks.join("proj/todo/N001-from-afar.md").is_file());
    assert_eq!(
        s.ok(&["create", "--project", "proj", "--new-project", "second"]),
        "--- Created: proj/N002-second.md ---\n"
    );
}

#[test]
fn create_names_no_alternatives_when_the_tasks_root_has_none() {
    let s = Sandbox::new();
    let root = s.root.join("empty");
    let check = || {
        let out = s
            .command(&s.root.join("widget"), &["create", "first"])
            .env("TASKS_ROOT", &root)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(
            text(&out.stderr),
            format!(
                "error: no project 'widget' under {}; pass --project NAME, or --new-project to start it\n",
                root.display()
            )
        );
        assert!(!root.join("widget").exists());
    };
    check();
    fs::create_dir(&root).unwrap();
    check();
}

#[test]
fn create_requires_a_plain_name_for_a_new_project() {
    let s = Sandbox::new();
    let tasks = s.tasks();
    let absolute = s.root.join("elsewhere");
    for name in ["", ".", "..", ".hidden", "a/b", absolute.to_str().unwrap()] {
        assert_eq!(
            s.refused(&["create", "--project", name, "--new-project", "first"]),
            format!("error: not a project name: '{name}'")
        );
    }
    for path in [
        tasks.join("todo"),
        s.root.join("todo"),
        tasks.join(".hidden"),
        tasks.join("a"),
        absolute.join("todo"),
    ] {
        assert!(!path.exists(), "{}", path.display());
    }

    // Existing dirs that are no plain name are refused without the flag too.
    for name in [".", "..", absolute.to_str().unwrap()] {
        assert_eq!(
            s.refused(&["create", "--project", name, "first"]),
            format!(
                "error: no project '{name}' under {} (has: proj widget); pass --project NAME, or --new-project to start it",
                tasks.display()
            )
        );
    }
    assert!(!s.root.join("todo").exists());
    assert!(!absolute.join("todo").exists());

    fs::create_dir(tasks.join(".hidden")).unwrap();
    assert_eq!(
        s.ok(&["create", "--project", ".hidden", "--new-project", "first"]),
        "--- Created: .hidden/N001-first.md ---\n"
    );
}

#[test]
fn create_does_not_restart_a_project_removed_by_the_pull() {
    // A leading-dot name is never made, so --new-project cannot restart it either.
    for (name, flags) in [("retired", &[][..]), (".retired", &["--new-project"][..])] {
        let s = Sandbox::new();
        let project = s.tasks().join(name);
        fs::create_dir_all(project.join("todo")).unwrap();
        s.seed_in(name, "todo", "N001-old.md", "");

        git(
            &s.root,
            &["clone", "-q", "-b", "main", "origin.git", "other"],
        );
        let other = s.root.join("other");
        git(&other, &["rm", "-q", &format!("{name}/todo/N001-old.md")]);
        git(
            &other,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=T",
                "commit",
                "-qm",
                "retire project",
            ],
        );
        git(&other, &["push", "-q"]);

        let out = s.run(&[&["create", "--project", name][..], flags, &["first"]].concat());
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(
            text(&out.stderr),
            format!(
                "error: no project '{name}' under {} (has: proj widget); pass --project NAME, or --new-project to start it\n",
                s.tasks().display()
            )
        );
        assert!(!project.exists());
        assert_eq!(s.subject(), "retire project");
    }
}

#[test]
fn create_writes_a_given_body_under_the_title() {
    let s = Sandbox::new();
    assert_eq!(
        s.ok(&[
            "create",
            "-b",
            "\n  Do the thing.\n\nThen the other.  \n\n",
            "Fix:",
            "the (API)"
        ]),
        "--- Created: widget/N001-fix-the-api.md ---\n"
    );
    assert_eq!(
        s.body("todo", "N001-fix-the-api.md"),
        "# Fix: the (API)\n\nDo the thing.\n\nThen the other.\n"
    );
    assert_eq!(s.subject(), "Add: fix-the-api");
    assert!(s.pushed());

    s.ok(&["create", "--body", "# Own heading\n\nText.", "own"]);
    assert_eq!(s.body("todo", "N002-own.md"), "# Own heading\n\nText.\n");
    s.ok(&["create", "-bGlued.", " glued "]);
    assert_eq!(s.body("todo", "N003-glued.md"), "# glued\n\nGlued.\n");
    s.ok(&["create", "-b", "## Context\nx", "sub"]);
    assert_eq!(s.body("todo", "N004-sub.md"), "# sub\n\n## Context\nx\n");

    fs::write(s.root.join("body.md"), "From a file.\n").unwrap();
    s.ok(&["create", "--body-file", "../body.md", "relative"]);
    assert_eq!(
        s.body("todo", "N005-relative.md"),
        "# relative\n\nFrom a file.\n"
    );
    let glued = format!("-F{}", s.root.join("body.md").display());
    s.ok(&["create", &glued, "absolute"]);
    assert_eq!(
        s.body("todo", "N006-absolute.md"),
        "# absolute\n\nFrom a file.\n"
    );
    assert_eq!(
        s.ok_piped(&["create", "-F", "-", "piped"], "From stdin.\n"),
        "--- Created: widget/N007-piped.md ---\n"
    );
    assert_eq!(s.body("todo", "N007-piped.md"), "# piped\n\nFrom stdin.\n");
    s.ok_piped(&["create", "-F", "-", "own piped"], "\n# Own\n\nText.\n");
    assert_eq!(s.body("todo", "N008-own-piped.md"), "# Own\n\nText.\n");
}

#[test]
fn a_blank_or_absent_body_makes_a_reminder_task() {
    let s = Sandbox::new();
    s.ok(&["create", "-b", " \n\t", "blank"]);
    assert_eq!(s.body("todo", "N001-blank.md"), "");
    fs::write(s.root.join("empty.md"), "").unwrap();
    s.ok(&["create", "-F", "../empty.md", "empty file"]);
    assert_eq!(s.body("todo", "N002-empty-file.md"), "");
    s.ok_piped(&["create", "-F", "-", "blank stdin"], "\n\n");
    assert_eq!(s.body("todo", "N003-blank-stdin.md"), "");
    // Stdin is read only for -F -.
    s.ok_piped(&["create", "no flag"], "Not a body.\n");
    assert_eq!(s.body("todo", "N004-no-flag.md"), "");
}

#[test]
fn a_refused_body_writes_nothing_and_takes_no_id() {
    let s = Sandbox::new();
    assert_eq!(
        s.refused(&["create", "-b", "a", "-F", "-", "both"]),
        "taskania: create takes at most one --body or --body-file"
    );
    let err = s.refused(&[
        "create",
        "--project",
        "nope",
        "-F",
        "../missing.md",
        "-p",
        "3",
    ]);
    assert!(
        err.starts_with("error: cannot read ../missing.md: "),
        "{err}"
    );
    assert_eq!(
        s.refused(&["create", "--project", "nope", "-p", "3"]),
        "error: priority must be a single letter A-Z"
    );
    assert_eq!(
        s.refused(&["create", "--project", "nope", "-b", "x"]),
        "error: title required"
    );
    assert_eq!(
        s.refused(&["create", "--project", "nope", "!!!"]),
        "error: title has no alphanumeric characters to slug"
    );
    assert_eq!(
        s.refused(&["create", "--project", "nope", "-b", "x", "t"]),
        format!(
            "error: no project 'nope' under {} (has: proj widget); pass --project NAME, or --new-project to start it",
            s.tasks().display()
        )
    );
    fs::write(s.root.join("binary"), [0xff, 0xfe]).unwrap();
    let err = s.refused(&["create", "-F", "../binary", "binary"]);
    assert!(err.starts_with("error: cannot read ../binary: "), "{err}");
    assert_eq!(
        fs::read_dir(s.tasks().join("widget/todo")).unwrap().count(),
        0
    );
    s.ok(&["create", "-b", "x", "after"]);
    assert!(s.at("todo", "N001-after.md"));
}

#[test]
fn from_writes_the_provenance_line_under_the_heading() {
    let s = Sandbox::new();
    s.seed("done", "N092-origin.md", "");
    s.ok(&["create", "--from", "092", "-b", "Body text.", "Title"]);
    assert_eq!(
        s.body("todo", "N093-title.md"),
        "# Title\n\nDiscovered-from: 092\n\nBody text.\n"
    );
    assert!(s.pushed());

    s.ok(&["create", "--from", "92", "Short id"]);
    assert_eq!(
        s.body("todo", "N094-short-id.md"),
        "# Short id\n\nDiscovered-from: 092\n"
    );
    s.ok(&[
        "create",
        "-b",
        "Depends: 003\n\nBody text.",
        "--from",
        "092",
        "dep",
    ]);
    assert_eq!(
        s.body("todo", "N095-dep.md"),
        "# dep\n\nDepends: 003\nDiscovered-from: 092\n\nBody text.\n"
    );
    s.ok(&[
        "create",
        "-b",
        "# Own\n\nDepends: 003\n\nText.",
        "--from",
        "092",
        "own",
    ]);
    assert_eq!(
        s.body("todo", "N096-own.md"),
        "# Own\n\nDepends: 003\nDiscovered-from: 092\n\nText.\n"
    );
    s.ok(&[
        "create",
        "-b",
        "# Own\nText.\nMore.",
        "--from",
        "092",
        "tight",
    ]);
    assert_eq!(
        s.body("todo", "N097-tight.md"),
        "# Own\n\nDiscovered-from: 092\n\nText.\nMore.\n"
    );
    s.ok(&[
        "create",
        "-b",
        "Depends: 003\nText.",
        "--from",
        "092",
        "dep tight",
    ]);
    assert_eq!(
        s.body("todo", "N098-dep-tight.md"),
        "# dep tight\n\nDepends: 003\nDiscovered-from: 092\n\nText.\n"
    );
    s.ok(&["create", "-b", "# Own", "--from", "092", "heading only"]);
    assert_eq!(
        s.body("todo", "N099-heading-only.md"),
        "# Own\n\nDiscovered-from: 092\n"
    );
    s.ok(&["create", "-b", " \n", "--from", "092", "blank"]);
    assert_eq!(
        s.body("todo", "N100-blank.md"),
        "# blank\n\nDiscovered-from: 092\n"
    );
    s.ok_piped(
        &["create", "-F", "-", "--from", "092", "piped"],
        "From stdin.\n",
    );
    assert_eq!(
        s.body("todo", "N101-piped.md"),
        "# piped\n\nDiscovered-from: 092\n\nFrom stdin.\n"
    );
}

#[test]
fn from_names_a_task_in_another_project_by_its_project() {
    let s = Sandbox::new();
    s.seed_in("proj", "canceled", "U005-origin.md", "");
    s.seed("todo", "N001-x.md", "");
    s.ok(&["create", "--from", "proj/005", "here"]);
    assert_eq!(
        s.body("todo", "N002-here.md"),
        "# here\n\nDiscovered-from: proj/005\n"
    );
    s.ok(&[
        "create",
        "--project",
        "proj",
        "--from",
        "widget/001",
        "there",
    ]);
    assert_eq!(
        fs::read_to_string(s.tasks().join("proj/todo/N006-there.md")).unwrap(),
        "# there\n\nDiscovered-from: widget/001\n"
    );
    // Qualified with the target project itself, the line keeps the bare id.
    s.ok(&["create", "--from", "widget/1", "self"]);
    assert_eq!(
        s.body("todo", "N003-self.md"),
        "# self\n\nDiscovered-from: 001\n"
    );
}

#[test]
fn a_refused_from_writes_nothing_and_takes_no_id() {
    let s = Sandbox::new();
    s.seed("todo", "N007-origin.md", "");
    s.seed("done", "N008-twin.md", "");
    s.seed("canceled", "N008-twin-again.md", "");
    fs::create_dir_all(s.tasks().join(".hidden/todo")).unwrap();
    s.seed_in(".hidden", "todo", "N005-x.md", "");
    let todo = fs::read_dir(s.tasks().join("widget/todo")).unwrap().count();
    for bad in [
        "",
        "x",
        "1234",
        "N007",
        "-1",
        "/005",
        "proj/",
        "../x/005",
        "a/b/005",
        ".hidden/005",
        "./005",
    ] {
        assert_eq!(
            s.refused(&["create", "--from", bad, "t"]),
            format!("error: --from takes [PROJECT/]ID, ID one to three digits: '{bad}'")
        );
    }
    assert_eq!(
        s.refused(&["create", "--from", "042", "t"]),
        "error: --from: no task 042 in widget"
    );
    assert_eq!(
        s.refused(&["create", "--from", "proj/7", "t"]),
        "error: --from: no task 007 in proj"
    );
    assert_eq!(
        s.refused(&["create", "--from", "nope/7", "t"]),
        format!(
            "error: --from: no project 'nope' under {}",
            s.tasks().display()
        )
    );
    assert_eq!(
        s.refused(&["create", "--from", "8", "t"]),
        "error: --from: 008 matches 2 tasks in widget: N008-twin-again.md N008-twin.md"
    );
    assert_eq!(
        s.refused(&["create", "--from", "7", "--from", "7", "t"]),
        "taskania: create takes at most one --from"
    );
    // A new project holds no origin, and is not started for a missing one.
    assert_eq!(
        s.refused(&[
            "create",
            "--project",
            "fresh",
            "--new-project",
            "--from",
            "7",
            "t"
        ]),
        "error: --from: no project 'fresh' under ".to_string() + &s.tasks().display().to_string()
    );
    assert!(!s.tasks().join("fresh").exists());
    assert_eq!(
        fs::read_dir(s.tasks().join("widget/todo")).unwrap().count(),
        todo
    );
    s.ok(&["create", "--from", "7", "after"]);
    assert!(s.at("todo", "N009-after.md"));
}

#[test]
fn next_id_is_one_past_the_highest_in_any_status() {
    let s = Sandbox::new();
    assert_eq!(s.ok(&["next-id"]), "001\n");
    s.seed("done", "H041-old.md", "");
    s.seed("todo", "N007-a.md", "");
    s.seed("todo", "notes.md", "");
    assert_eq!(s.ok(&["next-id"]), "042\n");
    assert_eq!(s.ok(&["next-id", "--project", "proj"]), "001\n");
}

// --- edit ---------------------------------------------------------------------

/// Run `edit` in `widget` with `editor` as $VISUAL: stdout, or stderr when it
/// failed.
fn edit(s: &Sandbox, editor: &str, task: &str) -> Result<String, String> {
    let out = s
        .command(&s.root.join("widget"), &["edit", task])
        .env("VISUAL", editor)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if out.status.success() {
        Ok(text(&out.stdout))
    } else {
        Err(text(&out.stderr).trim_end().to_string())
    }
}

/// An editor that appends a line.
const APPEND: &str = "sh -c 'echo edited >> \"$1\"' sh";

#[test]
fn edit_commits_what_the_editor_changed_in_any_status() {
    let s = Sandbox::new();
    s.seed("active", "N007-api.md", "# Api\n");
    s.seed("done", "N008-old.md", "# Old\n");
    assert_eq!(
        edit(&s, APPEND, "7"),
        Ok("--- Edited: widget/N007-api.md ---\n".into())
    );
    assert_eq!(s.body("active", "N007-api.md"), "# Api\nedited\n");
    assert_eq!(s.subject(), "Edit: api");
    assert!(s.pushed());

    assert_eq!(
        edit(&s, APPEND, "N008-old"),
        Ok("--- Edited: widget/N008-old.md ---\n".into())
    );
    assert_eq!(s.subject(), "Edit: old");
    assert!(s.pushed());
}

#[test]
fn an_edit_that_changes_nothing_commits_nothing() {
    let s = Sandbox::new();
    s.seed("active", "N007-api.md", "# Api\n");
    let before = s.head();
    assert_eq!(
        edit(&s, "true", "007"),
        Ok("widget/N007-api.md unchanged\n".into())
    );
    assert_eq!(s.head(), before);
}

#[test]
fn edit_falls_back_to_editor_and_needs_one() {
    let s = Sandbox::new();
    s.seed("active", "N007-api.md", "");
    let out = s
        .command(&s.root.join("widget"), &["edit", "7"])
        .env("VISUAL", "")
        .env("EDITOR", APPEND)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(s.body("active", "N007-api.md"), "edited\n");

    let err = s.refused(&["edit", "7"]);
    assert!(err.starts_with("error: no editor: set $VISUAL"), "{err}");
}

#[test]
fn edit_refuses_a_missing_or_ambiguous_task_before_the_editor_runs() {
    let s = Sandbox::new();
    s.seed("todo", "N001-a.md", "");
    s.seed("done", "H001-b.md", "");
    let before = s.head();
    let ran = s.root.join("ran");
    let editor = format!("touch '{}'; true", ran.display());
    assert_eq!(
        edit(&s, &editor, "9"),
        Err("error: 9 not found in any status".into())
    );
    assert_eq!(
        edit(&s, &editor, "1"),
        Err("error: 1 matches 2 tasks: N001-a.md H001-b.md".into())
    );
    assert!(!ran.exists());
    assert_eq!(s.head(), before);
}

#[test]
fn edit_commits_nothing_when_the_task_moved_or_the_editor_failed() {
    let s = Sandbox::new();
    s.seed("active", "N007-api.md", "# Api\n");
    let before = s.head();
    assert_eq!(
        edit(&s, "false", "7"),
        Err("error: false exited with exit status: 1".into())
    );
    let done = s.tasks().join("widget/done");
    let mv = format!("sh -c 'mv \"$1\" \"{}\"' sh", done.display());
    assert_eq!(
        edit(&s, &mv, "7"),
        Err("error: N007-api moved while open: edit not committed".into())
    );
    assert_eq!(s.head(), before);
}

// --- commit -------------------------------------------------------------------

#[test]
fn commit_commits_everything_under_the_root_and_pushes() {
    let s = Sandbox::new();
    s.seed("todo", "N001-x.md", "");
    fs::write(s.tasks().join("widget/todo/N001-x.md"), "edited\n").unwrap();
    fs::write(s.tasks().join("proj/todo/N002-y.md"), "new\n").unwrap();
    let out = s.run_in(&s.root.join("elsewhere"), &["commit", "Edit: x"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(s.subject(), "Edit: x");
    assert!(s.pushed());
    assert_eq!(git(&s.tasks(), &["status", "--porcelain"]), "");

    let err = s.refused(&["commit", "nothing"]);
    assert!(err.contains("nothing to commit"), "{err}");
}

#[test]
fn a_change_pulls_what_another_clone_pushed() {
    let s = Sandbox::new();
    let other = s.root.join("other");
    git(
        &s.root,
        &["clone", "-q", "-b", "main", "origin.git", "other"],
    );
    git(&other, &["config", "user.email", "o@o"]);
    git(&other, &["config", "user.name", "O"]);
    // Git keeps no empty directory: the clone has no status dirs.
    fs::create_dir_all(other.join("widget/todo")).unwrap();
    fs::write(other.join("widget/todo/N001-remote.md"), "").unwrap();
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-qm", "remote"]);
    git(&other, &["push", "-q"]);

    s.ok(&["move", "N001-remote", "done"]);
    assert!(s.at("done", "N001-remote.md"));
    assert!(s.pushed());
}

#[test]
fn from_finds_an_origin_that_arrives_with_the_pull() {
    let s = Sandbox::new();
    let other = s.root.join("other");
    git(
        &s.root,
        &["clone", "-q", "-b", "main", "origin.git", "other"],
    );
    git(&other, &["config", "user.email", "o@o"]);
    git(&other, &["config", "user.name", "O"]);
    fs::create_dir_all(other.join("widget/done")).unwrap();
    fs::write(other.join("widget/done/N005-remote.md"), "").unwrap();
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-qm", "remote"]);
    git(&other, &["push", "-q"]);

    s.ok(&["create", "--from", "5", "found"]);
    assert_eq!(
        s.body("todo", "N006-found.md"),
        "# found\n\nDiscovered-from: 005\n"
    );
    assert!(s.pushed());
}

// --- several processes in one checkout ----------------------------------------

#[test]
fn verbs_started_together_all_land() {
    let s = Sandbox::new();
    let names: Vec<String> = (1..=8).map(|n| format!("N00{n}-t{n}")).collect();
    for name in &names {
        s.seed("todo", &format!("{name}.md"), &format!("# {name}\n"));
    }
    let runs: Vec<Child> = names.iter().map(|n| s.start(&["claim", n])).collect();
    for (name, run) in names.iter().zip(runs) {
        let out = finish(run);
        assert!(out.status.success(), "{name}: {}", text(&out.stderr));
        assert_eq!(
            text(&out.stdout),
            format!("--- Claimed: widget/{name}.md ---\n\n# {name}\n")
        );
    }
    let log = git(&s.tasks(), &["log", "-8", "--format=%s"]);
    let mut subjects: Vec<&str> = log.lines().collect();
    subjects.sort();
    let expected: Vec<String> = (1..=8).map(|n| format!("Claim: t{n}")).collect();
    assert_eq!(subjects, expected);
    assert!(s.pushed());
    assert_eq!(git(&s.tasks(), &["status", "--porcelain"]), "");
}

#[test]
fn all_but_a_refused_change_wait_for_a_verb_mid_publish() {
    let s = Sandbox::new();
    s.seed("todo", "N001-x.md", "");
    let head = s.head();
    let lock = s.hold_lock();
    let mut runs = [&["claim", "N001-x"][..], &["next-id"]].map(|args| s.start(args));
    thread::sleep(Duration::from_millis(700));
    for run in &mut runs {
        assert!(run.try_wait().unwrap().is_none(), "did not wait");
    }
    assert!(s.at("todo", "N001-x.md"));
    assert_eq!(s.head(), head);
    let refused = finish(s.start(&["create", "-p", "1", "one"]));
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        text(&refused.stderr),
        "error: priority must be a single letter A-Z\n"
    );

    drop(lock);
    let [claim, next_id] = runs.map(finish);
    assert_eq!(text(&claim.stdout), "--- Claimed: widget/N001-x.md ---\n\n");
    assert_eq!(text(&next_id.stdout), "002\n");
    assert_eq!(text(&next_id.stderr), "");
    assert!(s.pushed());
}

#[test]
fn an_unusable_lock_fails_before_anything_moves() {
    let s = Sandbox::new();
    s.seed("todo", "N001-x.md", "");
    fs::create_dir(s.tasks().join(".git/taskania.lock")).unwrap();
    for args in [&["claim", "N001-x"][..], &["next-id"]] {
        let err = s.refused(args);
        assert!(err.starts_with("error: cannot lock "), "{err}");
        assert!(s.at("todo", "N001-x.md"));
    }
}

#[test]
fn a_rebase_opened_by_hand_is_left_alone() {
    rebase_by_hand("--merge", "rebase-merge");
    rebase_by_hand("--apply", "rebase-apply");
}

fn rebase_by_hand(backend: &str, state_dir: &str) {
    let s = Sandbox::new();
    s.seed("todo", "N001-x.md", "base\n");
    let tasks = s.tasks();
    let file = tasks.join("widget/todo/N001-x.md");
    git(&tasks, &["checkout", "-qb", "side"]);
    fs::write(&file, "side\n").unwrap();
    git(&tasks, &["commit", "-qam", "side"]);
    git(&tasks, &["checkout", "-q", "main"]);
    fs::write(&file, "main\n").unwrap();
    git(&tasks, &["commit", "-qam", "main"]);
    let rebase = Command::new("git")
        .args(["rebase", backend, "side"])
        .current_dir(&tasks)
        .output()
        .unwrap();
    assert!(!rebase.status.success(), "the rebase conflicts");
    fs::write(&file, "resolved\n").unwrap();

    for args in [&["claim", "N001-x"][..], &["next-id"]] {
        let err = s.refused(args);
        assert!(err.starts_with("error: a rebase is in progress"), "{err}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "resolved\n");
        assert!(tasks.join(".git").join(state_dir).is_dir());
    }

    git(&tasks, &["add", "-A"]);
    git(&tasks, &["-c", "core.editor=true", "rebase", "--continue"]);
    s.ok(&["claim", "N001-x"]);
    assert_eq!(s.body("planning", "N001-x.md"), "resolved\n");
    assert!(s.pushed());
}
