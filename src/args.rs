//! The command line, parsed by hand: a verb and its arguments, or `--watch`.

use crate::listing::Status;

pub const HELP: &str = "\
Taskania: the task tool. Lists and changes tasks kept as markdown files under $TASKS_ROOT (default ~/repos/tasks), or shows them live.
Usage: taskania VERB [ARGS...] | taskania --watch [--with NAME]
Verbs:
  list           list a project's tasks
  claim          take a task: todo/ -> planning/, planned/ or stale/ -> active/
  planned        park a groomed task: planning/ -> planned/
  unclaim        give a claimed task back: planning/ -> todo/, active/ -> planned/
  done           complete a task: active/ -> done/
  move           move a task by hand
  reprioritize   change a task's priority letter
  rename         change a task's slug
  edit           open a task in $VISUAL or $EDITOR, then commit it
  create         add a task to the cwd's project's todo/, with or without a body
  next-id        print a project's next free task id
  commit         commit and push everything changed in the tasks repo
  project        print the cwd's project
Every verb but commit and project acts on the cwd's project, or on --project NAME.
A change pulls the tasks repo first, then commits and pushes it.
taskania VERB --help explains a verb; taskania --watch --help the dashboard.";

pub const WATCH_HELP: &str = "\
Taskania's dashboard: the cwd's project's tasks, live, with a cursor to edit, create, move, reprioritize and rename them.
Usage: taskania --watch [--with NAME]
--with draws a second project's list right-aligned beside it.
Below the open queue come done then canceled since a marker 7 days back.
Keys: up/down move the row cursor, left/right hop to that column, esc hides it.
On a row: enter edits, m moves, p sets the priority, r renames.
n creates a task with a priority letter, title and optional description.
In a form, ctrl-backspace/delete delete a word, ctrl-left/right move by one.
v opens the view menu: left/right move the done-since marker, enter applies it,
d s toggle row dates and the stale section, esc closes. q or ctrl-c quits.";

/// A verb's name, the help it prints, and whether it takes `--project`.
struct Spec {
    name: &'static str,
    help: &'static str,
    project: bool,
}

