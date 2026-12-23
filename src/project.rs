//! Which project a directory belongs to.
//!
//! A `.find-project.conf` in the directory or its nearest ancestor holding one
//! names it outright. Otherwise the git checkout's directory name does, lab
//! suffix stripped, mapped through the projects conf, else lowercased.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const OVERRIDE_FILE: &str = ".find-project.conf";

/// Lab checkouts are named `<repo>-<suffix>`; the suffix is not the project.
/// Each strips from its first occurrence on. `-hwt` counts only before a digit.
const LAB_SUFFIXES: [&str; 6] = ["-hwt", "-dwt", "-cwt", "-hlab-", "-dlab-", "-clab-"];

/// The project `cwd` belongs to. `cwd` is the logical path, symlinks kept, so
/// a symlinked checkout answers to its own name.
pub fn resolve(cwd: &Path, projects_conf: &Path) -> Result<String, String> {
    if let Some(name) = override_name(cwd) {
        return Ok(name);
    }
    let toplevel = toplevel(cwd).ok_or("error: not in a git repo")?;
    let top = logical_top(cwd, &toplevel);
    let base = top
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stripped = strip_lab_suffix(&base);
    Ok(mapped(projects_conf, stripped).unwrap_or_else(|| stripped.to_lowercase()))
}

/// The name in the nearest `.find-project.conf`: its `project = NAME` line,
/// else its first line that is neither blank nor a comment. A file naming
/// nothing ends the search without an answer.
fn override_name(cwd: &Path) -> Option<String> {
    let file = cwd
        .ancestors()
        .take_while(|d| d.parent().is_some())
        .map(|d| d.join(OVERRIDE_FILE))
        .find(|f| f.is_file())?;
    let text = fs::read_to_string(file).ok()?;
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    let keyed = lines.iter().find_map(|l| {
        let (key, value) = l.split_once('=')?;
        (key.trim() == "project").then(|| value.rsplit('=').next().unwrap_or(value))
    });
    let name = keyed
        .or_else(|| lines.iter().copied().find(|l| !l.trim().is_empty()))?
        .trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn toplevel(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let top = String::from_utf8(out.stdout).ok()?;
    let top = top.trim_end_matches('\n');
    (out.status.success() && !top.is_empty()).then(|| PathBuf::from(top))
}

/// The nearest ancestor of `cwd` (itself included) that resolves to the
/// toplevel, else the toplevel.
fn logical_top(cwd: &Path, toplevel: &Path) -> PathBuf {
    let real_top = fs::canonicalize(toplevel).unwrap_or_else(|_| toplevel.to_path_buf());
    cwd.ancestors()
        .take_while(|d| d.parent().is_some())
        .find(|d| fs::canonicalize(d).is_ok_and(|r| r == real_top))
        .unwrap_or(toplevel)
        .to_path_buf()
}

pub fn strip_lab_suffix(name: &str) -> &str {
    let mut name = name;
    for suffix in LAB_SUFFIXES {
        let digit_only = suffix == "-hwt";
        let cut = name.match_indices(suffix).map(|(i, _)| i).find(|&i| {
            !digit_only
                || name[i + suffix.len()..]
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_digit())
        });
        if let Some(i) = cut {
            name = &name[..i];
        }
    }
    name
}

/// `name`'s project in the conf: its `name = project` line, `#` comments
/// skipped. A missing conf maps nothing.
fn mapped(conf: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(conf).ok()?;
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| {
            let rest = l.strip_prefix(name)?.trim_start_matches(' ');
            rest.strip_prefix('=')?;
            let value = l.rsplit('=').next()?.trim();
            Some(value.to_string())
        })
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, check, checkout};
    use std::os::unix::fs::symlink;

    /// Resolve `cwd` with a projects conf that does not exist.
    fn unmapped(cwd: &Path) -> Result<String, String> {
        resolve(cwd, &cwd.join("absent.conf"))
    }

    #[test]
    fn a_checkout_is_named_by_its_directory_lowercased() {
        let tmp = TempDir::new();
        let repo = checkout(tmp.path().join("MyRepo"));
        fs::create_dir_all(repo.join("src/deep")).unwrap();
        for cwd in ["", "src/deep"] {
            assert_eq!(unmapped(&repo.join(cwd)), Ok("myrepo".into()), "{cwd}");
        }
    }

    #[test]
    fn lab_suffixes_are_stripped() {
        let cases = [
            ("dotfiles-hlab-054-taskania-two-modes", "dotfiles"),
            ("dotfiles-dlab-tmp3", "dotfiles"),
            ("dotfiles-clab-012-x", "dotfiles"),
            ("dotfiles-hwt4", "dotfiles"),
            ("dotfiles-hwtx", "dotfiles-hwtx"),
            ("dotfiles-dwt", "dotfiles"),
            ("dotfiles-cwt2-x", "dotfiles"),
            ("my-repo", "my-repo"),
        ];
        check(cases, |name| strip_lab_suffix(name));
    }

    #[test]
    fn the_projects_conf_maps_a_stripped_name() {
        let tmp = TempDir::new();
        let repo = checkout(tmp.path().join("Widget-hlab-007-thing"));
        let conf = tmp.path().join("projects.conf");
        let first_exact = "# comment\n#Widget = commented\nWidgetx = wrong\n\
                           Widget = gadget\nWidget = later\n";
        let cases = [
            (first_exact, "gadget"),
            ("Widget=gadget\n", "gadget"),
            ("other = x\n", "widget"),
        ];
        check(cases, |text| {
            fs::write(&conf, text).unwrap();
            resolve(&repo, &conf).unwrap()
        });
    }

    #[test]
    fn an_override_file_wins_and_walks_up() {
        let tmp = TempDir::new();
        let repo = checkout(tmp.path().join("repo"));
        fs::create_dir_all(repo.join("a/b")).unwrap();
        // Each case leaves its file for the next.
        let cases = [
            (("", "# c\nfirst\nproject = named\n"), "named"),
            (("", "\n# c\n  bare  \nmore\n"), "bare"),
            // Naming nothing, it falls through to the checkout, not to the
            // next file up.
            (("a", "# nothing\n\n"), "repo"),
        ];
        check(cases, |(dir, text)| {
            fs::write(repo.join(dir).join(OVERRIDE_FILE), text).unwrap();
            unmapped(&repo.join("a/b")).unwrap()
        });
    }

    #[test]
    fn an_override_needs_no_git() {
        let tmp = TempDir::new();
        assert_eq!(unmapped(tmp.path()), Err("error: not in a git repo".into()));
        fs::write(tmp.path().join(OVERRIDE_FILE), "project = widget\n").unwrap();
        assert_eq!(unmapped(tmp.path()), Ok("widget".into()));
    }

    #[test]
    fn a_symlinked_checkout_keeps_its_own_name() {
        let tmp = TempDir::new();
        let repo = checkout(tmp.path().join("real"));
        fs::create_dir_all(repo.join("sub")).unwrap();
        let link = tmp.path().join("linked-hwt3");
        symlink(&repo, &link).unwrap();
        let conf = tmp.path().join("projects.conf");
        fs::write(&conf, "linked = via-link\nreal = via-real\n").unwrap();
        assert_eq!(resolve(&link.join("sub"), &conf), Ok("via-link".into()));
        assert_eq!(resolve(&repo, &conf), Ok("via-real".into()));
    }
}
