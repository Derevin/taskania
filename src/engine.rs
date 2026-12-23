//! What the dashboard does outside its own state: the changes, made off the UI
//! thread, and the editor, which the `edit` verb runs too.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus};

use crate::listing::Status;
use crate::tasks::{Progress, Tasks};

pub const NO_EDITOR: &str = "no editor: set $VISUAL or $EDITOR, e.g. export EDITOR=micro";

/// Why an editor run failed, None when it did not.
pub fn editor_failure(editor: &str, status: io::Result<ExitStatus>) -> Option<String> {
    match status {
        Ok(s) if s.success() => None,
        Ok(s) => Some(format!("{editor} exited with {s}")),
        Err(e) => Some(format!("cannot run {editor}: {e}")),
    }
}

/// A change, as one verb makes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Move {
        project: String,
        file: String,
        to: Status,
    },
    Create {
        project: String,
        letter: char,
        title: String,
        body: String,
    },
    Reprioritize {
        project: String,
        file: String,
        letter: char,
    },
    Rename {
        project: String,
        file: String,
        title: String,
    },
    Commit {
        message: String,
    },
}

#[derive(Clone)]
pub struct Engine {
    tasks: Tasks,
    /// The editor's PATH, when not the inherited one.
    path: Option<OsString>,
}

impl Engine {
    pub fn new(tasks: Tasks) -> Engine {
        Engine { tasks, path: None }
    }

    /// Run the editor with `path` as its PATH.
    #[cfg(test)]
    pub fn with_path(tasks: Tasks, path: impl Into<OsString>) -> Engine {
        Engine {
            tasks,
            path: Some(path.into()),
        }
    }

    /// Make a batch of changes, telling `report` how far it is. One result per
    /// call, in order: Ok holds what the verb prints; Err the last line of its
    /// error, which is what fits the bar.
    pub fn run<'c>(
        &self,
        calls: impl IntoIterator<Item = &'c Call>,
        report: &dyn Fn(Progress),
    ) -> Vec<Result<String, String>> {
        let t = &self.tasks;
        let batch = calls
            .into_iter()
            .map(|call| match call {
                Call::Move { project, file, to } => t.move_task(project, file, to.dir()),
                Call::Create {
                    project,
                    letter,
                    title,
                    body,
                } => t.create(project, false, &letter.to_string(), title, body, None),
                Call::Reprioritize {
                    project,
                    file,
                    letter,
                } => t.reprioritize(project, file, &letter.to_string()),
                Call::Rename {
                    project,
                    file,
                    title,
                } => t.rename(project, file, title),
                Call::Commit { message } => t.commit(message),
            })
            .collect();
        t.publish(batch, report)
            .into_iter()
            .map(|result| {
                result.map_err(|e| {
                    e.lines()
                        .map(str::trim)
                        .rfind(|l| !l.is_empty())
                        .unwrap_or("")
                        .to_string()
                })
            })
            .collect()
    }

    /// Run the editor on `file` in this terminal. The value is a shell command,
    /// as git takes `$EDITOR`, so it may carry its own flags.
    pub fn edit(&self, editor: &str, file: &Path) -> io::Result<ExitStatus> {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("{editor} \"$@\""))
            .arg(editor)
            .arg(file);
        if let Some(path) = &self.path {
            cmd.env("PATH", path);
        }
        cmd.status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TasksRepo, TempDir, write_script};
    use std::fs;

    #[test]
    fn each_change_lands_in_its_project_and_is_pushed() {
        let r = TasksRepo::new(&["proj", "widget"]);
        r.seed("proj", "todo", "N001-x.md", "# X\n");
        r.seed("widget", "todo", "N002-y.md", "");
        let e = Engine::new(Tasks::new(r.root()));
        let calls = [
            Call::Move {
                project: "proj".into(),
                file: "N001-x.md".into(),
                to: Status::Done,
            },
            Call::Reprioritize {
                project: "widget".into(),
                file: "N002-y.md".into(),
                letter: 'H',
            },
            Call::Rename {
                project: "widget".into(),
                file: "H002-y.md".into(),
                title: "New Y".into(),
            },
            Call::Create {
                project: "widget".into(),
                letter: 'U',
                title: "fix the sensor".into(),
                body: "Check its reading".into(),
            },
        ];
        assert_eq!(
            e.run(&calls, &|_| {}),
            vec![
                Ok("--- Moved: proj/N001-x.md todo -> done ---\n".into()),
                Ok("--- widget/N002-y.md -> H002-y.md (todo) ---\n".into()),
                Ok("--- widget/H002-y.md -> H002-new-y.md (todo) ---\n".into()),
                Ok("--- Created: widget/U003-fix-the-sensor.md ---\n".into()),
            ]
        );
        assert!(r.at("proj", "done", "N001-x.md"));
        assert!(r.at("widget", "todo", "H002-new-y.md"));
        assert_eq!(
            fs::read_to_string(r.root().join("widget/todo/U003-fix-the-sensor.md")).unwrap(),
            "Check its reading\n"
        );

        fs::write(r.root().join("proj/done/N001-x.md"), "# X, edited\n").unwrap();
        let commit = Call::Commit {
            message: "Edit: x".into(),
        };
        assert_eq!(e.run([&commit], &|_| {}), vec![Ok(String::new())]);
        assert_eq!(r.subject(), "Edit: x");
        assert!(r.pushed());
    }

    #[test]
    fn a_failed_change_returns_its_last_line() {
        let r = TasksRepo::new(&["proj"]);
        r.seed("proj", "todo", "N001-x.md", "");
        let e = Engine::new(Tasks::new(r.root()));
        let stale = Call::Move {
            project: "proj".into(),
            file: "N001-x.md".into(),
            to: Status::Stale,
        };
        let nothing = Call::Commit {
            message: "m".into(),
        };
        assert_eq!(
            e.run([&stale, &nothing], &|_| {}),
            vec![
                Err("error: only an active task goes stale (N001-x.md is in todo/)".into()),
                Err("nothing to commit, working tree clean".into()),
            ]
        );
    }

    #[test]
    fn a_failed_push_returns_the_line_saying_what_landed() {
        let r = TasksRepo::new(&["proj"]);
        r.refuse_pushes();
        let e = Engine::new(Tasks::new(r.root()));
        let create = Call::Create {
            project: "proj".into(),
            letter: 'N',
            title: "one".into(),
            body: String::new(),
        };
        assert_eq!(
            e.run([&create], &|_| {}),
            vec![Err(
                "error: committed, but not pushed; the next taskania change retries the push"
                    .into()
            )]
        );
        assert_eq!(r.subject(), "Add: one");
    }

    #[test]
    fn the_editor_is_a_shell_command_given_the_file() {
        let tmp = TempDir::new();
        let log = tmp.path().join("log");
        write_script(
            &tmp.path().join("myedit"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", log.display()),
        );
        let file = tmp.path().join("N001 x.md");
        let path = format!("{}:/usr/bin:/bin", tmp.path().display());
        let e = Engine::with_path(Tasks::new(tmp.path().into()), path);
        let status = e.edit("myedit --wait", &file).unwrap();
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!("--wait\n{}\n", file.display())
        );
    }
}
