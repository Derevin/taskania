//! The verbs: each makes one change or read and returns what it prints.

use std::fs;
use std::io;

use crate::Ctx;
use crate::args::{Body, ListArgs, Verb};
use crate::engine::{self, Engine};
use crate::listing::{self, Spec, Status};
use crate::tasks::{self, Origin, Tasks};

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
        Verb::Edit(task) => return edit(ctx, &tasks, &project()?, &task),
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
            from,
        } => {
            let project = project()?;
            let origin = from.map(|f| Origin::parse(&f, &project)).transpose()?;
            let body = match body {
                Some(b) => read_body(ctx, b)?,
                None => String::new(),
            };
            let link = origin.as_ref().map(|o| o.link.as_str());
            let body = with_heading(&title, &body, link);
            tasks.create(&project, new_project, &letter, &title, &body, origin)
        }
        Verb::Commit(message) => tasks.commit(&message),
    };
    tasks.publish_one(change)
}

/// Run the editor on a task, then publish the edit, as the dashboard does.
fn edit(ctx: &Ctx, tasks: &Tasks, project: &str, task: &str) -> Result<String, String> {
    let error = |e: String| format!("error: {e}");
    let path = tasks.file(project, task)?;
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let editor = ctx.editor.as_deref();
    let editor = editor.ok_or_else(|| error(engine::NO_EDITOR.into()))?;
    let before = fs::read(&path).ok();
    let status = Engine::new(tasks.clone()).edit(editor, &path);
    if tasks::edited(&path, before.as_deref()).map_err(error)? {
        tasks.publish_one(tasks.commit(&tasks::edit_message(&path)))?;
        return Ok(format!("--- Edited: {project}/{file} ---\n"));
    }
    match engine::editor_failure(editor, status) {
        Some(e) => Err(error(e)),
        None => Ok(format!("{project}/{file} unchanged\n")),
    }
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

/// `# TITLE` above the body, unless the body brings its own; without a `link`
/// a blank body stays blank, for a reminder task. A `link` goes in the header
/// block under the heading as `Discovered-from:`, below a `Depends:` line the
/// body opens with.
fn with_heading(title: &str, body: &str, link: Option<&str>) -> String {
    let body = body.trim();
    let own = body.starts_with("# ");
    let Some(link) = link else {
        return if body.is_empty() || own {
            body.to_string()
        } else {
            format!("# {}\n\n{body}", title.trim())
        };
    };
    let (heading, rest) = if own {
        let (heading, rest) = body.split_once('\n').unwrap_or((body, ""));
        (heading.to_string(), rest)
    } else {
        (format!("# {}", title.trim()), body)
    };
    let blank = |line: &&str| line.trim().is_empty();
    let mut lines = rest.lines().skip_while(blank).peekable();
    let provenance = format!("Discovered-from: {link}");
    let header = match lines.next_if(|line| line.starts_with("Depends:")) {
        Some(depends) => format!("{depends}\n{provenance}"),
        None => provenance,
    };
    let rest: Vec<&str> = lines.skip_while(blank).collect();
    let mut out = format!("{heading}\n\n{header}");
    if !rest.is_empty() {
        out.push_str("\n\n");
        out.push_str(&rest.join("\n"));
    }
    out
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