const SPECS: [Spec; 13] = [
    Spec {
        name: "list",
        project: true,
        help: "\
List a project's tasks, a LABEL (n) section per status: active planned planning stale todo.
Usage: taskania list [--project NAME] [--status STATUS...] [--all] [--verbose] [--no-header] [--ids] [--no-stale] [--dates] [--recent DAYS]
Statuses: todo planning planned active stale done canceled.
--status lists only those; --all lists every status, done and canceled too.
--recent DAYS appends done then canceled from the last DAYS days, each if any.
--no-stale omits the stale section. --dates tags each row with its file's day-month mtime.
--verbose prints each task's file under its row. --no-header drops the Tasks: line.
--ids prints bare filenames without .md, for choosers.",
    },
    Spec {
        name: "claim",
        project: true,
        help: "\
Claim a task: todo/ -> planning/, planned/ or stale/ -> active/. Prints the task.
Usage: taskania claim [--project NAME] FILE
FILE is the task's filename, with or without .md.",
    },
    Spec {
        name: "planned",
        project: true,
        help: "\
Park a groomed task: planning/ -> planned/.
Usage: taskania planned [--project NAME] FILE",
    },
    Spec {
        name: "unclaim",
        project: true,
        help: "\
Give a claimed task back: planning/ -> todo/, active/ -> planned/.
Usage: taskania unclaim [--project NAME] FILE",
    },
    Spec {
        name: "done",
        project: true,
        help: "\
Complete a task: active/ -> done/. --force takes it from any other status.
Usage: taskania done [--project NAME] [--force] FILE",
    },
    Spec {
        name: "move",
        project: true,
        help: "\
Move a task by hand: into todo/, planned/, done/ or canceled/ from any other status, into stale/ only from active/.
Usage: taskania move [--project NAME] FILE STATUS
planning/ and active/ are claims: see taskania claim.",
    },
    Spec {
        name: "reprioritize",
        project: true,
        help: "\
Change an open task's priority letter; its id and status stay.
Usage: taskania reprioritize [--project NAME] FILE|ID LETTER
ID is the task's number alone, e.g. 42.",
    },
    Spec {
        name: "rename",
        project: true,
        help: "\
Set an open task's filename slug from TITLE; its id, letter and status stay.
Usage: taskania rename [--project NAME] FILE|ID TITLE
ID is the task's number alone, e.g. 42. Quote a multi-word title.",
    },
    Spec {
        name: "edit",
        project: true,
        help: "\
Open a task, in any status, in $VISUAL or $EDITOR; once that exits, commit and push a changed file.
Usage: taskania edit [--project NAME] FILE|ID
ID is the task's number alone, e.g. 42.
A task that moved to another status while open is not committed.",
    },
    Spec {
        name: "create",
        project: true,
        help: "\
Create a task in todo/ of the cwd's project, named by the title. Prints its project and filename.
Usage: taskania create [--project NAME] [--new-project] [-p LETTER] [-b|--body TEXT | -F|--body-file FILE] [--from [PROJECT/]ID] TITLE...
The project is the one taskania project prints for the cwd; --project NAME files into
another one from anywhere. Either must have tasks already: --new-project starts it instead.
-p sets the priority letter (default N).
The body comes from -b, or from FILE with -F (- for stdin). The task file is # TITLE,
a blank line, then the body; a body opening with its own # heading goes in as is.
--from names the task whose work turned this one up: ID in the same project, PROJECT/ID
in another. That task must exist, in any status. A Discovered-from: [PROJECT/]ID line goes
under the heading, below a Depends: line the body opens with; PROJECT/ only when it differs.
Without --from, a missing or blank body leaves the file empty: a reminder task.",
    },
    Spec {
        name: "next-id",
        project: true,
        help: "\
Print a project's next free task id, three digits.
Usage: taskania next-id [--project NAME]",
    },
    Spec {
        name: "commit",
        project: false,
        help: "\
Commit everything changed in the tasks repo, and push it.
Usage: taskania commit MESSAGE",
    },
    Spec {
        name: "project",
        project: false,
        help: "\
Print the cwd's project.
Usage: taskania project
A .find-project.conf in the cwd or its nearest ancestor names it: a project = NAME line, else
its first line. Otherwise the git checkout's directory name, lab suffix stripped, mapped through
$TASKANIA_PROJECTS_CONF (default $XDG_CONFIG_HOME/taskania/projects.conf, ~/.config when unset:
name = project lines), else lowercased.",
    },
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListArgs {
    pub statuses: Vec<Status>,
    pub all: bool,
    pub verbose: bool,
    pub no_header: bool,
    pub ids: bool,
    pub no_stale: bool,
    pub dates: bool,
    pub recent: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verb {
    List(ListArgs),
    Claim(String),
    Planned(String),
    Unclaim(String),
    Done { file: String, force: bool },
    Move { file: String, to: String },
    Reprioritize { task: String, letter: String },
    Rename { task: String, title: String },
    Edit(String),
    Create {
        letter: String,
        title: String,
        body: Option<Body>,
        new_project: bool,
        from: Option<String>,
    },
    NextId,
    Commit(String),
    Project,
}

/// Where `create` takes a task's body from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Text(String),
    /// A path, or `-` for stdin.
    File(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Help(&'static str),
    Watch { with: Option<String> },
    Run { project: Option<String>, verb: Verb },
}

pub fn parse<I: IntoIterator<Item = String>>(argv: I) -> Result<Parsed, String> {
    let argv: Vec<String> = argv.into_iter().collect();
    match argv.first() {
        None => Ok(Parsed::Help(HELP)),
        Some(first) => match SPECS.iter().find(|s| s.name == first) {
            Some(spec) => parse_verb(spec, &argv[1..]),
            None => parse_watch(&argv),
        },
    }
}

fn parse_watch(argv: &[String]) -> Result<Parsed, String> {
    let watch = argv.iter().any(|a| a == "--watch");
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Parsed::Help(if watch { WATCH_HELP } else { HELP }));
    }
    let mut with = None;
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--watch" => {}
            "--with" => with = Some(value(&mut it, arg)?),
            a if a.starts_with('-') => return Err(format!("unexpected argument: {a}")),
            a => return Err(format!("unknown verb: {a} (taskania --help lists them)")),
        }
    }
    if !watch {
        return Err("--with goes with --watch".into());
    }
    Ok(Parsed::Watch { with })
}

