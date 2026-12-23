//! Fixtures shared by the unit tests: temp dirs, a tasks repo with a remote,
//! and an app over task files on disk.

use std::fmt::Debug;
use std::fs;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::CellWidth;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::{App, Config, Effect, Form, Job, ListOpts, Mode};
use crate::clock::Date;
use crate::engine::{Call, Engine};
use crate::tasks::Tasks;
use crate::ui;

/// A directory removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("taskania-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Write an executable script through a child process, so this one never
/// holds it open for writing. A test thread forking meanwhile would carry that
/// descriptor into its child, and running the script would then fail with
/// "Text file busy".
pub fn write_script(path: &Path, content: &str) {
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(
        child.wait().unwrap().success(),
        "cannot write {}",
        path.display()
    );
}

pub fn git(dir: &Path, args: &[&str]) -> String {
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

/// An empty git checkout at `dir`, its parents made too.
pub fn checkout(dir: PathBuf) -> PathBuf {
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    dir
}

/// A tasks repo cloned from a bare origin, every project with all its status
/// directories.
pub struct TasksRepo {
    tmp: TempDir,
}

impl TasksRepo {
    pub fn new(projects: &[&str]) -> TasksRepo {
        let tmp = TempDir::new();
        let origin = tmp.path().join("origin.git");
        git(
            tmp.path(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        git(
            tmp.path(),
            &["clone", "-q", origin.to_str().unwrap(), "tasks"],
        );
        let r = TasksRepo { tmp };
        let root = r.root();
        git(&root, &["config", "user.email", "t@t"]);
        git(&root, &["config", "user.name", "T"]);
        for p in projects {
            for s in crate::listing::Status::ALL {
                fs::create_dir_all(root.join(p).join(s.dir())).unwrap();
            }
        }
        fs::write(root.join("README.md"), "tasks\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        git(&root, &["branch", "-M", "main"]);
        git(&root, &["push", "-qu", "origin", "main"]);
        r
    }

    pub fn root(&self) -> PathBuf {
        self.tmp.path().join("tasks")
    }

    pub fn tasks(&self) -> Tasks {
        Tasks::new(self.root())
    }

    pub fn engine(&self) -> Engine {
        Engine::new(self.tasks())
    }

    pub fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root().join(file)).unwrap()
    }

    /// A task file, committed and pushed.
    pub fn seed(&self, project: &str, status: &str, file: &str, body: &str) {
        fs::write(self.root().join(project).join(status).join(file), body).unwrap();
        git(&self.root(), &["add", "-A"]);
        git(&self.root(), &["commit", "-qm", &format!("seed {file}")]);
        git(&self.root(), &["push", "-q"]);
    }

    /// Push `body` as `file`, a path under the root, from another clone.
    pub fn push_elsewhere(&self, file: &str, body: &str) {
        let other = self.tmp.path().join("other");
        git(
            self.tmp.path(),
            &["clone", "-q", "-b", "main", "origin.git", "other"],
        );
        git(&other, &["config", "user.email", "o@o"]);
        git(&other, &["config", "user.name", "O"]);
        let path = other.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-qm", "elsewhere"]);
        git(&other, &["push", "-q"]);
    }

    pub fn at(&self, project: &str, status: &str, file: &str) -> bool {
        self.root().join(project).join(status).join(file).is_file()
    }

    pub fn subject(&self) -> String {
        git(&self.root(), &["log", "-1", "--format=%s"])
    }

    pub fn pushed(&self) -> bool {
        git(&self.root(), &["rev-parse", "HEAD"])
            == git(&self.root(), &["rev-parse", "origin/main"])
    }

    /// The last `n` commit subjects, newest first.
    pub fn subjects(&self, n: usize) -> Vec<String> {
        let n = format!("-{n}");
        let log = git(&self.root(), &["log", &n, "--format=%s"]);
        log.lines().map(String::from).collect()
    }

    /// Have origin count the pushes it receives from now on.
    pub fn count_pushes(&self) {
        self.hook("post-receive", "echo >> ../pushes");
    }

    pub fn pushes(&self) -> usize {
        let log = self.tmp.path().join("pushes");
        fs::read_to_string(log).map_or(0, |s| s.lines().count())
    }

    /// Have origin refuse every push from now on.
    pub fn refuse_pushes(&self) {
        self.hook("pre-receive", "echo refused >&2; exit 1");
    }

    fn hook(&self, name: &str, body: &str) {
        let path = self.tmp.path().join("origin.git/hooks").join(name);
        write_script(&path, &format!("#!/bin/sh\n{body}\n"));
    }
}

/// The day the app fixture takes for today, a Monday.
pub const TODAY: Date = Date {
    year: 2026,
    month: 11,
    day: 16,
};

/// What the app fixture's primary lists: an open queue, a blank line, the
/// done tail.
pub const PROJ: &str = "\
ACTIVE (1)
  H010 busy
TODO (3)
  N001 alpha
  N002 beta
  N003 gamma

DONE (1)
  N050 shipped";

pub const WIDGET: &str = "\
TODO (2)
  N007 left-pad
  N008 right-pad";

/// Put a task file in the fixture's tasks root.
pub fn put(root: &Path, project: &str, status: &str, file: &str, body: &str) {
    let dir = root.join(project).join(status);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(file), body).unwrap();
}

/// [`put`], the file last touched `days_ago`.
pub fn put_aged(root: &Path, project: &str, status: &str, file: &str, body: &str, days_ago: u64) {
    put(root, project, status, file, body);
    let path = root.join(project).join(status).join(file);
    let touched = SystemTime::now() - Duration::from_secs(days_ago * 86_400);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(touched).unwrap();
}

/// An app over task files listing as PROJ, and as WIDGET beside it when
/// `second`. The files go away with the returned dir.
pub fn app(second: bool) -> (App, TempDir) {
    let tmp = TempDir::new();
    for (project, status, file, body) in [
        ("proj", "active", "H010-busy.md", "# Busy\n\nbody\n"),
        ("proj", "todo", "N001-alpha.md", "# Alpha\n\nfirst line\n"),
        ("proj", "todo", "N002-beta.md", ""),
        ("proj", "todo", "N003-gamma.md", "# Gamma\n"),
        ("proj", "done", "N050-shipped.md", "# Shipped\n"),
        ("widget", "todo", "N007-left-pad.md", "# Pad\n"),
        ("widget", "todo", "N008-right-pad.md", "# Right\n"),
    ] {
        put(tmp.path(), project, status, file, body);
    }
    let cfg = Config {
        primary: "proj".into(),
        second: second.then(|| "widget".into()),
        tasks_root: tmp.path().to_path_buf(),
        opts: ListOpts::default(),
        editor: Some("micro".into()),
    };
    let mut a = App::new(cfg, Instant::now());
    a.today = TODAY;
    a.relist();
    (a, tmp)
}

/// [`app`] with the cursor on the task `name`, "N001".
#[track_caller]
pub fn app_on(second: bool, name: &str) -> (App, TempDir) {
    let (mut a, tmp) = app(second);
    cursor_to(&mut a, name);
    (a, tmp)
}

/// Move a hidden cursor to the fixture's task `name` by its keys.
#[track_caller]
pub fn cursor_to(a: &mut App, name: &str) {
    let nth = |list: &str| {
        let mut tasks = list.lines().filter_map(|l| l.strip_prefix("  "));
        tasks.position(|l| l.starts_with(name))
    };
    match (nth(PROJ), nth(WIDGET)) {
        (Some(n), _) => keys(a, &"↓".repeat(n + 1)),
        (None, Some(n)) => keys(a, &format!("→{}", "↓".repeat(n))),
        (None, None) => panic!("no {name} in the fixture"),
    };
    let on = a.cursor_task().map(|(_, task)| task.name());
    assert_eq!(on.as_deref(), Some(name));
}

/// Press the keys `text` spells and return all their effects. A character is
/// its own key; `↑↓←→⏎`, `⎋` Esc, `⇥⇤` Tab and BackTab, `⇱⇲` Home and End,
/// `⌫⌦` Backspace and Delete are theirs. `⌃` or `⌥` holds Ctrl or Alt for the
/// next key. Any other arrow or technical symbol panics.
pub fn keys(a: &mut App, text: &str) -> Vec<Effect> {
    keys_at(a, text, Instant::now())
}

/// [`keys`], all pressed at `now`.
pub fn keys_at(a: &mut App, text: &str, now: Instant) -> Vec<Effect> {
    let mut effects = vec![];
    let mut held = KeyModifiers::NONE;
    for c in text.chars() {
        let code = match c {
            '⌃' => {
                held |= KeyModifiers::CONTROL;
                continue;
            }
            '⌥' => {
                held |= KeyModifiers::ALT;
                continue;
            }
            '↑' => KeyCode::Up,
            '↓' => KeyCode::Down,
            '←' => KeyCode::Left,
            '→' => KeyCode::Right,
            '⏎' => KeyCode::Enter,
            '⎋' => KeyCode::Esc,
            '⇥' => KeyCode::Tab,
            '⇤' => KeyCode::BackTab,
            '⇱' => KeyCode::Home,
            '⇲' => KeyCode::End,
            '⌫' => KeyCode::Backspace,
            '⌦' => KeyCode::Delete,
            '\u{2190}'..='\u{23ff}' => panic!("no key for {c} in {text:?}"),
            c => KeyCode::Char(c),
        };
        effects.extend(a.on_key(KeyEvent::new(code, held), now));
        held = KeyModifiers::NONE;
    }
    assert!(held.is_empty(), "no key after the modifier in {text:?}");
    effects
}

/// The one job among `effects`, which hold nothing else.
#[track_caller]
pub fn job(effects: Vec<Effect>) -> Job {
    match <[Effect; 1]>::try_from(effects) {
        Ok([Effect::Run(job)]) => job,
        other => panic!("not one job: {other:?}"),
    }
}

pub fn create(project: &str, letter: char, title: &str, body: &str) -> Call {
    Call::Create {
        project: project.into(),
        letter,
        title: title.into(),
        body: body.into(),
    }
}

/// The open form.
#[track_caller]
pub fn form(a: &App) -> &Form {
    match &a.mode {
        Mode::Form(f) => f,
        _ => panic!("no form"),
    }
}

/// The bar's message and whether it is an error; empty without one.
pub fn message(a: &App) -> (&str, bool) {
    a.message
        .as_ref()
        .map_or(("", false), |m| (&m.text, m.error))
}

/// One frame of the app, `w` by `h`.
pub fn draw(a: &mut App, w: u16, h: u16) -> Terminal<TestBackend> {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| {
        if let Some(pos) = ui::render(f.area(), f.buffer_mut(), a) {
            f.set_cursor_position(pos);
        }
    })
    .unwrap();
    t
}

