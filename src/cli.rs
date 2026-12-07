//! The verbs: each makes one change or read and returns what it prints.

use std::fs;
use std::io;

use crate::Ctx;
use crate::args::{Body, ListArgs, Verb};
use crate::listing::{self, Spec, Status};
use crate::tasks::Tasks;

pub fn run(ctx: &Ctx, project: Option<String>, verb: Verb) -> Result<String, String> {
    let tasks = ctx.tasks();
    let project = || {
        project.clone().map_or_else(
            || {
                ctx.cwd_project()
                    .map_err(|e| format!("{e}; pass --project NAME"))
            },
            Ok,
        )
    };
    let change = match verb {
        Verb::List(a) => return list(&tasks, &project()?, &a),
        Verb::NextId => return tasks.next_id(&project()?),
        Verb::Project => return Ok(format!("{}\n", ctx.cwd_project()?)),
        Verb::Claim(file) => tasks.claim(&project()?, &file),
        Verb::Planned(file) => tasks.planned(&project()?, &file),
        Verb::Unclaim(file) => tasks.unclaim(&project()?, &file),
        Verb::Done { file, force } => tasks.done(&project()?, &file, force),
        Verb::Move { file, to } => tasks.move_task(&project()?, &file, &to),
        Verb::Reprioritize { task, letter } => tasks.reprioritize(&project()?, &task, &letter),
        Verb::Rename { task, title } => tasks.rename(&project()?, &task, &title),
        Verb::Create {
            letter,
            title,
            body,
            new_project,
        } => {
            let project = project()?;
            let body = match body {
                Some(b) => with_heading(&title, &read_body(ctx, b)?),
                None => String::new(),
            };
            tasks.create(&project, new_project, &letter, &title, &body)
        }
        Verb::Commit(message) => tasks.commit(&message),
    };
    tasks.publish_one(change)
}

fn read_body(ctx: &Ctx, body: Body) -> Result<String, String> {
    match body {
        Body::Text(text) => Ok(text),
        Body::File(path) if path == "-" => {
            io::read_to_string(io::stdin()).map_err(|e| format!("error: cannot read stdin: {e}"))
        }
        Body::File(path) => fs::read_to_string(ctx.cwd.join(&path))
            .map_err(|e| format!("error: cannot read {path}: {e}")),
    }
}

/// `# TITLE` above the body, unless the body brings its own; a blank body
/// stays blank, for a reminder task.
fn with_heading(title: &str, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() || body.starts_with("# ") {
        body.to_string()
    } else {
        format!("# {}\n\n{body}", title.trim())
    }
}

fn list(tasks: &Tasks, project: &str, a: &ListArgs) -> Result<String, String> {
    use Status::*;
    let dir = tasks.project_dir(project)?;
    let mut statuses = if !a.statuses.is_empty() {
        a.statuses.clone()
    } else if a.all {
        vec![Canceled, Done, Active, Planned, Planning, Stale, Todo]
    } else {
        Spec::open(true)
    };
    if a.no_stale {
        statuses.retain(|&s| s != Stale);
    }
    let spec = Spec {
        statuses,
        recent: a.recent,
        dates: a.dates,
        verbose: a.verbose,
        ids: a.ids,
    };
    let mut out = String::new();
    if !a.no_header && !a.ids {
        out.push_str(&format!("Tasks: {project}\n\n"));
    }
    for row in listing::rows(&dir, &spec)? {
        out.push_str(&row.text);
        out.push('\n');
    }
    Ok(out)
}