fn parse_verb(spec: &Spec, args: &[String]) -> Result<Parsed, String> {
    let name = spec.name;
    let options = args.iter().take_while(|a| *a != "--");
    if options.clone().any(|a| a == "--help" || a == "-h") {
        return Ok(Parsed::Help(spec.help));
    }
    let mut project = None;
    let mut list = ListArgs::default();
    let (mut force, mut letter, mut body) = (false, None, None);
    let (mut new_project, mut from) = (false, None);
    let mut positional = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        if arg == "--" {
            positional.extend(it.by_ref().cloned());
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            positional.push(arg.clone());
            continue;
        }
        match (name, arg.as_str()) {
            (_, "--project") if spec.project => project = Some(value(&mut it, arg)?),
            ("list", "--status") => {
                while let Some(s) = it.peek().and_then(|s| Status::from_dir(s)) {
                    list.statuses.push(s);
                    it.next();
                }
            }
            ("list", "--all") => list.all = true,
            ("list", "--verbose") => list.verbose = true,
            ("list", "--no-header") => list.no_header = true,
            ("list", "--ids") => list.ids = true,
            ("list", "--no-stale") => list.no_stale = true,
            ("list", "--dates") => list.dates = true,
            ("list", "--recent") => {
                let days = value(&mut it, arg)?;
                list.recent = Some(whole(&days).ok_or("--recent takes a whole-number day count")?);
            }
            ("done", "--force") => force = true,
            ("create", "--new-project") => new_project = true,
            ("create", "-p") => letter = Some(value(&mut it, arg)?),
            ("create", p) if p.starts_with("-p") => letter = Some(p[2..].to_string()),
            ("create", "-b" | "--body") => set_body(&mut body, Body::Text(value(&mut it, arg)?))?,
            ("create", "-F" | "--body-file") => {
                set_body(&mut body, Body::File(value(&mut it, arg)?))?
            }
            ("create", b) if b.starts_with("-b") => set_body(&mut body, Body::Text(b[2..].into()))?,
            ("create", f) if f.starts_with("-F") => set_body(&mut body, Body::File(f[2..].into()))?,
            ("create", "--from") => {
                if from.replace(value(&mut it, arg)?).is_some() {
                    return Err("create takes at most one --from".into());
                }
            }
            _ => return Err(format!("{name}: unexpected argument: {arg}")),
        }
    }

    let mut pos = positional.into_iter();
    let mut need = |what: &str| {
        pos.next()
            .ok_or_else(|| format!("{name} needs {what} (taskania {name} --help)"))
    };
    let verb = match name {
        "list" => Verb::List(list),
        "claim" => Verb::Claim(need("FILE")?),
        "planned" => Verb::Planned(need("FILE")?),
        "unclaim" => Verb::Unclaim(need("FILE")?),
        "done" => Verb::Done {
            file: need("FILE")?,
            force,
        },
        "move" => Verb::Move {
            file: need("FILE")?,
            to: need("STATUS")?,
        },
        "reprioritize" => Verb::Reprioritize {
            task: need("FILE or ID")?,
            letter: need("LETTER")?,
        },
        "rename" => Verb::Rename {
            task: need("FILE or ID")?,
            title: need("TITLE")?,
        },
        "edit" => Verb::Edit(need("FILE or ID")?),
        "create" => {
            let title: Vec<String> = pos.by_ref().collect();
            Verb::Create {
                letter: letter.unwrap_or_else(|| "N".into()),
                title: title.join(" "),
                body,
                new_project,
                from,
            }
        }
        "next-id" => Verb::NextId,
        "commit" => Verb::Commit(need("MESSAGE")?),
        "project" => Verb::Project,
        _ => unreachable!("every spec has a verb"),
    };
    if let Some(extra) = pos.next() {
        return Err(format!("{name}: unexpected argument: {extra}"));
    }
    Ok(Parsed::Run { project, verb })
}

fn set_body(body: &mut Option<Body>, given: Body) -> Result<(), String> {
    match body.replace(given) {
        None => Ok(()),
        Some(_) => Err("create takes at most one --body or --body-file".into()),
    }
}

