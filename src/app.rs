//! The dashboard's state and what each key does to it: a state machine fed key
//! events, listings and job results. It reads task files but changes nothing
//! itself; every change comes back as an [`Effect`] for the loop to carry out.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use ratatui::buffer::CellWidth;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::clock::Date;
use crate::engine::Call;
use crate::listing::{self, Row, Spec, Status, Task, TaskKey};
use crate::tasks::{Progress, slugify};

/// How long the cursor outlives the last key.
pub const CURSOR_TIMEOUT: Duration = Duration::from_secs(60);
const INFO_FOR: Duration = Duration::from_secs(5);
const ERROR_FOR: Duration = Duration::from_secs(30);

/// What the listing shows, set from the view menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListOpts {
    /// Days of done and canceled below the open queue.
    pub recent: u32,
    pub dates: bool,
    pub stale: bool,
}

impl Default for ListOpts {
    fn default() -> Self {
        ListOpts {
            recent: 7,
            dates: false,
            stale: false,
        }
    }
}

pub struct Config {
    pub primary: String,
    pub second: Option<String>,
    pub tasks_root: PathBuf,
    pub opts: ListOpts,
    pub editor: Option<String>,
}

pub struct Column {
    pub project: String,
    pub rows: Vec<Row>,
    /// First row shown while the cursor is in this column.
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub col: usize,
    pub row: usize,
    pub key: TaskKey,
}

pub enum Mode {
    Normal,
    Move(Task),
    Prio(Task),
    Form(Form),
    /// The view menu, holding the done window it would apply, in days.
    View {
        recent: u32,
    },
}

pub struct Form {
    pub col: usize,
    pub kind: FormKind,
    pub title: Vec<char>,
    pub pos: usize,
    pub focus: FormFocus,
}

pub enum FormKind {
    Create {
        letter: char,
        description: Description,
    },
    Rename(Task),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormFocus {
    Prio,
    Title,
    Description,
}

pub struct Description {
    pub text: Vec<char>,
    pos: usize,
    /// Inner width reported by the last draw, at least one cell.
    pub width: usize,
    pub scroll: usize,
}

impl Description {
    fn new() -> Self {
        Self {
            text: vec![],
            pos: 0,
            width: 78,
            scroll: 0,
        }
    }

    /// Row start offsets, then the cursor's row and cell within it. Rows
    /// break between words, after the spaces; a word wider than a row breaks
    /// per character.
    pub fn layout(&self) -> (Vec<usize>, usize, usize) {
        let mut rows = vec![0];
        let mut column = 0;
        for (i, &c) in self.text.iter().enumerate() {
            let starts_word = c != ' ' && i > 0 && self.text[i - 1] == ' ';
            let needs: usize = if starts_word {
                self.text[i..]
                    .iter()
                    .take_while(|&&c| c != ' ')
                    .copied()
                    .map(char_width)
                    .sum()
            } else {
                char_width(c)
            };
            if column > 0 && column + needs > self.width {
                rows.push(i);
                column = 0;
            }
            column += char_width(c);
            // A full row ends at the next row's first cursor position.
            if column >= self.width {
                rows.push(i + 1);
                column = 0;
            }
        }
        let row = rows.partition_point(|&start| start <= self.pos) - 1;
        let column = self.text[rows[row]..self.pos]
            .iter()
            .copied()
            .map(char_width)
            .sum();
        (rows, row, column)
    }

