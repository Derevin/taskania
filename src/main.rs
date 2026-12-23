//! Taskania, the task tool: verbs that list and change tasks, and a dashboard
//! (`--watch`) showing one or two projects' queues live, with a cursor to edit,
//! create, move, reprioritize and rename tasks.

mod app;
mod args;
mod cli;
mod clock;
mod engine;
mod git;
mod listing;
mod project;
mod tasks;
#[cfg(test)]
mod testutil;
mod ui;
mod watch;

use std::collections::VecDeque;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::Rect;

use app::{App, Config, Effect, Job, ListOpts};
use args::Parsed;
use clock::Date;
use engine::Engine;
use tasks::{Progress, Tasks};

/// How often the dashboard checks for changed task files.
const POLL: Duration = Duration::from_secs(2);

/// Where Taskania looks: the tasks root, the cwd a project is resolved from,
/// and the conf mapping checkout names to projects. Then the editor it opens
/// tasks in, when one is set.
pub struct Ctx {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub projects_conf: PathBuf,
    pub editor: Option<String>,
}

impl Ctx {
    fn from_env() -> Ctx {
        Ctx::from_vars(|name| std::env::var(name).ok(), logical_cwd())
    }

    /// An empty variable counts as unset.
    fn from_vars(var: impl Fn(&str) -> Option<String>, cwd: PathBuf) -> Ctx {
        let text = |name| var(name).filter(|v| !v.is_empty());
        let var = |name| text(name).map(PathBuf::from);
        let home = || var("HOME").unwrap_or_default();
        let root = var("TASKS_ROOT").unwrap_or_else(|| home().join("repos/tasks"));
        let projects_conf = var("TASKANIA_PROJECTS_CONF").unwrap_or_else(|| {
            var("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home().join(".config"))
                .join("taskania/projects.conf")
        });
        Ctx {
            root,
            cwd,
            projects_conf,
            editor: text("VISUAL").or_else(|| text("EDITOR")),
        }
    }

    pub fn cwd_project(&self) -> Result<String, String> {
        project::resolve(&self.cwd, &self.projects_conf)
    }

    pub fn tasks(&self) -> Tasks {
        Tasks::new(self.root.clone())
    }
}

fn main() -> ExitCode {
    let parsed = match args::parse(std::env::args().skip(1)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("taskania: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ctx = Ctx::from_env();
    let result = match parsed {
        Parsed::Help(text) => Ok(format!("{text}\n")),
        Parsed::Run { project, verb } => cli::run(&ctx, project, verb),
        Parsed::Watch { with } => dashboard(&ctx, with).map(|()| String::new()),
    };
    match result {
        Ok(out) => {
            // A reader that stopped early (`| head`) is no failure.
            let _ = io::stdout().write_all(out.as_bytes());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The cwd as the shell spells it, symlinks kept, when `PWD` still names it.
fn logical_cwd() -> PathBuf {
    let real = std::env::current_dir().unwrap_or_default();
    match env_nonempty("PWD").map(PathBuf::from) {
        Some(pwd)
            if pwd.is_absolute() && fs::canonicalize(&pwd).ok() == fs::canonicalize(&real).ok() =>
        {
            pwd
        }
        _ => real,
    }
}

fn dashboard(ctx: &Ctx, with: Option<String>) -> Result<(), String> {
    let app = open(ctx, with)?;
    if !io::stdout().is_terminal() {
        return Err("error: stdout is not a terminal".into());
    }
    let terminal = ratatui::try_init().map_err(|e| {
        ratatui::restore();
        format!("error: cannot take over the terminal: {e}")
    })?;
    let result = live(terminal, app, Engine::new(ctx.tasks()));
    ratatui::restore();
    result.map_err(|e| format!("error: {e}"))
}

/// The dashboard over the cwd's project, `with` beside it.
fn open(ctx: &Ctx, with: Option<String>) -> Result<App, String> {
    let tasks = ctx.tasks();
    let primary = ctx.cwd_project()?;
    tasks.project_dir(&primary)?;
    // Naming the primary again collapses to one column, so a caller can pass
    // --with unconditionally.
    let second = with.filter(|w| *w != primary);
    if let Some(w) = &second {
        tasks.project_dir(w)?;
    }
    let mut app = App::new(
        Config {
            primary,
            second,
            tasks_root: ctx.root.clone(),
            opts: ListOpts::default(),
            editor: ctx.editor.clone(),
        },
        Instant::now(),
    );
    app.relist();
    Ok(app)
}

/// What the worker sends back. One channel keeps the order: a batch's
/// progress, then its results.
enum Back {
    Progress(Progress),
    Done(Job, Result<String, String>),
}

/// Run changes off the UI thread in the order they were made, a batch at a
/// time: whatever waits when the worker comes free. Changes arriving during a
/// batch form the next one.
fn work(engine: &Engine, jobs: &mpsc::Receiver<Job>, back: &mpsc::Sender<Back>) {
    while let Ok(first) = jobs.recv() {
        let mut batch = vec![first];
        batch.extend(jobs.try_iter());
        let report = |p| {
            let _ = back.send(Back::Progress(p));
        };
        let results = engine.run(batch.iter().map(|j| &j.call), &report);
        for (job, result) in batch.into_iter().zip(results) {
            if back.send(Back::Done(job, result)).is_err() {
                return;
            }
        }
    }
}

fn live(mut terminal: DefaultTerminal, mut app: App, engine: Engine) -> io::Result<()> {
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (back_tx, back_rx) = mpsc::channel();
    let runner = engine.clone();
    let worker = thread::spawn(move || work(&runner, &job_rx, &back_tx));

    let result = run_loop(&mut terminal, &mut app, &engine, &job_tx, &back_rx);

    // A change already queued finishes, also when the loop failed: one cut off
    // between its commit and its push would leave the tasks repo out of step
    // with its remote.
    drop(job_tx);
    if app.in_flight > 0 {
        ratatui::restore();
        eprintln!("taskania: finishing {} queued change(s)…", app.in_flight);
    }
    let _ = worker.join();
    result
}

fn run_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    engine: &Engine,
    job_tx: &mpsc::Sender<Job>,
    back_rx: &mpsc::Receiver<Back>,
) -> io::Result<()> {
    let dirs = app.project_dirs();
    let mut sig = watch::signature(&dirs);
    let mut next_poll = Instant::now() + POLL;
    loop {
        app.today = Date::today();
        terminal.draw(|f| {
            if let Some(pos) = ui::render(f.area(), f.buffer_mut(), app) {
                f.set_cursor_position(pos);
            }
        })?;

        // Wake for the next poll, for the cursor's timeout, and often while a
        // job runs, so its result shows as soon as it lands.
        let mut wait = next_poll
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(1));
        if app.in_flight > 0 {
            wait = wait.min(Duration::from_millis(100));
        }
        let mut effects = VecDeque::new();
        // A resize needs no handling: the next draw fits the new size.
        if event::poll(wait)?
            && let Event::Key(key) = event::read()?
        {
            effects.extend(app.on_key(key, Instant::now()));
        }
        while let Ok(back) = back_rx.try_recv() {
            match back {
                Back::Progress(p) => app.on_progress(p),
                Back::Done(job, result) => {
                    effects.extend(app.on_job_done(job, result, Instant::now()));
                }
            }
        }

        let mut changed = false;
        while let Some(effect) = effects.pop_front() {
            match effect {
                Effect::Quit => return Ok(()),
                Effect::Relist => changed = true,
                Effect::Run(job) => {
                    if let Err(mpsc::SendError(job)) = job_tx.send(job) {
                        let err = Err("job runner stopped".to_string());
                        effects.extend(app.on_job_done(job, err, Instant::now()));
                    }
                }
                Effect::Edit(edit) => {
                    let status = suspended(terminal, || engine.edit(&edit.editor, &edit.path))?;
                    effects.extend(app.after_edit(edit, status, Instant::now()));
                }
            }
        }

        let now = Instant::now();
        app.tick(now);
        if now >= next_poll {
            next_poll = now + POLL;
            changed |= watch::signature(&dirs) != sig;
        }
        if changed {
            // Signature first: a change landing during the listing shows up
            // as a difference at the next poll rather than being missed.
            sig = watch::signature(&dirs);
            app.relist();
        }
    }
}

/// Hand the terminal to `f` (the editor), then take it back.
fn suspended<T>(terminal: &mut DefaultTerminal, f: impl FnOnce() -> T) -> io::Result<T> {
    terminal.show_cursor()?;
    ratatui::try_restore()?;
    let out = f();
    terminal::enable_raw_mode()?;
    execute!(io::stdout(), terminal::EnterAlternateScreen)?;
    // A resize clears and repaints everything on the next draw. Terminal::clear
    // would too, but it first asks the terminal where its cursor is, and a
    // terminal that never answers fails the whole app.
    let size = terminal.size()?;
    terminal.resize(Rect::new(0, 0, size.width, size.height))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TasksRepo, TempDir, check, checkout, create, put};

    /// A tasks root holding `proj` and `widget`, and a checkout of `proj`.
    fn ctx(tmp: &TempDir) -> Ctx {
        let root = tmp.path().join("tasks");
        put(&root, "proj", "todo", "H003-fix-sensor-bug.md", "");
        put(&root, "widget", "todo", "N001-tweak-conf.md", "");
        Ctx {
            projects_conf: root.join("projects.conf"),
            root,
            cwd: checkout(tmp.path().join("Proj-hlab-012-x")),
            editor: None,
        }
    }

    #[test]
    fn the_dashboard_opens_on_the_cwds_project_with_the_second_beside_it() {
        let tmp = TempDir::new();
        let app = open(&ctx(&tmp), Some("widget".into())).unwrap();
        let listed = |c: &app::Column| (c.project.clone(), c.rows[1].text.clone());
        assert_eq!(
            app.columns.iter().map(listed).collect::<Vec<_>>(),
            [
                ("proj".into(), "  H003 fix-sensor-bug".into()),
                ("widget".into(), "  N001 tweak-conf".into()),
            ]
        );
    }

    #[test]
    fn the_projects_conf_defaults_to_the_xdg_config_dir() {
        let home = ("HOME", "/h");
        let xdg = ("XDG_CONFIG_HOME", "/x");
        let cases = [
            (vec![home], "/h/.config/taskania/projects.conf"),
            (
                vec![home, ("XDG_CONFIG_HOME", "")],
                "/h/.config/taskania/projects.conf",
            ),
            (vec![home, xdg], "/x/taskania/projects.conf"),
            (
                vec![home, xdg, ("TASKANIA_PROJECTS_CONF", "/p.conf")],
                "/p.conf",
            ),
        ];
        check(
            cases.map(|(vars, conf)| (vars, PathBuf::from(conf))),
            |vars| {
                let var = |name: &str| {
                    let var = vars.iter().find(|(k, _)| *k == name);
                    var.map(|(_, v)| v.to_string())
                };
                Ctx::from_vars(var, PathBuf::new()).projects_conf
            },
        );
    }

    #[test]
    fn naming_the_primary_again_is_one_column() {
        let tmp = TempDir::new();
        let app = open(&ctx(&tmp), Some("proj".into())).unwrap();
        assert_eq!(app.columns.len(), 1);
    }

    #[test]
    fn the_dashboard_needs_its_projects() {
        let tmp = TempDir::new();
        let mut c = ctx(&tmp);
        let missing = |name| {
            format!(
                "error: tasks dir not found: {}",
                c.root.join(name).display()
            )
        };
        let (nope, gadget) = (missing("nope"), missing("gadget"));
        let err = |c: &Ctx, with: Option<&str>| open(c, with.map(String::from)).err().unwrap();
        assert_eq!(err(&c, Some("nope")), nope);
        fs::write(&c.projects_conf, "Proj = gadget\n").unwrap();
        assert_eq!(err(&c, None), gadget);
        c.cwd = tmp.path().to_path_buf();
        assert_eq!(err(&c, None), "error: not in a git repo");
    }

    #[test]
    fn what_waits_is_one_batch_its_progress_before_its_results() {
        let r = TasksRepo::new(&["proj"]);
        r.count_pushes();
        let (job_tx, job_rx) = mpsc::channel();
        let (back_tx, back_rx) = mpsc::channel();
        for title in ["one", "two"] {
            let job = Job {
                call: create("proj", 'N', title, ""),
                col: 0,
                key: None,
                done: String::new(),
            };
            job_tx.send(job).unwrap();
        }
        drop(job_tx);
        work(&r.engine(), &job_rx, &back_tx);
        drop(back_tx);
        let got: Vec<String> = back_rx
            .iter()
            .map(|back| match back {
                Back::Progress(p) => format!("{}/{}", p.done, p.total),
                Back::Done(_, result) => result.unwrap(),
            })
            .collect();
        // A pull, an add and a commit for each, a pull and a push.
        let mut want: Vec<String> = (0..=7).map(|n| format!("{n}/7")).collect();
        for name in ["N001-one", "N002-two"] {
            want.push(format!("--- Created: proj/{name}.md ---\n"));
        }
        assert_eq!(got, want);
        assert_eq!(r.pushes(), 1);
    }
}
