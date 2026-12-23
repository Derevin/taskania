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
use crate::engine::{self, Call};
use crate::listing::{self, Row, Spec, Status, Task, TaskKey};
use crate::tasks::{self, Progress, slugify};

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
        let (name, path) = (task.name(), self.task_path(col, task));
        let Some(editor) = self.editor.clone() else {
            self.error(engine::NO_EDITOR, now);
            return vec![];
        };
        let before = fs::read(&path).ok();
        vec![Effect::Edit(Edit {
            editor,
            path,
            col,
            name,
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
        match tasks::edited(&edit.path, edit.before.as_deref()) {
            Err(e) => self.error(e, now),
            Ok(true) => {
                let call = Call::Commit {
                    message: tasks::edit_message(&edit.path),
                };
                let done = format!("committed edit of {}", edit.name);
                return self.queue(Job {
                    call,
                    col: edit.col,
                    key: None,
                    done,
                });
            }
            Ok(false) => {
                if let Some(e) = engine::editor_failure(&edit.editor, status) {
                    self.error(e, now);
                }
            }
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
    use crate::testutil::{
        PROJ, TempDir, WIDGET, app, app_on, check, create, cursor_to, form, job, keys, keys_at,
        message, put,
    };
    use std::os::unix::process::ExitStatusExt;

    /// A column's rows, as drawn.
    fn listed(a: &App, col: usize) -> String {
        let rows: Vec<&str> = a.columns[col].rows.iter().map(|r| &*r.text).collect();
        rows.join("\n")
    }

    /// The cursor's column and task, "0:N001".
    fn at(a: &App) -> String {
        a.cursor_task()
            .map_or("hidden".into(), |(col, t)| format!("{col}:{}", t.name()))
    }

    fn slug(a: &App) -> &str {
        &a.cursor_task().unwrap().1.slug
    }

    fn mode(a: &App) -> &'static str {
        match a.mode {
            Mode::Normal => "normal",
            Mode::Move(_) => "move",
            Mode::Prio(_) => "prio",
            Mode::Form(_) => "form",
            Mode::View { .. } => "view",
        }
    }

    /// The view menu's pending window.
    fn pending_days(a: &App) -> Option<u32> {
        match a.mode {
            Mode::View { recent } => Some(recent),
            _ => None,
        }
    }

    /// The focused field, named unless it is the title, `|` at a text field's
    /// cursor.
    fn field(a: &App) -> String {
        let f = form(a);
        let (name, text, pos) = match (&f.kind, f.focus) {
            (FormKind::Create { letter, .. }, FormFocus::Prio) => return format!("prio: {letter}"),
            (FormKind::Create { description: d, .. }, FormFocus::Description) => {
                ("description: ", &d.text, d.pos)
            }
            _ => ("", &f.title, f.pos),
        };
        let part = |chars: &[char]| chars.iter().collect::<String>();
        format!("{name}{}|{}", part(&text[..pos]), part(&text[pos..]))
    }

    fn move_to(project: &str, file: &str, to: Status) -> Call {
        Call::Move {
            project: project.into(),
            file: file.into(),
            to,
        }
    }

    fn reprioritize(project: &str, file: &str, letter: char) -> Call {
        Call::Reprioritize {
            project: project.into(),
            file: file.into(),
            letter,
        }
    }

    fn rename(project: &str, file: &str, title: &str) -> Call {
        Call::Rename {
            project: project.into(),
            file: file.into(),
            title: title.into(),
        }
    }

    // --- columns and relisting

    #[test]
    fn the_columns_list_the_task_files() {
        let (a, _tmp) = app(true);
        assert_eq!([listed(&a, 0), listed(&a, 1)], [PROJ, WIDGET]);
    }

    #[test]
    fn a_missing_project_lists_as_its_error() {
        let (mut a, tmp) = app(false);
        let dir = tmp.path().join("proj");
        fs::remove_dir_all(&dir).unwrap();
        a.relist();
        let want = format!("error: tasks dir not found: {}", dir.display());
        assert_eq!(listed(&a, 0), want);
    }

    #[test]
    fn the_cursor_follows_its_task_across_a_reprioritize() {
        let (mut a, tmp) = app_on(false, "N002");
        let todo = tmp.path().join("proj/todo");
        fs::rename(todo.join("N002-beta.md"), todo.join("A002-beta.md")).unwrap();
        a.relist();
        assert_eq!(at(&a), "0:A002");
        assert_eq!(a.cursor.unwrap().row, 3, "sorted to the top");
    }

    #[test]
    fn the_cursor_follows_its_task_across_a_rename() {
        let (mut a, tmp) = app(false);
        // A second N002, so that the id alone does not name the task.
        put(tmp.path(), "proj", "todo", "N002-delta.md", "");
        a.relist();
        cursor_to(&mut a, "N002");
        assert_eq!(slug(&a), "beta");
        let renamed = job(keys(&mut a, "r⌫⌫⌫⌫Zeta (API)!⏎"));
        let todo = tmp.path().join("proj/todo");
        fs::rename(todo.join("N002-beta.md"), todo.join("N002-zeta-api.md")).unwrap();

        // A poll lists the new name before the job reports.
        a.relist();
        assert_eq!(a.cursor.as_ref().unwrap().key.slug, "beta");
        let out = "--- N002-beta.md -> N002-zeta-api.md (todo) ---\n".into();
        let effects = a.on_job_done(renamed, Ok(out), Instant::now());
        assert_eq!(effects, [Effect::Relist]);
        a.relist();
        assert_eq!(slug(&a), "zeta-api");
        assert!(a.pending.is_empty());
    }

    #[test]
    fn a_cursor_whose_task_left_the_view_stays_on_its_row() {
        let (mut a, tmp) = app_on(false, "N002");
        let proj = tmp.path().join("proj");
        fs::remove_file(proj.join("todo/N002-beta.md")).unwrap();
        a.relist();
        assert_eq!(at(&a), "0:N003");
        fs::remove_dir_all(&proj).unwrap();
        fs::create_dir_all(&proj).unwrap();
        a.relist();
        assert_eq!(listed(&a, 0), "(none)");
        assert_eq!(a.cursor, None);
    }

    #[test]
    fn a_row_menu_closes_when_its_task_leaves() {
        check([("m", "normal"), ("r", "normal")], |open| {
            let (mut a, tmp) = app_on(false, "N002");
            keys(&mut a, open);
            assert_ne!(mode(&a), "normal");
            fs::remove_file(tmp.path().join("proj/todo/N002-beta.md")).unwrap();
            a.relist();
            mode(&a)
        });
    }

    #[test]
    fn a_relist_keeps_the_view_menu_open() {
        let (mut a, tmp) = app_on(false, "N001");
        keys(&mut a, "v←");
        fs::remove_file(tmp.path().join("proj/todo/N001-alpha.md")).unwrap();
        a.relist();
        assert_eq!(at(&a), "0:N002");
        assert_eq!(pending_days(&a), Some(8), "not tied to a task");
    }

    // --- cursor

    #[test]
    fn the_cursor_starts_hidden_and_the_first_press_reveals_it() {
        let (mut a, _tmp) = app(false);
        assert_eq!(at(&a), "hidden");
        keys(&mut a, "↑");
        assert_eq!(at(&a), "0:N003");
        keys(&mut a, "⎋");
        assert_eq!(a.cursor, None);
        keys(&mut a, "↓");
        assert_eq!(at(&a), "0:H010");
    }

    #[test]
    fn the_first_up_lands_on_the_last_open_task_else_a_closed_one_else_beside() {
        let cases = [
            ((&["todo"][..], &["planned"][..]), "0:N004"),
            ((&["active", "todo"], &[]), "0:N050"),
            ((&["active", "todo", "done"], &[]), "1:N008"),
        ];
        check(cases, |(gone, added)| {
            let (mut a, tmp) = app(true);
            for status in *gone {
                fs::remove_dir_all(tmp.path().join("proj").join(status)).unwrap();
            }
            for status in *added {
                put(tmp.path(), "proj", status, "N004-delta.md", "");
            }
            a.relist();
            keys(&mut a, "↑");
            at(&a)
        });
    }

    #[test]
    fn the_cursor_lands_only_on_task_rows_tail_included() {
        let (mut a, _tmp) = app(false);
        let mut seen = vec![];
        for _ in 0..8 {
            keys(&mut a, "↓");
            seen.push(at(&a));
        }
        seen.dedup();
        assert_eq!(seen, ["0:H010", "0:N001", "0:N002", "0:N003", "0:N050"]);
        keys(&mut a, "↑↑↑↑↑↑↑↑");
        assert_eq!(at(&a), "0:H010");
    }

    #[test]
    fn the_cursor_hides_after_a_minute_without_a_key() {
        let (mut a, _tmp) = app(false);
        let t0 = Instant::now();
        let after = |secs| t0 + Duration::from_secs(secs);
        keys_at(&mut a, "↓", t0);
        a.tick(after(59));
        assert!(a.cursor.is_some());
        keys_at(&mut a, "↓", after(59));
        a.tick(after(100));
        assert!(a.cursor.is_some(), "a key restarts the minute");
        a.tick(after(119));
        assert_eq!(a.cursor, None);
    }

    #[test]
    fn the_timeout_closes_row_menus_and_keeps_forms_and_the_view_menu() {
        let cases = [
            ("↓↓m", ("normal", false)),
            ("↓↓p", ("normal", false)),
            ("↓↓n", ("form", true)),
            ("↓↓v", ("view", true)),
        ];
        check(cases, |open| {
            let t0 = Instant::now();
            let (mut a, _tmp) = app(false);
            keys_at(&mut a, open, t0);
            a.tick(t0 + CURSOR_TIMEOUT);
            (mode(&a), a.cursor.is_some())
        });
    }

    #[test]
    fn left_and_right_hop_to_the_row_beside_without_wrapping() {
        let (one, two, empty_second) = ("one", "two", "empty second");
        let cases = [
            ((two, "→"), "1:N007"),
            ((two, "→→"), "1:N007"),
            ((two, "→←"), "0:H010"),
            ((two, "→←←"), "0:H010"),
            ((two, "→←↓→"), "1:N008"),
            ((two, "→↓⎋←"), "0:H010"),
            ((one, "←"), "0:H010"),
            ((one, "→"), "0:H010"),
            ((one, "←↓←"), "0:N001"),
            ((one, "→↓→"), "0:N001"),
            ((empty_second, "→"), "0:H010"),
            ((empty_second, "→→"), "0:H010"),
        ];
        check(cases, |&(columns, arrows)| {
            let (mut a, tmp) = app(columns != one);
            if columns == empty_second {
                fs::remove_dir_all(tmp.path().join("widget/todo")).unwrap();
                a.relist();
            }
            assert_eq!(keys(&mut a, arrows), []);
            assert_eq!(a.opts, ListOpts::default(), "arrows leave the view alone");
            at(&a)
        });
    }

    // --- keys that do nothing, and quitting

    #[test]
    fn unbound_keys_do_nothing_and_q_quits() {
        let unbound = ["⇥", "⇤", "d", "s", "l", "e"];
        let nothing = |at: &str| (vec![], at.to_string(), "normal", ListOpts::default());
        let cases = [("", "hidden"), ("↓", "0:H010")]
            .iter()
            .flat_map(|&(start, at)| unbound.map(|key| ((start, key), nothing(at))));
        check(cases, |(start, key)| {
            let (mut a, _tmp) = app(true);
            keys(&mut a, start);
            (keys(&mut a, key), at(&a), mode(&a), a.opts)
        });
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "q"), [Effect::Quit]);
    }

    #[test]
    fn row_keys_never_act_without_a_cursor() {
        check(
            ["⏎", "m", "p"].map(|key| (key, (vec![], "normal"))),
            |key| {
                let (mut a, _tmp) = app(false);
                (keys(&mut a, key), mode(&a))
            },
        );
    }

    #[test]
    fn alt_keys_are_tmuxs_and_ctrl_c_quits() {
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "⌥q"), []);
        assert_eq!(keys(&mut a, "⌃c"), [Effect::Quit]);
    }

    #[test]
    fn word_chords_act_only_in_a_form() {
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "↓⌃w⌃↓⌥d"), []);
        assert_eq!((at(&a), mode(&a)), ("0:H010".into(), "normal"));
        assert_eq!(keys(&mut a, "↓m⌥d"), [], "Alt+d is no move to done");
        assert_eq!(mode(&a), "move");
    }

    #[test]
    fn only_the_word_chords_reach_a_form_and_ctrl_c_still_quits() {
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "nx ab⌥q⌃a⌃⌥x"), []);
        assert_eq!(field(&a), "x ab|");
        keys(&mut a, "⌃w");
        assert_eq!(field(&a), "x |");
        // Into the letter box, where they do nothing: Ctrl+Right is no Right.
        keys(&mut a, "ab⇱←⌥d⌃w⌃→");
        assert_eq!(field(&a), "prio: N");
        assert_eq!(form(&a).title, ['x', ' ', 'a', 'b']);
        assert_eq!(keys(&mut a, "⌃c"), [Effect::Quit]);
    }

    // --- view menu

    #[test]
    fn the_view_menu_moves_a_pending_date_and_enter_applies_it() {
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "v"), []);
        assert_eq!(pending_days(&a), Some(7));
        assert_eq!(a.cursor, None, "opens without a cursor");
        assert_eq!(keys(&mut a, "←←→"), [], "no relist per key");
        assert_eq!(pending_days(&a), Some(8));
        assert_eq!(a.opts.recent, 7, "the list keeps the applied window");
        assert_eq!(keys(&mut a, "⏎"), [Effect::Relist]);
        assert_eq!((mode(&a), a.opts.recent), ("normal", 8));
    }

    #[test]
    fn the_pending_date_stops_at_yesterday() {
        let (mut a, _tmp) = app(false);
        a.opts.recent = 2;
        keys(&mut a, "v→→");
        assert_eq!(pending_days(&a), Some(1));
        keys(&mut a, "⏎");
        assert_eq!(a.opts.recent, 1);
    }

    #[test]
    fn esc_closes_the_view_menu_and_discards_the_pending_date() {
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "↓v←⎋"), []);
        assert_eq!((mode(&a), a.opts.recent), ("normal", 7));
        assert_eq!(at(&a), "0:H010", "the cursor stays");
        keys(&mut a, "v");
        assert_eq!(pending_days(&a), Some(7), "starts from the applied window");
    }

    #[test]
    fn the_view_toggles_close_the_menu_and_discard_the_pending_date() {
        let (mut a, tmp) = app(false);
        put(tmp.path(), "proj", "stale", "N004-paused.md", "");
        a.relist();
        assert!(!listed(&a, 0).contains("STALE"), "stale starts hidden");
        let today = Date::today().dd_mm();
        for (toggle, shows) in [
            ("s", "STALE (1)\n  N004 paused\nTODO (3)".to_string()),
            ("d", format!("  H010 busy ({today})")),
        ] {
            assert_eq!(keys(&mut a, &format!("v←{toggle}")), [Effect::Relist]);
            assert_eq!((mode(&a), a.opts.recent), ("normal", 7), "{toggle}");
            a.relist();
            assert!(listed(&a, 0).contains(&shows), "{}", listed(&a, 0));
        }
        assert!(a.opts.dates && a.opts.stale);

        a.opts.recent = 0;
        a.relist();
        assert!(
            !listed(&a, 0).contains("DONE"),
            "an empty window hides done"
        );
    }

    #[test]
    fn other_keys_do_nothing_in_the_view_menu() {
        let inert = ["q", "l", "v", "↓", "⇥"];
        check(inert.map(|key| (key, (vec![], Some(7), None))), |key| {
            let (mut a, _tmp) = app(true);
            keys(&mut a, "v");
            (keys(&mut a, key), pending_days(&a), a.cursor)
        });
    }

    // --- move, priority, rename, jobs

    #[test]
    fn a_move_offers_only_what_the_move_takes() {
        let (mut a, _tmp) = app_on(false, "N001");
        for refused in ["s", "t", "x"] {
            assert_eq!(keys(&mut a, "m"), []);
            assert_eq!(keys(&mut a, refused), [], "{refused} from todo");
            assert_eq!(mode(&a), "move", "{refused} keeps the menu");
            keys(&mut a, "⎋");
            assert_eq!((mode(&a), at(&a)), ("normal", "0:N001".into()));
        }
        let (mut a, _tmp) = app_on(false, "H010");
        let stale = move_to("proj", "H010-busy.md", Status::Stale);
        assert_eq!(
            job(keys(&mut a, "ms")).call,
            stale,
            "an active task takes it"
        );
    }

    #[test]
    fn a_move_queues_the_move_and_slides_the_cursor_to_the_next_row() {
        let (mut a, _tmp) = app_on(false, "N001");
        let done = move_to("proj", "N001-alpha.md", Status::Done);
        assert_eq!(job(keys(&mut a, "md")).call, done);
        assert_eq!((mode(&a), at(&a)), ("normal", "0:N002".into()));
        assert_eq!(a.in_flight, 1);
        let alpha = TaskKey {
            id: "001".into(),
            slug: "alpha".into(),
        };
        assert!(a.is_pending(0, &alpha));

        // The same keystrokes again act on the next task.
        let canceled = move_to("proj", "N002-beta.md", Status::Canceled);
        assert_eq!(job(keys(&mut a, "mc")).call, canceled);
        assert_eq!(at(&a), "0:N003");

        // Its section moved away, the next row below takes the cursor.
        keys(&mut a, "md");
        assert_eq!(at(&a), "0:N050");
    }

    #[test]
    fn moving_the_last_of_a_section_lands_on_the_one_above() {
        let (mut a, _tmp) = app_on(false, "N003");
        keys(&mut a, "md");
        assert_eq!(at(&a), "0:N002");
    }

    #[test]
    fn after_the_move_lands_the_cursor_stays_on_the_row_that_slid_in() {
        let (mut a, tmp) = app_on(false, "N001");
        let row = a.cursor.as_ref().unwrap().row;
        let moved = job(keys(&mut a, "md"));
        let effects = a.on_job_done(moved, Ok(String::new()), Instant::now());
        assert_eq!(effects, [Effect::Relist]);
        assert_eq!(a.in_flight, 0);
        assert!(a.pending.is_empty());
        let file = |status| tmp.path().join("proj").join(status).join("N001-alpha.md");
        fs::rename(file("todo"), file("done")).unwrap();
        a.relist();
        assert!(listed(&a, 0).contains("DONE (2)\n"), "{}", listed(&a, 0));
        assert_eq!(at(&a), "0:N002");
        assert_eq!(a.cursor.as_ref().unwrap().row, row);
        assert_eq!(message(&a), ("moved N001 to done", false));
    }

    #[test]
    fn a_failed_job_shows_its_error() {
        let (mut a, _tmp) = app_on(false, "N001");
        // Moved away, N001 leaves the cursor on N002.
        let [failed, landed] = [job(keys(&mut a, "md")), job(keys(&mut a, "md"))];
        let now = Instant::now();
        let error = "error: push rejected";
        a.on_job_done(failed, Err(error.into()), now);
        assert_eq!(message(&a), (error, true));
        a.on_job_done(landed, Ok(String::new()), now);
        assert_eq!(
            message(&a),
            (error, true),
            "a later success does not bury it"
        );
        a.tick(now + ERROR_FOR);
        assert!(a.message.is_none());
    }

    #[test]
    fn priority_takes_any_letter() {
        let (mut a, _tmp) = app_on(false, "N001");
        assert_eq!(keys(&mut a, "p1"), []);
        assert_eq!(mode(&a), "prio");
        let call = job(keys(&mut a, "h")).call;
        assert_eq!(call, reprioritize("proj", "N001-alpha.md", 'H'));
        assert_eq!(mode(&a), "normal");
        keys(&mut a, "p⎋");
        assert_eq!(mode(&a), "normal");
        assert_eq!(keys(&mut a, "pn"), [], "already N");
    }

    #[test]
    fn a_closed_task_takes_no_priority_and_no_rename() {
        for key in ["p", "r"] {
            let (mut a, _tmp) = app_on(false, "N050");
            keys(&mut a, "↓"); // the last row: it stays
            assert_eq!(keys(&mut a, key), [], "{key}");
            assert_eq!(mode(&a), "normal", "{key}");
            assert!(message(&a).0.contains("N050 is done"), "{:?}", message(&a));
        }
    }

    #[test]
    fn a_change_goes_to_the_project_of_the_cursors_column() {
        let file = "N007-left-pad.md";
        let cases = [
            ("→ph", reprioritize("widget", file, 'H')),
            ("→md", move_to("widget", file, Status::Done)),
            ("→r-2⏎", rename("widget", file, "left-pad-2")),
            ("→nx⏎", create("widget", 'N', "x", "")),
            (
                "nfix the sensor⏎",
                create("proj", 'N', "fix the sensor", ""),
            ),
        ];
        check(cases, |presses| {
            let (mut a, _tmp) = app(true);
            job(keys(&mut a, presses)).call
        });
    }

    #[test]
    fn rename_edits_the_slug_and_queues_the_title() {
        let (mut a, _tmp) = app_on(true, "N007");
        let task = a.cursor_task().unwrap().1.key();
        keys(&mut a, "r");
        assert_eq!(field(&a), "left-pad|");
        // One field only: nothing leaves it.
        keys(&mut a, "⇱←⇥⇤⇥↓↑New ");
        let want = Job {
            call: rename("widget", "N007-left-pad.md", "New left-pad"),
            col: 1,
            key: Some(task.clone()),
            done: "renamed left-pad → new-left-pad".into(),
        };
        assert_eq!(keys(&mut a, "⏎"), [Effect::Run(want)]);
        assert_eq!(mode(&a), "normal");
        assert!(a.is_pending(1, &task));
    }

    #[test]
    fn an_unchanged_slug_renames_nothing() {
        let (mut a, _tmp) = app_on(false, "N002");
        assert_eq!(keys(&mut a, "r !⏎"), []);
        assert_eq!((mode(&a), a.in_flight), ("normal", 0));
        assert!(message(&a).0.contains("already has slug beta"));
    }

    #[test]
    fn a_failed_rename_keeps_the_cursor_on_its_task() {
        let (mut a, _tmp) = app_on(false, "N002");
        let renamed = job(keys(&mut a, "r-two⏎"));
        a.on_job_done(renamed, Err("error: push rejected".into()), Instant::now());
        a.relist();
        assert!(a.pending.is_empty());
        assert_eq!(slug(&a), "beta");
        assert!(message(&a).1);
    }

    // --- forms and text editing

    #[test]
    fn the_form_edits_its_title_and_letter() {
        let (mut a, _tmp) = app(true);
        // abc, bc, b, bee; X, the digit doing nothing; a bee, in widget.
        keys(&mut a, "nac←b⇱⌦⇲⌫ee⇱←x1→a ⇥");
        assert_eq!((field(&a), form(&a).col), ("a |bee".into(), 1));
        let call = job(keys(&mut a, "⏎")).call;
        assert_eq!(call, create("widget", 'X', "a bee", ""));
    }

    #[test]
    fn a_title_that_slugs_to_nothing_keeps_the_form() {
        let cases = [
            ("n  ⏎", ["  ", ""]),
            ("n↓some text⏎", ["", "some text"]),
            ("n!!!↓keep me⏎", ["!!!", "keep me"]),
            ("↓r⌫⌫⌫⌫⏎", ["", ""]),
        ];
        check(cases, |presses| {
            let (mut a, _tmp) = app(false);
            assert_eq!(keys(&mut a, presses), []);
            let f = form(&a);
            let description = match &f.kind {
                FormKind::Create { description, .. } => &description.text[..],
                FormKind::Rename(_) => &[],
            };
            [&f.title, description].map(|text| text.iter().collect::<String>())
        });
    }

    #[test]
    fn esc_cancels_a_form_and_tab_needs_a_second_project() {
        let (mut a, _tmp) = app(false);
        keys(&mut a, "n⇥");
        assert_eq!(form(&a).col, 0);
        keys(&mut a, "⎋");
        assert_eq!(mode(&a), "normal");
    }

    #[test]
    fn the_form_keeps_both_text_cursors_and_submits_the_trimmed_description() {
        let (mut a, _tmp) = app(true);
        keys(&mut a, "n←h↑↓←  mark two  ⇱→→⌦p⇲⌫←");
        keys(&mut a, "↑ab←↓!↑x↓⇥");
        let call = job(keys(&mut a, "⏎")).call;
        assert_eq!(call, create("widget", 'H', "axb", "park two!"));
    }

    #[test]
    fn letters_in_the_form_are_text_not_commands() {
        let (mut a, _tmp) = app(false);
        assert_eq!(keys(&mut a, "nq"), []);
        assert_eq!(field(&a), "q|");
    }

    #[test]
    fn word_keys_edit_by_runs_of_words_and_of_punctuation() {
        let cases = [
            // Back, in each encoding a terminal sends.
            ("nsrc/app.rs⌥⌫", "src/app.|"),
            ("nsrc/app.⌃w", "src/app|"),
            ("nsrc/app⌃h", "src/|"),
            ("nfoo bar  ⌃w", "foo |"),
            ("nfoo ⇱⌃w", "|foo "),
            ("na::b->c⌃w", "a::b->|"),
            ("na::b->⌃w", "a::b|"),
            // Forward.
            ("n  foo.bar_baz qux⇱⌥d", "|.bar_baz qux"),
            ("n.bar_baz qux⇱⌃⌦", "|bar_baz qux"),
            ("nbar_baz qux⇱⌃⌦", "| qux"),
            ("n qux⇱⇲⌥d", " qux|"),
            ("na::b←⌥d", "a::|"),
            ("na::⇱⌃→⌥d", "a|"),
            // Moving, never out of the title.
            ("nfix app.rs now⌃←", "fix app.rs |now"),
            ("nfix app.rs now⌃←⌃←", "fix app.|rs now"),
            ("nfix⇱⌃←", "|fix"),
            ("nfix app.rs now⇱⌃→", "fix| app.rs now"),
            ("nfix app.rs now⇱⌃→⌃→", "fix app|.rs now"),
            // In the description and the rename box.
            ("n↓hello big world⌃←⌥⌫", "description: hello |world"),
            ("n↓hello world⌃←⌃←⌥d", "description: | world"),
            ("n↓ world⇱⌃→", "description:  world|"),
            ("↓↓↓r-two⌃w", "beta-|"),
        ];
        check(cases, |presses| {
            let (mut a, _tmp) = app(false);
            keys(&mut a, presses);
            field(&a)
        });
    }

    #[test]
    fn the_description_wraps_between_words() {
        let cases = [
            (("hello world foo", 10), &["hello ", "world foo"][..]),
            (("a bbb cc", 4), &["a ", "bbb ", "cc"]),
            (("abcd 界界界", 10), &["abcd ", "界界界"]),
            // At spaces only.
            (("aa bb-cc", 6), &["aa ", "bb-cc"]),
            // A word wider than a row starts one, then breaks per character.
            (("ab abcdefghijkl x", 10), &["ab ", "abcdefghij", "kl x"]),
            (("abcdefghijkl", 10), &["abcdefghij", "kl"]),
            // A space past a full row starts the next.
            (("xy abcde fg", 5), &["xy ", "abcde", " fg"]),
            (("hello abcd", 10), &["hello abcd", ""]),
        ];
        check(cases, |&(text, width)| {
            let mut d = Description::new();
            d.text = text.chars().collect();
            d.width = width;
            let (starts, _, _) = d.layout();
            let ends = starts.iter().skip(1).copied().chain([d.text.len()]);
            let row = |(&start, end): (&usize, usize)| d.text[start..end].iter().collect();
            starts.iter().zip(ends).map(row).collect::<Vec<String>>()
        });
    }

    #[test]
    fn creating_a_task_keeps_the_cursor_where_it_was() {
        let (mut a, tmp) = app_on(false, "N002");
        let created = job(keys(&mut a, "nnew one⏎"));
        let out = "--- Created: proj/A009-new-one.md ---\n".into();
        a.on_job_done(created, Ok(out), Instant::now());
        assert_eq!(message(&a), ("created A009-new-one", false));
        put(tmp.path(), "proj", "todo", "A009-new-one.md", "");
        a.relist();
        assert!(listed(&a, 0).contains("TODO (4)\n  A009 new-one\n"));
        assert_eq!(at(&a), "0:N002");
    }

    // --- editor

    /// The cursor on N001, its file open in the editor.
    fn editing() -> (App, TempDir, Edit) {
        let (mut a, tmp) = app_on(false, "N001");
        match <[Effect; 1]>::try_from(keys(&mut a, "⏎")) {
            Ok([Effect::Edit(edit)]) => (a, tmp, edit),
            other => panic!("not one edit: {other:?}"),
        }
    }

    /// Back from the editor with `code`.
    fn exited(a: &mut App, edit: &Edit, code: i32) -> Vec<Effect> {
        let status = ExitStatus::from_raw(code << 8);
        a.after_edit(edit.clone(), Ok(status), Instant::now())
    }

    #[test]
    fn editing_needs_an_editor() {
        let (mut a, _tmp) = app_on(false, "H010");
        a.editor = None;
        assert_eq!(keys(&mut a, "⏎"), []);
        let (text, error) = message(&a);
        assert!(error && text.contains("export EDITOR=micro"), "{text}");
    }

    #[test]
    fn an_edit_that_changed_the_file_is_committed() {
        let (mut a, tmp, edit) = editing();
        assert_eq!(edit.editor, "micro");
        assert_eq!(edit.path, tmp.path().join("proj/todo/N001-alpha.md"));
        fs::write(&edit.path, "# Alpha\n\nedited\n").unwrap();
        let commit = Call::Commit {
            message: "Edit: alpha".into(),
        };
        assert_eq!(job(exited(&mut a, &edit, 0)).call, commit);
    }

    #[test]
    fn an_unchanged_edit_commits_nothing() {
        let (mut a, _tmp, edit) = editing();
        assert_eq!(exited(&mut a, &edit, 0), []);
        assert!(a.message.is_none());
    }

    #[test]
    fn a_failed_editor_says_so() {
        let (mut a, _tmp, edit) = editing();
        exited(&mut a, &edit, 1);
        assert!(message(&a).0.contains("micro exited"), "{:?}", message(&a));
        let gone = io::Error::from(io::ErrorKind::NotFound);
        a.after_edit(edit, Err(gone), Instant::now());
        assert!(message(&a).0.contains("cannot run micro"));
    }

    #[test]
    fn an_edit_of_a_task_moved_while_open_commits_nothing() {
        let (mut a, tmp, edit) = editing();
        let done = tmp.path().join("proj/done/N001-alpha.md");
        fs::rename(&edit.path, done).unwrap();
        assert_eq!(exited(&mut a, &edit, 0), []);
        assert!(message(&a).0.contains("moved while open"));

        // The editor wrote its buffer back to the old path: now in two places.
        fs::write(&edit.path, "# Alpha\n\nedited\n").unwrap();
        assert_eq!(exited(&mut a, &edit, 0), []);
        assert!(
            message(&a).0.contains("todo/ and done/"),
            "{:?}",
            message(&a)
        );
    }
}