    fn move_to_row(&mut self, rows: &[usize], row: usize, column: usize) {
        let next = rows.get(row + 1).copied();
        let mut cell = 0;
        for i in rows[row]..next.unwrap_or(self.text.len()) {
            cell += char_width(self.text[i]);
            if cell > column {
                self.pos = i;
                return;
            }
        }
        self.pos = next.map_or(self.text.len(), |end| end - 1);
    }
}

pub fn char_width(c: char) -> usize {
    let mut bytes = [0; 4];
    c.encode_utf8(&mut bytes).cell_width() as usize
}

/// A word-wise edit, from the keys terminals send for Ctrl+Backspace,
/// Ctrl+Delete and Ctrl+arrows.
#[derive(Clone, Copy)]
enum WordKey {
    DeleteBack,
    DeleteForward,
    Left,
    Right,
}

impl WordKey {
    fn of(key: KeyEvent) -> Option<WordKey> {
        const ALT: KeyModifiers = KeyModifiers::ALT;
        const CTRL: KeyModifiers = KeyModifiers::CONTROL;
        Some(match (key.code, key.modifiers) {
            (KeyCode::Backspace, ALT) | (KeyCode::Char('w' | 'h'), CTRL) => WordKey::DeleteBack,
            (KeyCode::Char('d'), ALT) | (KeyCode::Delete, CTRL) => WordKey::DeleteForward,
            (KeyCode::Left, CTRL) => WordKey::Left,
            (KeyCode::Right, CTRL) => WordKey::Right,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Space
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// How many of `chars` a word key spans: any whitespace, then one run of
/// word characters or of punctuation.
fn word_len(chars: impl Iterator<Item = char>) -> usize {
    let mut classes = chars.map(class).peekable();
    let mut len = 0;
    while classes.next_if_eq(&CharClass::Space).is_some() {
        len += 1;
    }
    if let Some(run) = classes.next() {
        len += 1;
        while classes.next_if_eq(&run).is_some() {
            len += 1;
        }
    }
    len
}

fn edit_word(text: &mut Vec<char>, pos: &mut usize, word: WordKey) {
    let start = || *pos - word_len(text[..*pos].iter().rev().copied());
    let end = || *pos + word_len(text[*pos..].iter().copied());
    match word {
        WordKey::DeleteBack => {
            let start = start();
            text.drain(start..*pos);
            *pos = start;
        }
        WordKey::DeleteForward => {
            let end = end();
            text.drain(*pos..end);
        }
        WordKey::Left => *pos = start(),
        WordKey::Right => *pos = end(),
    }
}

fn edit_text(text: &mut Vec<char>, pos: &mut usize, code: KeyCode) {
    match code {
        KeyCode::Char(c) => {
            text.insert(*pos, c);
            *pos += 1;
        }
        KeyCode::Backspace if *pos > 0 => {
            *pos -= 1;
            text.remove(*pos);
        }
        KeyCode::Delete if *pos < text.len() => {
            text.remove(*pos);
        }
        KeyCode::Home => *pos = 0,
        KeyCode::End => *pos = text.len(),
        KeyCode::Left if *pos > 0 => *pos -= 1,
        KeyCode::Right if *pos < text.len() => *pos += 1,
        _ => {}
    }
}

impl Form {
    fn edit_word(&mut self, word: WordKey) {
        match (&mut self.kind, self.focus) {
            (FormKind::Create { description, .. }, FormFocus::Description) => {
                edit_word(&mut description.text, &mut description.pos, word);
            }
            (_, FormFocus::Title) => edit_word(&mut self.title, &mut self.pos, word),
            _ => {}
        }
    }

    fn edit(&mut self, code: KeyCode) {
        match (&mut self.kind, self.focus, code) {
            (FormKind::Create { .. }, FormFocus::Prio | FormFocus::Title, KeyCode::Down) => {
                self.focus = FormFocus::Description;
            }
            (FormKind::Create { letter, .. }, FormFocus::Prio, KeyCode::Char(c))
                if c.is_ascii_alphabetic() =>
            {
                *letter = c.to_ascii_uppercase();
            }
            (FormKind::Create { .. }, FormFocus::Prio, KeyCode::Right) => {
                self.focus = FormFocus::Title;
                self.pos = 0;
            }
            (FormKind::Create { .. }, FormFocus::Title, KeyCode::Left) if self.pos == 0 => {
                self.focus = FormFocus::Prio;
            }
            (
                FormKind::Create { description, .. },
                FormFocus::Description,
                KeyCode::Up | KeyCode::Down,
            ) => {
                let (rows, row, column) = description.layout();
                match code {
                    KeyCode::Up if row == 0 => self.focus = FormFocus::Title,
                    KeyCode::Up => description.move_to_row(&rows, row - 1, column),
                    KeyCode::Down if row + 1 < rows.len() => {
                        description.move_to_row(&rows, row + 1, column);
                    }
                    _ => {}
                }
            }
            (_, FormFocus::Description, KeyCode::Char(c)) if c.is_control() => {}
            (FormKind::Create { description, .. }, FormFocus::Description, _) => {
                edit_text(&mut description.text, &mut description.pos, code);
            }
            (_, FormFocus::Title, _) => edit_text(&mut self.title, &mut self.pos, code),
            _ => {}
        }
    }
}

pub struct Message {
    pub text: String,
    pub error: bool,
    until: Instant,
}

/// A change queued for the job thread, with what the app needs back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub call: Call,
    pub col: usize,
    /// The task acted on, dimmed until the job is done.
    pub key: Option<TaskKey>,
    /// The bar's line when it succeeds.
    pub done: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    Quit,
    Relist,
    Run(Job),
    Edit(Edit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub editor: String,
    pub path: PathBuf,
    pub col: usize,
    pub name: String,
    pub slug: String,
    /// The content before the editor ran; None when it could not be read.
    pub before: Option<Vec<u8>>,
}

pub struct App {
    pub tasks_root: PathBuf,
    pub opts: ListOpts,
    pub columns: Vec<Column>,
    pub cursor: Option<Cursor>,
    pub mode: Mode,
    pub today: Date,
    pub editor: Option<String>,
    /// Jobs queued or running.
    pub in_flight: usize,
    /// The running batch's progress; None until it reports, and once its
    /// results are in.
    pub progress: Option<Progress>,
    pending: Vec<Job>,
    pub message: Option<Message>,
    last_key: Instant,
}

impl App {
    pub fn new(cfg: Config, now: Instant) -> App {
        let mut columns = vec![Column {
            project: cfg.primary,
            rows: vec![],
            offset: 0,
        }];
        if let Some(second) = cfg.second {
            columns.push(Column {
                project: second,
                rows: vec![],
                offset: 0,
            });
        }
        App {
            tasks_root: cfg.tasks_root,
            opts: cfg.opts,
            columns,
            cursor: None,
            mode: Mode::Normal,
            today: Date::today(),
            editor: cfg.editor,
            in_flight: 0,
            progress: None,
            pending: vec![],
            message: None,
            last_key: now,
        }
    }

    pub fn project_dirs(&self) -> Vec<PathBuf> {
        self.columns
            .iter()
            .map(|c| self.tasks_root.join(&c.project))
            .collect()
    }

    pub fn cursor_task(&self) -> Option<(usize, &Task)> {
        let c = self.cursor.as_ref()?;
        let task = self.columns.get(c.col)?.rows.get(c.row)?.task.as_ref()?;
        Some((c.col, task))
    }

    pub fn is_pending(&self, col: usize, key: &TaskKey) -> bool {
        self.pending
            .iter()
            .any(|job| job.col == col && job.key.as_ref() == Some(key))
    }

    fn task_path(&self, col: usize, task: &Task) -> PathBuf {
        self.tasks_root
            .join(&self.columns[col].project)
            .join(task.status.dir())
            .join(task.filename())
    }

    // --- listings ----------------------------------------------------------

    /// List every column again. The cursor follows its task; when the task
    /// left the view it stays at its row, on whatever task row is nearest.
    pub fn relist(&mut self) {
        let spec = Spec {
            statuses: Spec::open(self.opts.stale),
            recent: Some(self.opts.recent),
            dates: self.opts.dates,
            verbose: false,
            ids: false,
        };
        let pending_rename = self.cursor.as_ref().filter(|c| {
            self.pending.iter().any(|job| {
                matches!(job.call, Call::Rename { .. })
                    && job.col == c.col
                    && job.key.as_ref() == Some(&c.key)
            })
        });
        for (col, column) in self.columns.iter_mut().enumerate() {
            let dir = self.tasks_root.join(&column.project);
            let rows = listing::rows(&dir, &spec).unwrap_or_else(|e| {
                vec![Row {
                    text: e,
                    task: None,
                }]
            });
            // A poll can see the renamed file before the job reports its result.
            if pending_rename.is_some_and(|c| c.col == col && Self::find(&rows, &c.key).is_none()) {
                continue;
            }
            column.rows = rows;
        }
        if let Some(c) = self.cursor.clone() {
            self.cursor = match Self::find(&self.columns[c.col].rows, &c.key) {
                Some(row) => Some(Cursor { row, ..c }),
                None => self
                    .nearest(c.col, c.row)
                    .map(|row| self.cursor_at(c.col, row)),
            };
        }
        // A menu belongs to the task it was opened on.
        let menu_task = match &self.mode {
            Mode::Move(task)
            | Mode::Prio(task)
            | Mode::Form(Form {
                kind: FormKind::Rename(task),
                ..
            }) => Some(task.key()),
            _ => None,
        };
        if let Some(key) = menu_task
            && self.cursor.as_ref().map(|c| &c.key) != Some(&key)
        {
            self.mode = Mode::Normal;
        }
    }

    fn find(rows: &[Row], key: &TaskKey) -> Option<usize> {
        rows.iter().position(|r| {
            r.task
                .as_ref()
                .is_some_and(|t| t.id == key.id && t.slug == key.slug)
        })
    }

    fn task_rows(&self, col: usize) -> Vec<usize> {
        let Some(column) = self.columns.get(col) else {
            return vec![];
        };
        column
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.task.is_some())
            .map(|(i, _)| i)
            .collect()
    }

    /// The first task row at or below `row`, else the last one above it.
    fn nearest(&self, col: usize, row: usize) -> Option<usize> {
        let rows = self.task_rows(col);
        rows.iter()
            .copied()
            .find(|&i| i >= row)
            .or_else(|| rows.last().copied())
    }

    fn cursor_at(&self, col: usize, row: usize) -> Cursor {
        let key = self.columns[col].rows[row]
            .task
            .as_ref()
            .map(Task::key)
            .expect("a task row");
        Cursor { col, row, key }
    }

    /// Where the cursor goes once the task at `row` is moved away: the row
    /// that slides into its place (the next one in its section), else the one
    /// above it in the section, else the nearest anywhere.
    fn successor(&self, col: usize, row: usize) -> Option<usize> {
        let rows = &self.columns[col].rows;
        let status = rows[row].task.as_ref()?.status;
        let free = |i: &usize| {
            rows[*i]
                .task
                .as_ref()
                .is_some_and(|t| !self.is_pending(col, &t.key()))
        };
        let same = |i: &usize| rows[*i].task.as_ref().is_some_and(|t| t.status == status);
        let below = row + 1..rows.len();
        below
            .clone()
            .filter(free)
            .find(same)
            .or_else(|| (0..row).rev().filter(free).find(same))
            .or_else(|| below.clone().find(free))
            .or_else(|| (0..row).rev().find(free))
    }

    // --- keys --------------------------------------------------------------

    pub fn on_key(&mut self, key: KeyEvent, now: Instant) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return vec![];
        }
        self.last_key = now;
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return vec![Effect::Quit];
        }
        // A chord never acts as its bare key. Only a form's word keys act,
        // Alt ones included: tmux owns Alt but passes those through.
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            if let (Mode::Form(f), Some(word)) = (&mut self.mode, WordKey::of(key)) {
                f.edit_word(word);
            }
            return vec![];
        }
        match self.mode {
            Mode::Normal => self.normal_key(key.code, now),
            Mode::Move(_) => self.move_key(key.code),
            Mode::Prio(_) => self.prio_key(key.code, now),
            Mode::Form(_) => self.form_key(key.code, now),
            Mode::View { .. } => self.view_key(key.code),
        }
    }

    fn normal_key(&mut self, code: KeyCode, now: Instant) -> Vec<Effect> {
        match code {
            KeyCode::Char('q') => vec![Effect::Quit],
            KeyCode::Down => self.step(true),
            KeyCode::Up => self.step(false),
            KeyCode::Left => self.hop(0),
            KeyCode::Right => self.hop(1),
            KeyCode::Esc => {
                self.hide();
                self.message = None;
                vec![]
            }
            KeyCode::Enter => self.open_editor(now),
            KeyCode::Char('m') => self.open_move(),
            KeyCode::Char('p') => self.open_prio(now),
            KeyCode::Char('r') => self.open_rename(now),
            KeyCode::Char('n') => self.open_form(),
            KeyCode::Char('v') => {
                self.mode = Mode::View {
                    recent: self.opts.recent,
                };
                vec![]
            }
            _ => vec![],
        }
    }

    fn hide(&mut self) {
        self.cursor = None;
        for c in &mut self.columns {
            c.offset = 0;
        }
    }

    /// First Down reveals the first task. First Up reveals the last open task,
    /// or the first task if all are closed. Both start in the primary column.
    fn step(&mut self, down: bool) -> Vec<Effect> {
        let Some(c) = self.cursor.clone() else {
            self.reveal(0, !down);
            return vec![];
        };
        let rows = self.task_rows(c.col);
        let next = if down {
            rows.iter().copied().find(|&i| i > c.row)
        } else {
            rows.iter().copied().rev().find(|&i| i < c.row)
        };
        if let Some(row) = next {
            self.cursor = Some(self.cursor_at(c.col, row));
        }
        vec![]
    }

    /// Show the cursor on a column's first task, or with `from_bottom` its last
    /// open task (first if all are closed); else on the other column's.
    fn reveal(&mut self, col: usize, from_bottom: bool) {
        let order = [col, 1 - col.min(1)];
        for col in order {
            let rows = self.task_rows(col);
            let Some(&first) = rows.first() else {
                continue;
            };
            let row = if from_bottom {
                rows.into_iter()
                    .rfind(|&row| {
                        self.columns[col].rows[row]
                            .task
                            .as_ref()
                            .is_some_and(|task| !task.status.is_closed())
                    })
                    .unwrap_or(first)
            } else {
                first
            };
            self.cursor = Some(self.cursor_at(col, row));
            return;
        }
    }