fn value<'a>(it: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String, String> {
    it.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn whole(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::check;

    fn run(argv: &[&str]) -> Result<Parsed, String> {
        parse(argv.iter().map(|s| s.to_string()))
    }

    /// The project and verb `argv` runs.
    fn runs(argv: &[&str]) -> (Option<String>, Verb) {
        match run(argv) {
            Ok(Parsed::Run { project, verb }) => (project, verb),
            other => panic!("{argv:?}: {other:?}"),
        }
    }

    #[test]
    fn bare_and_help_print_the_top_help() {
        for argv in [&[][..], &["--help"], &["-h"]] {
            assert_eq!(run(argv), Ok(Parsed::Help(HELP)), "{argv:?}");
        }
        assert!(HELP.lines().nth(1).unwrap().starts_with("Usage: taskania"));
    }

    #[test]
    fn every_verb_has_help_with_a_usage_line() {
        for Spec { name, help, .. } in &SPECS {
            for flag in ["--help", "-h"] {
                assert_eq!(run(&[name, flag]), Ok(Parsed::Help(help)));
            }
            let usage = help.lines().nth(1).unwrap();
            assert!(
                usage.starts_with(&format!("Usage: taskania {name}")),
                "{name}: {usage}"
            );
            assert!(HELP.contains(&format!("\n  {name} ")), "{name}");
        }
        let create = SPECS.iter().find(|s| s.name == "create").unwrap();
        let usage = create.help.lines().nth(1).unwrap();
        assert!(usage.contains(" [--from [PROJECT/]ID] "), "{usage}");
        let help = run(&["move", "x", "--help", "y"]);
        assert_eq!(help, Ok(Parsed::Help(SPECS[5].help)));
    }

    #[test]
    fn watch_takes_only_with() {
        let with = Some("dotfiles".into());
        let cases = [
            (&["--watch"][..], Parsed::Watch { with: None }),
            (&["--with", "dotfiles", "--watch"], Parsed::Watch { with }),
            (&["--watch", "--help"], Parsed::Help(WATCH_HELP)),
            (&["-h", "--watch"], Parsed::Help(WATCH_HELP)),
        ];
        check(cases, |argv| run(argv).unwrap());
    }

    #[test]
    fn verbs_take_their_positionals_and_project_anywhere() {
        let widget = || Some("widget".to_string());
        let claim = || Verb::Claim("N001-x".into());
        let done = Verb::Done {
            file: "N001-x.md".into(),
            force: true,
        };
        let to_done = Verb::Move {
            file: "N001-x".into(),
            to: "done".into(),
        };
        let reprioritize = Verb::Reprioritize {
            task: "42".into(),
            letter: "h".into(),
        };
        let rename = Verb::Rename {
            task: "42".into(),
            title: "New title".into(),
        };
        let cases = [
            (&["claim", "N001-x"][..], (None, claim())),
            (
                &["claim", "N001-x", "--project", "widget"],
                (widget(), claim()),
            ),
            (
                &["claim", "--project", "widget", "N001-x"],
                (widget(), claim()),
            ),
            (&["done", "--force", "N001-x.md"], (None, done)),
            (&["move", "N001-x", "done"], (None, to_done)),
            (&["reprioritize", "42", "h"], (None, reprioritize)),
            (&["rename", "42", "New title"], (None, rename)),
            (
                &["next-id", "--project", "widget"],
                (widget(), Verb::NextId),
            ),
            (
                &["commit", "Edit: x"],
                (None, Verb::Commit("Edit: x".into())),
            ),
            (&["project"], (None, Verb::Project)),
        ];
        check(cases, |argv| runs(argv));
    }

    #[test]
    fn create_takes_a_title_a_letter_one_body_and_an_origin() {
        let text = |s: &str| Some(Body::Text(s.into()));
        let file = |s: &str| Some(Body::File(s.into()));
        let titled = |title| ("N", title, None, false, None);
        let with = |body| ("N", "x", body, false, None);
        let from = |origin| ("N", "x", None, false, Some(origin));
        let cases = [
            (&["fix", "the", "thing"][..], titled("fix the thing")),
            (&["--", "-5", "degrees"], titled("-5 degrees")),
            (&[], titled("")),
            (&["-p", "h", "x y"], ("h", "x y", None, false, None)),
            (&["-pU", "x"], ("U", "x", None, false, None)),
            (&["x", "--new-project"], ("N", "x", None, true, None)),
            (&["--body", "Do it.", "x"], with(text("Do it."))),
            (&["x", "-b", "-5 degrees"], with(text("-5 degrees"))),
            (&["-bGlued", "x"], with(text("Glued"))),
            (&["--body-file", "b.md", "x"], with(file("b.md"))),
            (&["-F", "-", "x"], with(file("-"))),
            (&["-F-", "x"], with(file("-"))),
            // The origin's value is checked against the tasks, not here.
            (&["--from", "92", "x"], from("92")),
            (&["x", "--from", "widget/005"], from("widget/005")),
            (&["--from", "bogus", "x"], from("bogus")),
        ]
        .map(|(args, (letter, title, body, new_project, from))| {
            let verb = Verb::Create {
                letter: letter.into(),
                title: title.into(),
                body,
                new_project,
                from: from.map(String::from),
            };
            (args, (None, verb))
        });
        check(cases, |args| runs(&[&["create"], *args].concat()));
    }

    #[test]
    fn list_takes_its_flags() {
        let argv = "list --status todo done --recent 3 --project p --all --verbose \
                    --no-header --ids --no-stale --dates";
        let want = ListArgs {
            statuses: vec![Status::Todo, Status::Done],
            all: true,
            verbose: true,
            no_header: true,
            ids: true,
            no_stale: true,
            dates: true,
            recent: Some(3),
        };
        let argv: Vec<&str> = argv.split_whitespace().collect();
        assert_eq!(runs(&argv), (Some("p".into()), Verb::List(want)));
    }

    #[test]
    fn bad_input_is_an_error() {
        let one_body = "create takes at most one --body or --body-file";
        let days = "--recent takes a whole-number day count";
        let mut cases = [
            ("bogus", "unknown verb: bogus (taskania --help lists them)"),
            ("--with x", "--with goes with --watch"),
            // A missing or an extra positional.
            ("claim", "claim needs FILE (taskania claim --help)"),
            ("move N001-x", "move needs STATUS (taskania move --help)"),
            ("claim a b", "claim: unexpected argument: b"),
            ("list widget", "list: unexpected argument: widget"),
            ("list --status bogus", "list: unexpected argument: bogus"),
            // A missing or a bad value.
            ("--watch --with", "--with needs a value"),
            ("claim --project", "--project needs a value"),
            ("create x -b", "-b needs a value"),
            ("create x --body-file", "--body-file needs a value"),
            ("create x --from", "--from needs a value"),
            ("list --recent x", days),
            ("list --recent -1", days),
            // One given twice.
            ("create -b a -F f x", one_body),
            ("create --body-file f --body a x", one_body),
            ("create -b a -bc x", one_body),
            (
                "create --from 1 --from 2 x",
                "create takes at most one --from",
            ),
            // Another verb's flag, or none's.
            ("claim --force a", "claim: unexpected argument: --force"),
            ("list -b x", "list: unexpected argument: -b"),
            (
                "list --no-workers",
                "list: unexpected argument: --no-workers",
            ),
            (
                "commit --project p m",
                "commit: unexpected argument: --project",
            ),
            (
                "project --project p",
                "project: unexpected argument: --project",
            ),
        ]
        .map(|(argv, error)| (argv.to_string(), error.to_string()))
        .to_vec();
        for flag in "--project --recent --poll --dates --labs --stale --once".split(' ') {
            cases.push((
                format!("--watch {flag}"),
                format!("unexpected argument: {flag}"),
            ));
        }
        for Spec { name, .. } in SPECS.iter().filter(|s| s.name != "create") {
            for flag in ["--new-project", "--from"] {
                let error = format!("{name}: unexpected argument: {flag}");
                cases.push((format!("{name} {flag} 1"), error));
            }
        }
        check(cases.into_iter().map(|(argv, e)| (argv, Err(e))), |argv| {
            run(&argv.split(' ').collect::<Vec<_>>())
        });
    }
}