/// The frame's rows as text, trailing blanks trimmed.
pub fn lines(t: &Terminal<TestBackend>) -> Vec<String> {
    let buf = t.backend().buffer();
    (0..buf.area.height)
        .map(|y| {
            let mut s = String::new();
            let mut hidden = 0;
            for x in 0..buf.area.width {
                if hidden > 0 {
                    hidden -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                s.push_str(sym);
                hidden = sym.cell_width().saturating_sub(1);
            }
            s.trim_end().to_string()
        })
        .collect()
}

/// The bar at `width` cells.
pub fn bar(a: &mut App, width: u16) -> String {
    lines(&draw(a, width, 4)).remove(3)
}

/// Compare every case of a table before failing, so that one wrong or
/// panicking case does not hide the next.
#[track_caller]
pub fn check<C: Debug, T: Debug + PartialEq<W>, W: Debug>(
    cases: impl IntoIterator<Item = (C, W)>,
    mut got: impl FnMut(&C) -> T,
) {
    let wrong: Vec<String> = cases
        .into_iter()
        .filter_map(|(case, want)| {
            let got = match catch_unwind(AssertUnwindSafe(|| got(&case))) {
                Ok(got) if got == want => return None,
                Ok(got) => format!("{got:?}"),
                Err(_) => "a panic, printed above".into(),
            };
            Some(format!("case {case:?}\n   got {got}\n  want {want:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