    /// Left/Right: to column `to`, on the task row nearest the same screen
    /// row. No wrap: toward the column the cursor is in does nothing. The
    /// first press reveals the cursor in `to`, else in the other column.
    fn hop(&mut self, to: usize) -> Vec<Effect> {
        let to = to.min(self.columns.len() - 1);
        let Some(c) = self.cursor.clone() else {
            self.reveal(to, false);
            return vec![];
        };
        if c.col == to {
            return vec![];
        }
        let screen_row = c.row.saturating_sub(self.columns[c.col].offset);
        if let Some(row) = self.nearest(to, screen_row) {
            self.columns[c.col].offset = 0;
            self.cursor = Some(self.cursor_at(to, row));
        }
        vec![]
    }

    fn open_editor(&mut self, now: Instant) -> Vec<Effect> {
        let Some((col, task)) = self.cursor_task() else {
            return vec![];
        };
        let (name, slug, path) = (task.name(), task.slug.clone(), self.task_path(col, task));
        let Some(editor) = self.editor.clone() else {
            self.error(
                "no editor: set $VISUAL or $EDITOR, e.g. export EDITOR=micro",
                now,
            );
            return vec![];
        };
        let before = fs::read(&path).ok();
        vec![Effect::Edit(Edit {
            editor,
            path,
            col,
            name,
            slug,
            before,
        })]
    }

    fn open_move(&mut self) -> Vec<Effect> {
        let Some((_, task)) = self.cursor_task() else {
            return vec![];
        };
        self.mode = Mode::Move(task.clone());
        vec![]
    }

    fn open_prio(&mut self, now: Instant) -> Vec<Effect> {
        let Some((_, task)) = self.cursor_task() else {
            return vec![];
        };
        if task.status.is_closed() {
            let text = format!(
                "{} is {}: only an open task takes a new priority",
                task.name(),
                task.status.dir()
            );
            self.info(text, now);
            return vec![];
        }
        self.mode = Mode::Prio(task.clone());
        vec![]
    }

    fn open_form(&mut self) -> Vec<Effect> {
        let col = self.cursor.as_ref().map_or(0, |c| c.col);
        self.mode = Mode::Form(Form {
            col,
            kind: FormKind::Create {
                letter: 'N',
                description: Description::new(),
            },
            title: vec![],
            pos: 0,
            focus: FormFocus::Title,
        });
        vec![]
    }

    fn open_rename(&mut self, now: Instant) -> Vec<Effect> {
        let Some((col, task)) = self.cursor_task() else {
            return vec![];
        };
        if task.status.is_closed() {
            let text = format!(
                "{} is {}: only an open task can be renamed",
                task.name(),
                task.status.dir()
            );
            self.info(text, now);
            return vec![];
        }
        let title: Vec<char> = task.slug.chars().collect();
        self.mode = Mode::Form(Form {
            col,
            kind: FormKind::Rename(task.clone()),
            pos: title.len(),
            title,
            focus: FormFocus::Title,
        });
        vec![]
    }

    fn move_key(&mut self, code: KeyCode) -> Vec<Effect> {
        let to = match code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                return vec![];
            }
            KeyCode::Char(c) => match MOVES.iter().find(|(k, _)| *k == c) {
                Some(&(_, s)) => s,
                None => return vec![],
            },
            _ => return vec![],
        };
        let Mode::Move(task) = &self.mode else {
            return vec![];
        };
        // A target the move would refuse is inert.
        if !task.status.can_move_to(to) {
            return vec![];
        }
        let task = task.clone();
        self.mode = Mode::Normal;
        let Some(c) = self.cursor.clone() else {
            return vec![];
        };
        let call = Call::Move {
            project: self.columns[c.col].project.clone(),
            file: task.filename(),
            to,
        };
        let done = format!("moved {} to {}", task.name(), to.dir());
        // Queued first: the successor skips pending rows, this one included.
        let effects = self.queue(Job {
            call,
            col: c.col,
            key: Some(task.key()),
            done,
        });
        if let Some(row) = self.successor(c.col, c.row) {
            self.cursor = Some(self.cursor_at(c.col, row));
        }
        effects
    }

    fn prio_key(&mut self, code: KeyCode, now: Instant) -> Vec<Effect> {
        let letter = match code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                return vec![];
            }
            KeyCode::Char(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
            _ => return vec![],
        };
        let Mode::Prio(task) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return vec![];
        };
        let Some(col) = self.cursor.as_ref().map(|c| c.col) else {
            return vec![];
        };
        if letter == task.letter {
            self.info(format!("{} is already at {letter}", task.name()), now);
            return vec![];
        }
        let call = Call::Reprioritize {
            project: self.columns[col].project.clone(),
            file: task.filename(),
            letter,
        };
        let done = format!("{} is now {letter}{}", task.name(), task.id);
        self.queue(Job {
            call,
            col,
            key: Some(task.key()),
            done,
        })
    }

    fn form_key(&mut self, code: KeyCode, now: Instant) -> Vec<Effect> {
        let columns = self.columns.len();
        let Mode::Form(f) = &mut self.mode else {
            return vec![];
        };
        match code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Enter => {
                let title: String = f.title.iter().collect::<String>().trim().to_string();
                if slugify(&title).is_empty() {
                    return vec![];
                }
                let Mode::Form(f) = std::mem::replace(&mut self.mode, Mode::Normal) else {
                    unreachable!();
                };
                let col = f.col;
                let project = self.columns[col].project.clone();
                let job = match f.kind {
                    FormKind::Rename(task) => {
                        let new_slug = slugify(&title);
                        if task.slug == new_slug {
                            self.info(format!("{} already has slug {new_slug}", task.name()), now);
                            return vec![];
                        }
                        let done = format!("renamed {} → {new_slug}", task.slug);
                        Job {
                            call: Call::Rename {
                                project,
                                file: task.filename(),
                                title,
                            },
                            col,
                            key: Some(task.key()),
                            done,
                        }
                    }
                    FormKind::Create {
                        letter,
                        description,
                    } => Job {
                        call: Call::Create {
                            project,
                            letter,
                            title,
                            body: description
                                .text
                                .into_iter()
                                .collect::<String>()
                                .trim()
                                .to_string(),
                        },
                        col,
                        key: None,
                        done: String::new(),
                    },
                };
                return self.queue(job);
            }
            KeyCode::Tab | KeyCode::BackTab
                if matches!(f.kind, FormKind::Create { .. }) && columns > 1 =>
            {
                f.col = 1 - f.col;
            }
            _ => f.edit(code),
        }
        vec![]
    }

    /// The arrows move the done window's start without relisting; Enter
    /// applies it. A toggle applies only itself, dropping the pending start.
    fn view_key(&mut self, code: KeyCode) -> Vec<Effect> {
        let Mode::View { recent } = &mut self.mode else {
            return vec![];
        };
        let opts = match code {
            KeyCode::Left => {
                *recent += 1;
                return vec![];
            }
            KeyCode::Right if *recent > 1 => {
                *recent -= 1;
                return vec![];
            }
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                return vec![];
            }
            KeyCode::Enter => ListOpts {
                recent: *recent,
                ..self.opts
            },
            KeyCode::Char('d') => ListOpts {
                dates: !self.opts.dates,
                ..self.opts
            },
            KeyCode::Char('s') => ListOpts {
                stale: !self.opts.stale,
                ..self.opts
            },
            _ => return vec![],
        };
        self.opts = opts;
        self.mode = Mode::Normal;
        vec![Effect::Relist]
    }

    fn queue(&mut self, job: Job) -> Vec<Effect> {
        self.in_flight += 1;
        if job.key.is_some() {
            self.pending.push(job.clone());
        }
        vec![Effect::Run(job)]
    }

    // --- results -----------------------------------------------------------

    pub fn on_progress(&mut self, progress: Progress) {
        self.progress = Some(progress);
    }

    /// A job's result. A batch's results come after its last progress.
    pub fn on_job_done(
        &mut self,
        job: Job,
        result: Result<String, String>,
        now: Instant,
    ) -> Vec<Effect> {
        self.progress = None;
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(i) = self.pending.iter().position(|pending| *pending == job) {
            self.pending.remove(i);
        }
        match result {
            Ok(out) => {
                let mut done = job.done;
                match job.call {
                    Call::Create { .. } => {
                        // Keyed on the `project/file.md` token alone, so the banner's
                        // wording can change without blanking this message.
                        let name = out
                            .split_whitespace()
                            .rfind(|w| w.ends_with(".md"))
                            .map(|w| w.rsplit('/').next().unwrap_or(w))
                            .map(|f| f.strip_suffix(".md").unwrap_or(f))
                            .unwrap_or("");
                        done = format!("created {name}");
                    }
                    Call::Rename { title, .. } => {
                        if let Some(c) = &mut self.cursor
                            && c.col == job.col
                            && job.key.as_ref() == Some(&c.key)
                        {
                            c.key.slug = slugify(&title);
                        }
                    }
                    _ => {}
                }
                self.info(done, now);
            }
            Err(e) => self.error(e, now),
        }
        vec![Effect::Relist]
    }

    /// Back from the editor: commit a changed file, unless the task moved
    /// while it was open.
    pub fn after_edit(
        &mut self,
        edit: Edit,
        status: io::Result<ExitStatus>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(name) = edit
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
        else {
            return vec![];
        };
        let project_dir = self.tasks_root.join(&self.columns[edit.col].project);
        let holders: Vec<&str> = Status::ALL
            .iter()
            .map(|s| s.dir())
            .filter(|d| project_dir.join(d).join(&name).is_file())
            .collect();
        if !edit.path.is_file() {
            self.error(
                format!("{} moved while open: edit not committed", edit.name),
                now,
            );
            return vec![];
        }
        if holders.len() > 1 {
            let dirs = holders
                .iter()
                .map(|d| format!("{d}/"))
                .collect::<Vec<_>>()
                .join(" and ");
            self.error(
                format!("{} is now in {dirs}: edit not committed", edit.name),
                now,
            );
            return vec![];
        }
        if fs::read(&edit.path).ok() != edit.before {
            let call = Call::Commit {
                message: format!("Edit: {}", edit.slug),
            };
            let done = format!("committed edit of {}", edit.name);
            return self.queue(Job {
                call,
                col: edit.col,
                key: None,
                done,
            });
        }
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => self.error(format!("{} exited with {s}", edit.editor), now),
            Err(e) => self.error(format!("cannot run {}: {e}", edit.editor), now),
        }
        vec![]
    }

    // --- time --------------------------------------------------------------

    /// The cursor hides after a minute without a key. Forms and the view menu
    /// stay until dismissed.
    pub fn tick(&mut self, now: Instant) {
        let row_bound = matches!(self.mode, Mode::Normal | Mode::Move(_) | Mode::Prio(_));
        if self.cursor.is_some() && row_bound && now.duration_since(self.last_key) >= CURSOR_TIMEOUT
        {
            self.hide();
            self.mode = Mode::Normal;
        }
        if self.message.as_ref().is_some_and(|m| now >= m.until) {
            self.message = None;
        }
    }

    fn info(&mut self, text: impl Into<String>, now: Instant) {
        // An unread error outranks news of a later success.
        if self
            .message
            .as_ref()
            .is_some_and(|m| m.error && now < m.until)
        {
            return;
        }
        self.message = Some(Message {
            text: text.into(),
            error: false,
            until: now + INFO_FOR,
        });
    }

    fn error(&mut self, text: impl Into<String>, now: Instant) {
        self.message = Some(Message {
            text: text.into(),
            error: true,
            until: now + ERROR_FOR,
        });
    }
}

#[cfg(test)]
impl Message {
    pub fn test(text: &str, error: bool) -> Message {
        Message {
            text: text.into(),
            error,
            until: Instant::now() + ERROR_FOR,
        }
    }
}

/// The move menu's keys, in the order the bar shows them.
pub const MOVES: [(char, Status); 5] = [
    ('t', Status::Todo),
    ('p', Status::Planned),
    ('s', Status::Stale),
    ('d', Status::Done),
    ('c', Status::Canceled),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{PROJ, app, key, put};
    use std::os::unix::process::ExitStatusExt;

    /// The first column's rows, as drawn.
    fn listed(a: &App) -> String {
        let rows: Vec<&str> = a.columns[0].rows.iter().map(|r| r.text.as_str()).collect();
        rows.join("\n")
    }

    fn chars(a: &mut App, s: &str) {
        for c in s.chars() {
            key(a, KeyCode::Char(c));
        }
    }

    fn on(a: &App) -> Option<String> {
        a.cursor_task()
            .map(|(col, t)| format!("{col}:{}", t.name()))
    }

    fn jobs(effects: Vec<Effect>) -> Vec<Call> {
        effects
            .into_iter()
            .filter_map(|e| {
                if let Effect::Run(j) = e {
                    Some(j.call)
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn the_columns_list_the_task_files() {
        let (a, _tmp) = app(true);
        assert_eq!(listed(&a), PROJ);
        let widget: Vec<&str> = a.columns[1].rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(widget.join("\n"), crate::testutil::WIDGET);
    }

    #[test]
    fn a_missing_project_lists_as_its_error() {
        let (mut a, tmp) = app(false);
        fs::remove_dir_all(tmp.path().join("proj")).unwrap();
        a.relist();
        let dir = tmp.path().join("proj");
        assert_eq!(
            listed(&a),
            format!("error: tasks dir not found: {}", dir.display())
        );
    }

    #[test]
    fn the_cursor_starts_hidden_and_the_first_press_reveals_it() {
        let (mut a, _tmp) = app(false);
        assert_eq!(on(&a), None);
        key(&mut a, KeyCode::Up);
        assert_eq!(on(&a), Some("0:N003".into()));
        key(&mut a, KeyCode::Esc);
        key(&mut a, KeyCode::Down);
        assert_eq!(on(&a), Some("0:H010".into()));
    }

    #[test]
    fn the_first_up_lands_on_the_last_open_task_without_todo() {
        let (mut a, tmp) = app(false);
        fs::remove_dir_all(tmp.path().join("proj/todo")).unwrap();
        put(tmp.path(), "proj", "planned", "N004-delta.md", "");
        a.relist();

        key(&mut a, KeyCode::Up);
        assert_eq!(on(&a), Some("0:N004".into()));
    }

    #[test]
    fn the_first_up_uses_the_second_column_only_if_the_primary_is_empty() {
        let (mut a, tmp) = app(true);
        let primary = tmp.path().join("proj");
        fs::remove_dir_all(primary.join("active")).unwrap();
        fs::remove_dir_all(primary.join("todo")).unwrap();
        a.relist();

        key(&mut a, KeyCode::Up);
        assert_eq!(on(&a), Some("0:N050".into()));

        key(&mut a, KeyCode::Esc);
        fs::remove_dir_all(primary.join("done")).unwrap();
        a.relist();

        key(&mut a, KeyCode::Up);
        assert_eq!(on(&a), Some("1:N008".into()));
    }

    #[test]
    fn the_cursor_lands_only_on_task_rows_tail_included() {
        let (mut a, _tmp) = app(false);
        let mut seen = vec![];
        for _ in 0..8 {
            key(&mut a, KeyCode::Down);
            seen.push(on(&a).unwrap());
        }
        seen.dedup();
        assert_eq!(seen, ["0:H010", "0:N001", "0:N002", "0:N003", "0:N050"]);
        for _ in 0..8 {
            key(&mut a, KeyCode::Up);
        }
        assert_eq!(on(&a), Some("0:H010".into()));
    }

    #[test]
    fn esc_hides_the_cursor() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Esc);
        assert_eq!(a.cursor, None);
    }

    #[test]
    fn the_cursor_hides_after_a_minute_without_a_key() {
        let (mut a, _tmp) = app(false);
        let t0 = Instant::now();
        a.on_key(KeyEvent::from(KeyCode::Down), t0);
        a.tick(t0 + Duration::from_secs(59));
        assert!(a.cursor.is_some());
        a.on_key(KeyEvent::from(KeyCode::Down), t0 + Duration::from_secs(59));
        a.tick(t0 + Duration::from_secs(100));
        assert!(a.cursor.is_some(), "a key restarts the minute");
        a.tick(t0 + Duration::from_secs(119));
        assert_eq!(a.cursor, None);
    }

    #[test]
    fn left_and_right_hop_to_their_column_without_wrapping() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Right);
        assert_eq!(on(&a), Some("1:N007".into()), "revealed in the right");
        key(&mut a, KeyCode::Right);
        assert_eq!(on(&a), Some("1:N007".into()), "no wrap past the right");
        assert_eq!(key(&mut a, KeyCode::Left), vec![]);
        assert_eq!(
            on(&a),
            Some("0:H010".into()),
            "row 1 of the second is beside row 1 of the first"
        );
        key(&mut a, KeyCode::Left);
        assert_eq!(on(&a), Some("0:H010".into()), "no wrap past the left");
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Right);
        assert_eq!(on(&a), Some("1:N008".into()));

        key(&mut a, KeyCode::Esc);
        key(&mut a, KeyCode::Left);
        assert_eq!(on(&a), Some("0:H010".into()), "revealed in the left");
        assert_eq!(a.opts, ListOpts::default(), "arrows leave the view alone");
    }

    #[test]
    fn either_arrow_reveals_the_cursor_in_a_single_column() {
        for arrow in [KeyCode::Left, KeyCode::Right] {
            let (mut a, _tmp) = app(false);
            key(&mut a, arrow);
            assert_eq!(on(&a), Some("0:H010".into()), "{arrow:?}");
            key(&mut a, KeyCode::Down);
            key(&mut a, arrow);
            assert_eq!(on(&a), Some("0:N001".into()), "{arrow:?} then stays");
        }
    }

    #[test]
    fn an_arrow_toward_a_column_without_tasks_stays_put() {
        let (mut a, tmp) = app(true);
        fs::remove_dir_all(tmp.path().join("widget/todo")).unwrap();
        a.relist();
        key(&mut a, KeyCode::Right);
        assert_eq!(on(&a), Some("0:H010".into()), "the reveal falls back");
        key(&mut a, KeyCode::Right);
        assert_eq!(on(&a), Some("0:H010".into()));
    }

    #[test]
    fn tab_d_and_s_do_nothing_at_the_top_level() {
        let (mut a, _tmp) = app(true);
        for code in [
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Char('d'),
            KeyCode::Char('s'),
        ] {
            assert_eq!(key(&mut a, code), vec![], "{code:?}");
            assert_eq!(a.cursor, None, "{code:?}");
        }
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Tab);
        key(&mut a, KeyCode::BackTab);
        assert_eq!(on(&a), Some("0:H010".into()));
        assert_eq!(a.opts, ListOpts::default());
    }

    #[test]
    fn row_keys_never_act_without_a_cursor() {
        let (mut a, _tmp) = app(false);
        for code in [KeyCode::Enter, KeyCode::Char('m'), KeyCode::Char('p')] {
            assert_eq!(key(&mut a, code), vec![]);
            assert!(matches!(a.mode, Mode::Normal));
        }
    }

    fn pending(a: &App) -> Option<u32> {
        match a.mode {
            Mode::View { recent } => Some(recent),
            _ => None,
        }
    }

    #[test]
    fn the_view_menu_moves_a_pending_date_and_enter_applies_it() {
        let (mut a, _tmp) = app(false);
        assert_eq!(key(&mut a, KeyCode::Char('v')), vec![]);
        assert_eq!(pending(&a), Some(7));
        assert_eq!(a.cursor, None, "opens without a cursor");
        assert_eq!(key(&mut a, KeyCode::Left), vec![], "no relist per key");
        key(&mut a, KeyCode::Left);
        key(&mut a, KeyCode::Right);
        assert_eq!(pending(&a), Some(8));
        assert_eq!(a.opts.recent, 7, "the list keeps the applied window");
        assert_eq!(key(&mut a, KeyCode::Enter), vec![Effect::Relist]);
        assert!(matches!(a.mode, Mode::Normal));
        assert_eq!(a.opts.recent, 8);
    }

    #[test]
    fn the_pending_date_stops_at_yesterday() {
        let (mut a, _tmp) = app(false);
        a.opts.recent = 2;
        key(&mut a, KeyCode::Char('v'));
        key(&mut a, KeyCode::Right);
        key(&mut a, KeyCode::Right);
        assert_eq!(pending(&a), Some(1));
        key(&mut a, KeyCode::Enter);
        assert_eq!(a.opts.recent, 1);
    }

    #[test]
    fn esc_closes_the_view_menu_and_discards_the_pending_date() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Char('v'));
        key(&mut a, KeyCode::Left);
        assert_eq!(key(&mut a, KeyCode::Esc), vec![]);
        assert!(matches!(a.mode, Mode::Normal));
        assert_eq!(a.opts.recent, 7);
        assert_eq!(on(&a), Some("0:H010".into()), "the cursor stays");
        key(&mut a, KeyCode::Char('v'));
        assert_eq!(pending(&a), Some(7), "starts from the applied window");
    }

    #[test]
    fn the_view_toggles_close_the_menu_and_discard_the_pending_date() {
        let (mut a, tmp) = app(false);
        put(tmp.path(), "proj", "stale", "N004-paused.md", "");
        a.relist();
        assert!(!listed(&a).contains("STALE"), "stale starts hidden");
        key(&mut a, KeyCode::Char('v'));
        key(&mut a, KeyCode::Left);
        assert_eq!(key(&mut a, KeyCode::Char('s')), vec![Effect::Relist]);
        assert!(matches!(a.mode, Mode::Normal));
        assert_eq!(a.opts.recent, 7, "the pending date is dropped");
        a.relist();
        assert!(listed(&a).contains("STALE (1)\n  N004 paused\nTODO (3)"));

        key(&mut a, KeyCode::Char('v'));
        key(&mut a, KeyCode::Left);
        assert_eq!(key(&mut a, KeyCode::Char('d')), vec![Effect::Relist]);
        assert!(matches!(a.mode, Mode::Normal));
        assert_eq!(a.opts.recent, 7);
        a.relist();
        let today = Date::today().dd_mm();
        assert!(listed(&a).contains(&format!("  H010 busy ({today})")));
        assert!(a.opts.dates && a.opts.stale);

        a.opts.recent = 0;
        a.relist();
        assert!(!listed(&a).contains("DONE"), "an empty window hides done");
    }

    #[test]
    fn other_keys_do_nothing_in_the_view_menu() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Char('v'));
        for code in [
            KeyCode::Char('q'),
            KeyCode::Char('l'),
            KeyCode::Char('v'),
            KeyCode::Down,
            KeyCode::Tab,
        ] {
            assert_eq!(key(&mut a, code), vec![], "{code:?}");
            assert_eq!(pending(&a), Some(7), "{code:?}");
        }
        assert_eq!(a.cursor, None);
    }

    #[test]
    fn a_relist_keeps_the_view_menu_open() {
        let (mut a, tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        key(&mut a, KeyCode::Char('v'));
        key(&mut a, KeyCode::Left);
        fs::remove_file(tmp.path().join("proj/todo/N001-alpha.md")).unwrap();
        a.relist();
        assert_eq!(on(&a), Some("0:N002".into()));
        assert_eq!(pending(&a), Some(8), "not tied to a task");
    }

    #[test]
    fn unbound_keys_do_nothing_and_q_quits() {
        let (mut a, _tmp) = app(false);
        assert_eq!(key(&mut a, KeyCode::Char('l')), vec![], "no lab tags");
        assert_eq!(key(&mut a, KeyCode::Char('q')), vec![Effect::Quit]);
    }

    #[test]
    fn alt_keys_are_tmuxs_and_ctrl_c_quits() {
        let (mut a, _tmp) = app(false);
        let alt_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT);
        assert_eq!(a.on_key(alt_q, Instant::now()), vec![]);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(a.on_key(ctrl_c, Instant::now()), vec![Effect::Quit]);
    }

    #[test]
    fn the_cursor_follows_its_task_across_a_reprioritize() {
        let (mut a, tmp) = app(false);
        for _ in 0..3 {
            key(&mut a, KeyCode::Down);
        }
        assert_eq!(on(&a), Some("0:N002".into()));
        let todo = tmp.path().join("proj/todo");
        fs::rename(todo.join("N002-beta.md"), todo.join("A002-beta.md")).unwrap();
        a.relist();
        assert_eq!(on(&a), Some("0:A002".into()));
        assert_eq!(a.cursor.as_ref().unwrap().row, 3, "sorted to the top");
    }

    #[test]
    fn the_cursor_follows_its_task_across_a_rename() {
        let (mut a, tmp) = app(false);
        put(tmp.path(), "proj", "todo", "N002-delta.md", "");
        a.relist();
        for _ in 0..3 {
            key(&mut a, KeyCode::Down);
        }
        assert_eq!(a.cursor_task().unwrap().1.slug, "beta");
        key(&mut a, KeyCode::Char('r'));
        for _ in 0..4 {
            key(&mut a, KeyCode::Backspace);
        }
        chars(&mut a, "Zeta (API)!");
        let Some(Effect::Run(job)) = key(&mut a, KeyCode::Enter).into_iter().next() else {
            panic!("no rename job")
        };
        let todo = tmp.path().join("proj/todo");
        fs::rename(todo.join("N002-beta.md"), todo.join("N002-zeta-api.md")).unwrap();

        a.relist();
        assert_eq!(a.cursor.as_ref().unwrap().key.slug, "beta");
        assert_eq!(
            a.on_job_done(
                job,
                Ok("--- N002-beta.md -> N002-zeta-api.md (todo) ---\n".into()),
                Instant::now(),
            ),
            vec![Effect::Relist]
        );
        a.relist();
        assert_eq!(a.cursor_task().unwrap().1.slug, "zeta-api");
        assert!(a.pending.is_empty());
    }

    #[test]
    fn a_cursor_whose_task_left_the_view_stays_on_its_row() {
        let (mut a, tmp) = app(false);
        for _ in 0..3 {
            key(&mut a, KeyCode::Down);
        }
        assert_eq!(on(&a), Some("0:N002".into()));
        fs::remove_file(tmp.path().join("proj/todo/N002-beta.md")).unwrap();
        a.relist();
        assert_eq!(on(&a), Some("0:N003".into()));
        fs::remove_dir_all(tmp.path().join("proj")).unwrap();
        fs::create_dir_all(tmp.path().join("proj")).unwrap();
        a.relist();
        assert_eq!(listed(&a), "(none)");
        assert_eq!(a.cursor, None);
    }

    #[test]
    fn a_move_offers_only_what_the_move_takes() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001, todo
        key(&mut a, KeyCode::Char('m'));
        assert!(matches!(a.mode, Mode::Move(_)));
        assert_eq!(
            key(&mut a, KeyCode::Char('s')),
            vec![],
            "stale is only for active tasks"
        );
        assert_eq!(key(&mut a, KeyCode::Char('t')), vec![], "already in todo");
        assert_eq!(key(&mut a, KeyCode::Char('x')), vec![]);
        assert!(matches!(a.mode, Mode::Move(_)));
        key(&mut a, KeyCode::Esc);
        assert!(matches!(a.mode, Mode::Normal));
        assert_eq!(on(&a), Some("0:N001".into()));
    }

    #[test]
    fn a_move_queues_the_move_and_slides_the_cursor_to_the_next_row() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        key(&mut a, KeyCode::Char('m'));
        let calls = jobs(key(&mut a, KeyCode::Char('d')));
        assert_eq!(
            calls,
            vec![Call::Move {
                project: "proj".into(),
                file: "N001-alpha.md".into(),
                to: Status::Done
            }]
        );
        assert!(matches!(a.mode, Mode::Normal));
        assert_eq!(
            on(&a),
            Some("0:N002".into()),
            "triage is repeated keystrokes"
        );
        assert_eq!(a.in_flight, 1);
        assert!(a.is_pending(
            0,
            &TaskKey {
                id: "001".into(),
                slug: "alpha".into()
            }
        ));

        // The same keystrokes again act on the next task.
        key(&mut a, KeyCode::Char('m'));
        let calls = jobs(key(&mut a, KeyCode::Char('c')));
        assert_eq!(
            calls,
            vec![Call::Move {
                project: "proj".into(),
                file: "N002-beta.md".into(),
                to: Status::Canceled
            }]
        );
        assert_eq!(on(&a), Some("0:N003".into()));

        // Its section moved away, the next row below takes the cursor.
        key(&mut a, KeyCode::Char('m'));
        key(&mut a, KeyCode::Char('d'));
        assert_eq!(on(&a), Some("0:N050".into()));
    }

    #[test]
    fn moving_the_last_of_a_section_lands_on_the_one_above() {
        let (mut a, _tmp) = app(false);
        for _ in 0..4 {
            key(&mut a, KeyCode::Down); // N003
        }
        key(&mut a, KeyCode::Char('m'));
        key(&mut a, KeyCode::Char('d'));
        assert_eq!(on(&a), Some("0:N002".into()));
    }

    #[test]
    fn after_the_move_lands_the_cursor_stays_on_the_row_that_slid_in() {
        let (mut a, tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        let row = a.cursor.as_ref().unwrap().row;
        key(&mut a, KeyCode::Char('m'));
        let effects = key(&mut a, KeyCode::Char('d'));
        let Some(Effect::Run(job)) = effects.into_iter().next() else {
            panic!("no job")
        };
        assert_eq!(
            a.on_job_done(job, Ok(String::new()), Instant::now()),
            vec![Effect::Relist]
        );
        assert_eq!(a.in_flight, 0);
        assert!(a.pending.is_empty());
        let proj = tmp.path().join("proj");
        fs::rename(
            proj.join("todo/N001-alpha.md"),
            proj.join("done/N001-alpha.md"),
        )
        .unwrap();
        a.relist();
        assert!(listed(&a).contains("DONE (2)\n"), "{}", listed(&a));
        assert_eq!(on(&a), Some("0:N002".into()));
        assert_eq!(a.cursor.as_ref().unwrap().row, row);
        assert_eq!(
            a.message.as_ref().map(|m| m.text.as_str()),
            Some("moved N001 to done")
        );
    }

    #[test]
    fn an_active_task_can_go_stale() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down); // H010, active
        key(&mut a, KeyCode::Char('m'));
        let calls = jobs(key(&mut a, KeyCode::Char('s')));
        assert_eq!(
            calls,
            vec![Call::Move {
                project: "proj".into(),
                file: "H010-busy.md".into(),
                to: Status::Stale
            }]
        );
    }

    #[test]
    fn a_menu_closes_when_its_task_leaves_the_cursor() {
        let (mut a, tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        key(&mut a, KeyCode::Char('m'));
        fs::remove_file(tmp.path().join("proj/todo/N001-alpha.md")).unwrap();
        a.relist();
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[test]
    fn a_failed_job_shows_its_error() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Char('m'));
        let Some(Effect::Run(job)) = key(&mut a, KeyCode::Char('d')).into_iter().next() else {
            panic!()
        };
        let now = Instant::now();
        a.on_job_done(job.clone(), Err("error: push rejected".into()), now);
        let m = a.message.as_ref().unwrap();
        assert!(m.error);
        assert_eq!(m.text, "error: push rejected");
        // A later success does not bury it.
        a.in_flight = 1;
        a.on_job_done(job, Ok(String::new()), now);
        assert_eq!(a.message.as_ref().unwrap().text, "error: push rejected");
        a.tick(now + ERROR_FOR);
        assert!(a.message.is_none());
    }

    #[test]
    fn priority_takes_any_letter_and_refuses_closed_tasks() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        key(&mut a, KeyCode::Char('p'));
        assert!(matches!(a.mode, Mode::Prio(_)));
        assert_eq!(key(&mut a, KeyCode::Char('1')), vec![]);
        let calls = jobs(key(&mut a, KeyCode::Char('h')));
        assert_eq!(
            calls,
            vec![Call::Reprioritize {
                project: "proj".into(),
                file: "N001-alpha.md".into(),
                letter: 'H'
            }]
        );
        assert!(matches!(a.mode, Mode::Normal));

        key(&mut a, KeyCode::Char('p'));
        key(&mut a, KeyCode::Esc);
        assert!(matches!(a.mode, Mode::Normal));

        key(&mut a, KeyCode::Char('p'));
        assert_eq!(jobs(key(&mut a, KeyCode::Char('n'))), vec![], "already N");

        for _ in 0..5 {
            key(&mut a, KeyCode::Down); // N050, done
        }
        key(&mut a, KeyCode::Char('p'));
        assert!(matches!(a.mode, Mode::Normal));
        assert!(a.message.as_ref().unwrap().text.contains("N050 is done"));
    }

    #[test]
    fn rename_edits_the_slug_and_queues_in_the_tasks_project() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Right);
        let task_key = a.cursor_task().unwrap().1.key();
        key(&mut a, KeyCode::Char('r'));
        let Mode::Form(f) = &a.mode else {
            panic!("no rename form")
        };
        assert_eq!(f.title.iter().collect::<String>(), "left-pad");
        assert_eq!(f.pos, f.title.len());
        key(&mut a, KeyCode::Home);
        key(&mut a, KeyCode::Left);
        key(&mut a, KeyCode::Tab);
        key(&mut a, KeyCode::BackTab);
        key(&mut a, KeyCode::Tab);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Up);
        chars(&mut a, "New ");

        assert_eq!(
            key(&mut a, KeyCode::Enter),
            vec![Effect::Run(Job {
                call: Call::Rename {
                    project: "widget".into(),
                    file: "N007-left-pad.md".into(),
                    title: "New left-pad".into(),
                },
                col: 1,
                key: Some(task_key.clone()),
                done: "renamed left-pad → new-left-pad".into(),
            })]
        );
        assert!(matches!(a.mode, Mode::Normal));
        assert!(a.is_pending(1, &task_key));
    }

    #[test]
    fn rename_refuses_a_closed_task() {
        let (mut a, _tmp) = app(false);
        for _ in 0..5 {
            key(&mut a, KeyCode::Down);
        }
        assert_eq!(key(&mut a, KeyCode::Char('r')), vec![]);
        assert!(matches!(a.mode, Mode::Normal));
        assert!(a.message.as_ref().unwrap().text.contains("N050 is done"));
    }

    #[test]
    fn an_empty_rename_waits_for_a_title() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Char('r'));
        for _ in 0..4 {
            key(&mut a, KeyCode::Backspace);
        }
        assert_eq!(key(&mut a, KeyCode::Enter), vec![]);
        assert!(matches!(&a.mode, Mode::Form(f) if f.title.is_empty()));
    }

    /// The cursor on N002-beta with its rename form open.
    fn renaming_beta() -> (App, crate::testutil::TempDir) {
        let (mut a, tmp) = app(false);
        for _ in 0..3 {
            key(&mut a, KeyCode::Down);
        }
        assert_eq!(a.cursor_task().unwrap().1.slug, "beta");
        key(&mut a, KeyCode::Char('r'));
        (a, tmp)
    }

    #[test]
    fn an_unchanged_slug_renames_nothing() {
        let (mut a, _tmp) = renaming_beta();
        chars(&mut a, " !");
        assert_eq!(key(&mut a, KeyCode::Enter), vec![]);
        assert!(matches!(a.mode, Mode::Normal));
        assert!(
            a.message
                .as_ref()
                .unwrap()
                .text
                .contains("already has slug beta")
        );
        assert_eq!(a.in_flight, 0);
    }

    #[test]
    fn a_failed_rename_keeps_the_cursor_on_its_task() {
        let (mut a, _tmp) = renaming_beta();
        chars(&mut a, "-two");
        let Some(Effect::Run(job)) = key(&mut a, KeyCode::Enter).into_iter().next() else {
            panic!("no rename job")
        };
        a.on_job_done(job, Err("error: push rejected".into()), Instant::now());
        a.relist();
        assert!(a.pending.is_empty());
        assert_eq!(a.cursor_task().unwrap().1.slug, "beta");
        assert!(a.message.as_ref().unwrap().error);
    }

    #[test]
    fn a_rename_form_closes_when_its_task_leaves() {
        let (mut a, tmp) = renaming_beta();
        fs::remove_file(tmp.path().join("proj/todo/N002-beta.md")).unwrap();
        a.relist();
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[test]
    fn the_second_columns_task_is_acted_on_in_its_project() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Right); // N007, widget
        key(&mut a, KeyCode::Char('p'));
        assert!(matches!(a.mode, Mode::Prio(_)));
        assert_eq!(
            jobs(key(&mut a, KeyCode::Char('h'))),
            vec![Call::Reprioritize {
                project: "widget".into(),
                file: "N007-left-pad.md".into(),
                letter: 'H'
            }]
        );
        key(&mut a, KeyCode::Char('m'));
        assert!(matches!(a.mode, Mode::Move(_)));
        assert_eq!(
            jobs(key(&mut a, KeyCode::Char('d'))),
            vec![Call::Move {
                project: "widget".into(),
                file: "N007-left-pad.md".into(),
                to: Status::Done
            }]
        );
    }

    #[test]
    fn the_timeout_closes_row_menus_and_keeps_forms_and_the_view_menu() {
        let t0 = Instant::now();
        let later = t0 + CURSOR_TIMEOUT;
        for (open, survives) in [('m', false), ('p', false), ('n', true), ('v', true)] {
            let (mut a, _tmp) = app(false);
            a.on_key(KeyEvent::from(KeyCode::Down), t0);
            a.on_key(KeyEvent::from(KeyCode::Down), t0); // N001
            a.on_key(KeyEvent::from(KeyCode::Char(open)), t0);
            a.tick(later);
            assert_eq!(!matches!(a.mode, Mode::Normal), survives, "{open}");
            assert_eq!(a.cursor.is_some(), survives, "{open}: the cursor");
        }
    }

    #[test]
    fn the_form_creates_in_the_cursors_column() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Char('n'));
        let Mode::Form(f) = &a.mode else {
            panic!("no form")
        };
        assert_eq!((f.col, f.focus), (0, FormFocus::Title));
        chars(&mut a, "fix the sensor");
        let calls = jobs(key(&mut a, KeyCode::Enter));
        assert_eq!(
            calls,
            vec![Call::Create {
                project: "proj".into(),
                letter: 'N',
                title: "fix the sensor".into(),
                body: String::new(),
            }]
        );

        key(&mut a, KeyCode::Right); // cursor into the second column
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "x");
        let calls = jobs(key(&mut a, KeyCode::Enter));
        assert_eq!(
            calls,
            vec![Call::Create {
                project: "widget".into(),
                letter: 'N',
                title: "x".into(),
                body: String::new(),
            }]
        );
    }

    #[test]
    fn the_form_edits_its_title_and_letter() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "ac");
        key(&mut a, KeyCode::Left);
        chars(&mut a, "b"); // abc
        key(&mut a, KeyCode::Home);
        key(&mut a, KeyCode::Delete); // bc
        key(&mut a, KeyCode::End);
        key(&mut a, KeyCode::Backspace); // b
        chars(&mut a, "ee"); // bee
        key(&mut a, KeyCode::Home);
        key(&mut a, KeyCode::Left); // into prio
        chars(&mut a, "x1"); // X; the digit does nothing there
        key(&mut a, KeyCode::Right); // back to the title's start
        chars(&mut a, "a "); // a bee
        key(&mut a, KeyCode::Tab); // to widget
        let Mode::Form(f) = &a.mode else { panic!() };
        assert_eq!(
            (f.title.iter().collect::<String>(), f.pos, f.col),
            ("a bee".into(), 2, 1)
        );
        let calls = jobs(key(&mut a, KeyCode::Enter));
        assert_eq!(
            calls,
            vec![Call::Create {
                project: "widget".into(),
                letter: 'X',
                title: "a bee".into(),
                body: String::new(),
            }]
        );
    }

    #[test]
    fn a_blank_title_submits_nothing_and_esc_cancels() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "  ");
        assert_eq!(key(&mut a, KeyCode::Enter), vec![]);
        assert!(matches!(a.mode, Mode::Form(_)));
        key(&mut a, KeyCode::Tab); // no second project: nothing to flip to
        let Mode::Form(f) = &a.mode else { panic!() };
        assert_eq!(f.col, 0);
        key(&mut a, KeyCode::Esc);
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[test]
    fn a_description_does_not_supply_a_title() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        key(&mut a, KeyCode::Down);
        chars(&mut a, "some text");
        assert_eq!(key(&mut a, KeyCode::Enter), vec![]);
        assert!(matches!(a.mode, Mode::Form(_)));
        key(&mut a, KeyCode::Esc);
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[test]
    fn a_title_with_no_slug_keeps_the_form_and_its_description() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "!!!");
        key(&mut a, KeyCode::Down);
        chars(&mut a, "keep me");
        assert_eq!(key(&mut a, KeyCode::Enter), vec![]);
        let Mode::Form(f) = &a.mode else {
            panic!("the form closed")
        };
        let FormKind::Create { description, .. } = &f.kind else {
            panic!("not a create form")
        };
        assert_eq!(description.text.iter().collect::<String>(), "keep me");
    }

    #[test]
    fn the_form_keeps_both_text_cursors_and_submits_the_trimmed_description() {
        let (mut a, _tmp) = app(true);
        key(&mut a, KeyCode::Char('n'));
        key(&mut a, KeyCode::Left);
        chars(&mut a, "h");
        key(&mut a, KeyCode::Up);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Left);
        chars(&mut a, "  mark two  ");
        key(&mut a, KeyCode::Home);
        key(&mut a, KeyCode::Right);
        key(&mut a, KeyCode::Right);
        key(&mut a, KeyCode::Delete);
        chars(&mut a, "p");
        key(&mut a, KeyCode::End);
        key(&mut a, KeyCode::Backspace);
        key(&mut a, KeyCode::Left);

        key(&mut a, KeyCode::Up);
        chars(&mut a, "ab");
        key(&mut a, KeyCode::Left);
        key(&mut a, KeyCode::Down);
        chars(&mut a, "!");
        key(&mut a, KeyCode::Up);
        chars(&mut a, "x");
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Tab);
        assert_eq!(
            jobs(key(&mut a, KeyCode::Enter)),
            vec![Call::Create {
                project: "widget".into(),
                letter: 'H',
                title: "axb".into(),
                body: "park two!".into(),
            }]
        );
    }

    #[test]
    fn letters_in_the_form_are_text_not_commands() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        assert_eq!(key(&mut a, KeyCode::Char('q')), vec![]);
        let Mode::Form(f) = &a.mode else { panic!() };
        assert_eq!(f.title, vec!['q']);
    }

    fn chord(a: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
        a.on_key(KeyEvent::new(code, modifiers), Instant::now())
    }

    const ALT: KeyModifiers = KeyModifiers::ALT;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;

    /// The focused text field's text, `|` at its cursor.
    fn field(a: &App) -> String {
        let Mode::Form(f) = &a.mode else {
            panic!("no form")
        };
        let (text, pos) = match (&f.kind, f.focus) {
            (FormKind::Create { description, .. }, FormFocus::Description) => {
                (&description.text, description.pos)
            }
            _ => (&f.title, f.pos),
        };
        let mut shown: String = text[..pos].iter().collect();
        shown.push('|');
        shown.extend(&text[pos..]);
        shown
    }

    #[test]
    fn every_ctrl_backspace_encoding_deletes_a_word_back() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "src/app.rs");
        chord(&mut a, KeyCode::Backspace, ALT);
        assert_eq!(field(&a), "src/app.|");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "src/app|");
        chord(&mut a, KeyCode::Char('h'), CTRL);
        assert_eq!(field(&a), "src/|");

        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "foo bar  ");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "foo |");
        key(&mut a, KeyCode::Home);
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "|foo ", "nothing before the start");

        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "a::b->c");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "a::b->|");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "a::b|");
        key(&mut a, KeyCode::Left);
        chord(&mut a, KeyCode::Char('d'), ALT);
        assert_eq!(field(&a), "a::|");
        key(&mut a, KeyCode::Home);
        chord(&mut a, KeyCode::Right, CTRL);
        chord(&mut a, KeyCode::Char('d'), ALT);
        assert_eq!(field(&a), "a|");
    }

    #[test]
    fn every_ctrl_delete_encoding_deletes_a_word_forward() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "  foo.bar_baz qux");
        key(&mut a, KeyCode::Home);
        chord(&mut a, KeyCode::Char('d'), ALT);
        assert_eq!(field(&a), "|.bar_baz qux");
        chord(&mut a, KeyCode::Delete, CTRL);
        assert_eq!(field(&a), "|bar_baz qux");
        chord(&mut a, KeyCode::Delete, CTRL);
        assert_eq!(field(&a), "| qux");
        key(&mut a, KeyCode::End);
        chord(&mut a, KeyCode::Char('d'), ALT);
        assert_eq!(field(&a), " qux|", "nothing after the end");
    }

    #[test]
    fn ctrl_arrows_move_by_word_and_stay_in_the_title() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "fix app.rs now");
        chord(&mut a, KeyCode::Left, CTRL);
        assert_eq!(field(&a), "fix app.rs |now");
        chord(&mut a, KeyCode::Left, CTRL);
        assert_eq!(field(&a), "fix app.|rs now");
        key(&mut a, KeyCode::Home);
        chord(&mut a, KeyCode::Left, CTRL);
        let Mode::Form(f) = &a.mode else { panic!() };
        assert_eq!(f.focus, FormFocus::Title, "no hop to the prio box");
        chord(&mut a, KeyCode::Right, CTRL);
        assert_eq!(field(&a), "fix| app.rs now");
        chord(&mut a, KeyCode::Right, CTRL);
        assert_eq!(field(&a), "fix app|.rs now");
    }

    #[test]
    fn the_word_keys_work_in_the_description_and_the_rename_box() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        key(&mut a, KeyCode::Down);
        chars(&mut a, "hello big world");
        chord(&mut a, KeyCode::Left, CTRL);
        chord(&mut a, KeyCode::Backspace, ALT);
        assert_eq!(field(&a), "hello |world");
        chord(&mut a, KeyCode::Left, CTRL);
        chord(&mut a, KeyCode::Char('d'), ALT);
        assert_eq!(field(&a), "| world");
        chord(&mut a, KeyCode::Right, CTRL);
        assert_eq!(field(&a), " world|");

        let (mut a, _tmp) = renaming_beta();
        chars(&mut a, "-two");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "beta-|");
    }

    #[test]
    fn only_the_word_chords_reach_a_form_and_ctrl_c_still_quits() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "x ab");
        chord(&mut a, KeyCode::Char('q'), ALT);
        chord(&mut a, KeyCode::Char('a'), CTRL);
        chord(&mut a, KeyCode::Char('x'), CTRL | ALT);
        assert_eq!(field(&a), "x ab|");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "x |");
        chars(&mut a, "ab");

        key(&mut a, KeyCode::Home);
        key(&mut a, KeyCode::Left); // into prio
        chord(&mut a, KeyCode::Char('d'), ALT);
        chord(&mut a, KeyCode::Char('w'), CTRL);
        chord(&mut a, KeyCode::Right, CTRL);
        let Mode::Form(f) = &a.mode else { panic!() };
        assert_eq!(f.focus, FormFocus::Prio, "Ctrl+Right is no Right");
        assert!(matches!(f.kind, FormKind::Create { letter: 'N', .. }));
        assert_eq!(f.title.iter().collect::<String>(), "x ab");

        assert_eq!(chord(&mut a, KeyCode::Char('c'), CTRL), vec![Effect::Quit]);
    }

    #[test]
    fn word_chords_act_only_in_a_form() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        let before = a.cursor.clone();
        assert_eq!(chord(&mut a, KeyCode::Char('w'), CTRL), vec![]);
        assert_eq!(chord(&mut a, KeyCode::Down, CTRL), vec![]);
        assert_eq!(chord(&mut a, KeyCode::Char('d'), ALT), vec![]);
        assert_eq!(a.cursor, before);
        assert!(matches!(a.mode, Mode::Normal));
        key(&mut a, KeyCode::Down); // N001
        key(&mut a, KeyCode::Char('m'));
        assert_eq!(
            chord(&mut a, KeyCode::Char('d'), ALT),
            vec![],
            "Alt+d is no move to done"
        );
        assert!(matches!(a.mode, Mode::Move(_)));
        key(&mut a, KeyCode::Esc);
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "a b");
        chord(&mut a, KeyCode::Char('w'), CTRL);
        assert_eq!(field(&a), "a |");
    }

    /// The description's rows at `width` cells, as drawn.
    fn wrapped(text: &str, width: usize) -> Vec<String> {
        let mut d = Description::new();
        d.text = text.chars().collect();
        d.width = width;
        let (starts, _, _) = d.layout();
        let ends = starts.iter().skip(1).copied().chain([d.text.len()]);
        starts
            .iter()
            .zip(ends)
            .map(|(&s, e)| d.text[s..e].iter().collect())
            .collect()
    }

    #[test]
    fn the_description_wraps_between_words() {
        assert_eq!(wrapped("hello world foo", 10), ["hello ", "world foo"]);
        assert_eq!(wrapped("a bbb cc", 4), ["a ", "bbb ", "cc"]);
        assert_eq!(wrapped("abcd 界界界", 10), ["abcd ", "界界界"]);
        assert_eq!(wrapped("aa bb-cc", 6), ["aa ", "bb-cc"], "spaces only");
    }

    #[test]
    fn a_word_wider_than_a_row_starts_a_row_then_breaks_per_character() {
        assert_eq!(
            wrapped("ab abcdefghijkl x", 10),
            ["ab ", "abcdefghij", "kl x"]
        );
        assert_eq!(wrapped("abcdefghijkl", 10), ["abcdefghij", "kl"]);
    }

    #[test]
    fn a_space_past_a_full_row_starts_the_next_one() {
        assert_eq!(wrapped("xy abcde fg", 5), ["xy ", "abcde", " fg"]);
        assert_eq!(wrapped("hello abcd", 10), ["hello abcd", ""]);
    }

    #[test]
    fn creating_a_task_keeps_the_cursor_where_it_was() {
        let (mut a, tmp) = app(false);
        for _ in 0..3 {
            key(&mut a, KeyCode::Down);
        }
        assert_eq!(on(&a), Some("0:N002".into()));
        key(&mut a, KeyCode::Char('n'));
        chars(&mut a, "new one");
        let Some(Effect::Run(job)) = key(&mut a, KeyCode::Enter).into_iter().next() else {
            panic!()
        };
        a.on_job_done(
            job,
            Ok("--- Created: proj/A009-new-one.md ---\n".into()),
            Instant::now(),
        );
        assert_eq!(a.message.as_ref().unwrap().text, "created A009-new-one");
        put(tmp.path(), "proj", "todo", "A009-new-one.md", "");
        a.relist();
        assert!(listed(&a).contains("TODO (4)\n  A009 new-one\n"));
        assert_eq!(on(&a), Some("0:N002".into()));
    }

    #[test]
    fn enter_on_a_row_opens_the_editor() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        let effects = key(&mut a, KeyCode::Enter);
        assert!(
            matches!(effects.as_slice(), [Effect::Edit(_)]),
            "{effects:?}"
        );
    }

    #[test]
    fn e_on_a_row_does_nothing() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        assert_eq!(key(&mut a, KeyCode::Char('e')), vec![]);
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[test]
    fn editing_needs_an_editor() {
        let (mut a, _tmp) = app(false);
        a.editor = None;
        key(&mut a, KeyCode::Down);
        assert_eq!(key(&mut a, KeyCode::Enter), vec![]);
        let m = a.message.as_ref().unwrap();
        assert!(
            m.error && m.text.contains("export EDITOR=micro"),
            "{}",
            m.text
        );
    }

    fn edit_of(a: &mut App) -> Edit {
        match key(a, KeyCode::Enter).into_iter().next() {
            Some(Effect::Edit(e)) => e,
            other => panic!("no edit: {other:?}"),
        }
    }

    #[test]
    fn an_edit_that_changed_the_file_is_committed() {
        let (mut a, tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        let edit = edit_of(&mut a);
        assert_eq!(
            (edit.editor.as_str(), edit.path.clone()),
            ("micro", tmp.path().join("proj/todo/N001-alpha.md"))
        );
        fs::write(&edit.path, "# Alpha\n\nedited\n").unwrap();
        let calls = jobs(a.after_edit(edit, Ok(ExitStatus::from_raw(0)), Instant::now()));
        assert_eq!(
            calls,
            vec![Call::Commit {
                message: "Edit: alpha".into()
            }]
        );
    }

    #[test]
    fn an_unchanged_edit_commits_nothing() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        let edit = edit_of(&mut a);
        assert_eq!(
            a.after_edit(edit, Ok(ExitStatus::from_raw(0)), Instant::now()),
            vec![]
        );
        assert!(a.message.is_none());
    }

    #[test]
    fn a_failed_editor_says_so() {
        let (mut a, _tmp) = app(false);
        key(&mut a, KeyCode::Down);
        let edit = edit_of(&mut a);
        a.after_edit(
            edit.clone(),
            Ok(ExitStatus::from_raw(1 << 8)),
            Instant::now(),
        );
        assert!(a.message.as_ref().unwrap().text.contains("micro exited"));
        let gone = io::Error::from(io::ErrorKind::NotFound);
        a.after_edit(edit, Err(gone), Instant::now());
        assert!(
            a.message
                .as_ref()
                .unwrap()
                .text
                .contains("cannot run micro")
        );
    }

    #[test]
    fn an_edit_of_a_task_moved_while_open_commits_nothing() {
        let (mut a, tmp) = app(false);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // N001
        let edit = edit_of(&mut a);
        let done = tmp.path().join("proj/done/N001-alpha.md");
        fs::rename(&edit.path, &done).unwrap();
        assert_eq!(
            a.after_edit(edit.clone(), Ok(ExitStatus::from_raw(0)), Instant::now()),
            vec![]
        );
        assert!(
            a.message
                .as_ref()
                .unwrap()
                .text
                .contains("moved while open")
        );

        // The editor wrote its buffer back to the old path: now in two places.
        fs::write(&edit.path, "# Alpha\n\nedited\n").unwrap();
        assert_eq!(
            a.after_edit(edit, Ok(ExitStatus::from_raw(0)), Instant::now()),
            vec![]
        );
        assert!(
            a.message.as_ref().unwrap().text.contains("todo/ and done/"),
            "{}",
            a.message.as_ref().unwrap().text
        );
    }
}
