//! The `:` command line: a single-line editor and the parser for the commands typed into it.

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::fs::SortKey;
use crate::fs::mounts::MountOp;
use crate::keymap::Key;

/// What a key press did to the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOutcome {
  /// Keep editing.
  Continue,
  /// Close the command line without running anything.
  Cancel,
  /// Run the given input.
  Submit(String),
}

/// Single-line editor. The cursor is a char index into `input`, so multibyte text is safe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEditor {
  input: String,
  cursor: usize,
}

impl LineEditor {
  pub fn new() -> Self {
    LineEditor::default()
  }

  /// An editor holding `input`, with the cursor at the end.
  pub fn with_input(input: impl Into<String>) -> Self {
    let mut editor = LineEditor::new();
    editor.set_input(input);
    editor
  }

  /// Replaces the input and moves the cursor to the end.
  pub fn set_input(&mut self, input: impl Into<String>) {
    self.input = input.into();
    self.cursor = self.len();
  }

  pub fn input(&self) -> &str {
    &self.input
  }

  /// Cursor position in chars.
  pub fn cursor(&self) -> usize {
    self.cursor
  }

  /// The input before the cursor.
  pub fn before_cursor(&self) -> &str {
    &self.input[..self.byte_at(self.cursor)]
  }

  pub fn handle_key(&mut self, key: Key) -> EditOutcome {
    match Edit::for_key(key) {
      Edit::Cancel => return EditOutcome::Cancel,
      Edit::Submit => return EditOutcome::Submit(self.input.clone()),
      // Like vim, erasing past the start of an empty line leaves the command line.
      Edit::Backspace if self.input.is_empty() => return EditOutcome::Cancel,
      Edit::Backspace => {
        if self.cursor > 0 {
          self.cursor -= 1;
          self.remove_at(self.cursor);
        }
      }
      Edit::Delete => {
        if self.cursor < self.len() {
          self.remove_at(self.cursor);
        }
      }
      Edit::Left => self.cursor = self.cursor.saturating_sub(1),
      Edit::Right => self.cursor = (self.cursor + 1).min(self.len()),
      Edit::Home => self.cursor = 0,
      Edit::End => self.cursor = self.len(),
      Edit::KillToStart => {
        let end = self.byte_at(self.cursor);
        self.input.replace_range(..end, "");
        self.cursor = 0;
      }
      Edit::KillToEnd => {
        let start = self.byte_at(self.cursor);
        self.input.truncate(start);
      }
      Edit::KillWord => self.delete_word_before(),
      Edit::Insert(c) => {
        let at = self.byte_at(self.cursor);
        self.input.insert(at, c);
        self.cursor += 1;
      }
      Edit::Ignore => {}
    }
    EditOutcome::Continue
  }

  fn len(&self) -> usize {
    self.input.chars().count()
  }

  /// Byte offset of the char at index `chars` (or the end of the input).
  fn byte_at(&self, chars: usize) -> usize {
    self
      .input
      .char_indices()
      .nth(chars)
      .map_or(self.input.len(), |(i, _)| i)
  }

  fn remove_at(&mut self, chars: usize) {
    let at = self.byte_at(chars);
    self.input.remove(at);
  }

  /// Deletes the whitespace and then the word before the cursor.
  fn delete_word_before(&mut self) {
    let chars: Vec<char> = self.input.chars().take(self.cursor).collect();
    let mut start = chars.len();
    while start > 0 && chars[start - 1].is_whitespace() {
      start -= 1;
    }
    while start > 0 && !chars[start - 1].is_whitespace() {
      start -= 1;
    }
    let (from, to) = (self.byte_at(start), self.byte_at(self.cursor));
    self.input.replace_range(from..to, "");
    self.cursor = start;
  }
}

/// Line-editing operation for a key, with readline-style control keys.
enum Edit {
  Cancel,
  Submit,
  Backspace,
  Delete,
  Left,
  Right,
  Home,
  End,
  KillToStart,
  KillToEnd,
  KillWord,
  Insert(char),
  Ignore,
}

impl Edit {
  fn for_key(key: Key) -> Edit {
    let ctrl = key.mods.contains(KeyModifiers::CONTROL);
    let alt = key.mods.contains(KeyModifiers::ALT);
    match (key.code, ctrl) {
      (KeyCode::Esc, _) | (KeyCode::Char('c' | 'g'), true) => Edit::Cancel,
      (KeyCode::Enter, _) => Edit::Submit,
      (KeyCode::Backspace, _) | (KeyCode::Char('h'), true) => Edit::Backspace,
      (KeyCode::Delete, _) | (KeyCode::Char('d'), true) => Edit::Delete,
      (KeyCode::Left, _) | (KeyCode::Char('b'), true) => Edit::Left,
      (KeyCode::Right, _) | (KeyCode::Char('f'), true) => Edit::Right,
      (KeyCode::Home, _) | (KeyCode::Char('a'), true) => Edit::Home,
      (KeyCode::End, _) | (KeyCode::Char('e'), true) => Edit::End,
      (KeyCode::Char('u'), true) => Edit::KillToStart,
      (KeyCode::Char('k'), true) => Edit::KillToEnd,
      (KeyCode::Char('w'), true) => Edit::KillWord,
      (KeyCode::Char(c), false) if !alt => Edit::Insert(c),
      _ => Edit::Ignore,
    }
  }
}

/// A command typed into the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleCommand {
  /// Any action by its config name, e.g. `reload` or `open`.
  Action(Action),
  /// Run `argv` with the selected path appended as the last argument.
  OpenWith { argv: Vec<String>, detach: bool },
  /// Rename the selection to this name, taken verbatim (spaces included).
  Rename(String),
  /// Change to this path, taken verbatim; empty means home and `-` the previous directory.
  Cd(String),
  /// Jump to the best zoxide match for these keywords, like the shell's `z`.
  Zoxide(Vec<String>),
  /// Run `command` through the shell. `flags` are the letters after a leading `-`.
  Shell { flags: String, command: String },
  /// Search the current directory for this pattern, taken verbatim (spaces included).
  Search(String),
  /// Create a directory (`dir`) or an empty file at this path, relative to the current
  /// directory and taken verbatim.
  Create { name: String, dir: bool },
  /// Open the log of the `n`-th most recently finished shell task (1 is the latest).
  TaskLog(usize),
  /// Show this text in the status line, like ranger's `echo`; empty clears it.
  Echo(String),
  /// Mount, unmount or eject a volume named by its device, mount point, name or URI (taken
  /// verbatim); empty means the volume of the current directory.
  Mount { op: MountOp, target: String },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConsoleError {
  #[error("unknown command `{0}`")]
  Unknown(String),
  #[error("{0}: missing program")]
  MissingProgram(&'static str),
  #[error("shell: missing command")]
  MissingCommand,
  #[error("sort: missing sort type (name, size, mtime, ctime)")]
  MissingSortKey,
  #[error("sort: unknown sort type `{0}`")]
  UnknownSortKey(String),
  #[error("tab_open: missing or invalid tab number `{0}` (1 to 9)")]
  BadTabNumber(String),
  #[error("tasklog: invalid number `{0}` (1 is the latest log)")]
  BadTaskLogNumber(String),
  #[error("{command}: unexpected argument `{arg}`")]
  UnexpectedArgument { command: String, arg: String },
}

/// Name of the command that runs a program on the selection.
pub const OPEN_WITH: &str = "open_with";

/// Name of the command that changes the sort order, followed by a sort type.
pub const SORT: &str = "sort";

/// Name of the command that goes to a tab, followed by its number.
pub const TAB_OPEN: &str = "tab_open";

/// Name of the command that renames the selection. Without a name it opens the command
/// line prefilled with the current one.
pub const RENAME: &str = "rename";

/// Name of the command that changes directory.
pub const CD: &str = "cd";

/// Name of the command that jumps to a directory through zoxide.
pub const Z: &str = "z";

/// Name of the command that runs a shell command line. Without one it opens the command
/// line as `shell `.
pub const SHELL: &str = "shell";

/// Name of the command that searches the current directory. Without a pattern it opens the
/// command line as `search `.
pub const SEARCH: &str = "search";

/// Names of the commands that create a directory and an empty file. Without a name they open
/// the command line as `mkdir ` / `touch `.
pub const MKDIR: &str = "mkdir";
pub const TOUCH: &str = "touch";

/// Name of the command that opens a finished shell task's log.
pub const TASKLOG: &str = "tasklog";

/// Name of the command that shows a message in the status line.
pub const ECHO: &str = "echo";

/// Names of the commands that mount, unmount and eject volumes. `umount` is an alias.
pub const MOUNT: &str = "mount";
pub const UNMOUNT: &str = "unmount";
pub const EJECT: &str = "eject";

/// Flag of `open_with` that detaches the program instead of suspending tansu for it.
pub const DETACH_FLAG: &str = "-d";

/// Parses a command line. Words are separated by whitespace; there is no quoting. Returns
/// `None` for a blank line.
pub fn parse(line: &str) -> Option<Result<ConsoleCommand, ConsoleError>> {
  let mut words = line.split_whitespace();
  let name = words.next()?;
  if name == RENAME {
    // File names may contain spaces, so the rest of the line is the name.
    let new_name = rest_after_command(line).trim();
    return Some(Ok(if new_name.is_empty() {
      ConsoleCommand::Action(Action::Rename)
    } else {
      ConsoleCommand::Rename(new_name.to_string())
    }));
  }
  if name == MKDIR || name == TOUCH {
    // Names may contain spaces, so the rest of the line is the name.
    let dir = name == MKDIR;
    let new = rest_after_command(line).trim_end();
    return Some(Ok(match (new.is_empty(), dir) {
      (true, true) => ConsoleCommand::Action(Action::MakeDir),
      (true, false) => ConsoleCommand::Action(Action::Touch),
      (false, _) => ConsoleCommand::Create {
        name: new.to_string(),
        dir,
      },
    }));
  }
  if name == SEARCH {
    // Names may contain spaces, so the rest of the line is the pattern.
    let pattern = rest_after_command(line).trim_end();
    return Some(Ok(if pattern.is_empty() {
      ConsoleCommand::Action(Action::Search)
    } else {
      ConsoleCommand::Search(pattern.to_string())
    }));
  }
  if name == ECHO {
    let text = rest_after_command(line).trim_end();
    return Some(Ok(ConsoleCommand::Echo(text.to_string())));
  }
  if name == SHELL {
    let rest = rest_after_command(line);
    if rest.trim().is_empty() {
      return Some(Ok(ConsoleCommand::Action(Action::Shell)));
    }
    // The command goes to the shell as typed, quotes and all.
    let (flags, command) = match rest.strip_prefix('-') {
      Some(after) => {
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        (&after[..end], after[end..].trim_start())
      }
      None => ("", rest),
    };
    if command.trim().is_empty() {
      return Some(Err(ConsoleError::MissingCommand));
    }
    return Some(Ok(ConsoleCommand::Shell {
      flags: flags.to_string(),
      command: command.to_string(),
    }));
  }
  let op = match name {
    MOUNT => Some(MountOp::Mount),
    UNMOUNT | "umount" => Some(MountOp::Unmount),
    EJECT => Some(MountOp::Eject),
    _ => None,
  };
  if let Some(op) = op {
    // Mount points and names may contain spaces, so the rest of the line is the target.
    let target = rest_after_command(line).trim().to_string();
    return Some(Ok(ConsoleCommand::Mount { op, target }));
  }
  match name {
    // Paths may contain spaces, so the rest of the line is the path.
    CD => Some(Ok(ConsoleCommand::Cd(
      rest_after_command(line).trim().to_string(),
    ))),
    Z => Some(Ok(ConsoleCommand::Zoxide(
      words.map(str::to_string).collect(),
    ))),
    TASKLOG => Some(parse_task_log(words)),
    _ => Some(parse_words(name, words)),
  }
}

/// Whether `name` is a built-in command, which a custom command cannot replace.
pub fn is_builtin(name: &str) -> bool {
  !matches!(parse(name), None | Some(Err(ConsoleError::Unknown(_))))
}

/// Splits a line into its first word and the rest, with the separating whitespace removed.
pub fn split_command(line: &str) -> (&str, &str) {
  let line = line.trim_start();
  let end = line.find(char::is_whitespace).unwrap_or(line.len());
  (&line[..end], rest_after_command(line))
}

/// Replaces `%a` (or `%{a}`) in a custom command's line with the arguments typed after the
/// command's name, as typed. `%%` is kept for the `:shell` macros to turn into `%`, and a
/// longer name such as `%ab` is left alone, as `:shell` does.
pub fn expand_args(line: &str, args: &str) -> String {
  let mut out = String::with_capacity(line.len() + args.len());
  let mut rest = line;
  while let Some(at) = rest.find('%') {
    out.push_str(&rest[..at]);
    let after = &rest[at + 1..];
    if let Some(after) = after.strip_prefix('%') {
      out.push_str("%%");
      rest = after;
    } else if let Some(after) = after.strip_prefix("{a}") {
      out.push_str(args);
      rest = after;
    } else if let Some(after) = after
      .strip_prefix('a')
      .filter(|a| !a.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
    {
      out.push_str(args);
      rest = after;
    } else {
      out.push('%');
      rest = after;
    }
  }
  out.push_str(rest);
  out
}

/// The line after its first word, with the separating whitespace removed.
fn rest_after_command(line: &str) -> &str {
  let line = line.trim_start();
  let end = line.find(char::is_whitespace).unwrap_or(line.len());
  line[end..].trim_start()
}

/// What Tab completion draws on besides the line itself.
pub struct CompletionSource<'a> {
  /// Name of the selected entry, for `rename`.
  pub selected: Option<&'a str>,
  /// Programs on `PATH`, for `open_with`. Only called when a program name is completed.
  pub programs: &'a dyn Fn() -> &'a [String],
  /// Directory names inside a typed directory (`""`, `src/`, `~/`), for `cd`.
  pub subdirs: &'a dyn Fn(&str) -> Vec<String>,
  /// Names of the listed entries in the current directory, for `shell` arguments.
  pub files: &'a dyn Fn() -> Vec<String>,
  /// Names of the custom commands from the config.
  pub user_commands: &'a [&'a str],
  /// How many finished shell task logs are kept, for `tasklog`.
  pub task_logs: usize,
}

/// Names offered for the first word. Commands that take an argument end in a space so the
/// next Tab goes on to complete the argument.
fn command_names(user_commands: &[&str]) -> Vec<String> {
  let mut names: Vec<String> = Action::ALL
    .iter()
    .map(|a| a.name())
    .filter(|n| !n.contains(' ') && ![MKDIR, RENAME, SEARCH, SHELL, TOUCH].contains(n))
    .map(str::to_string)
    .collect();
  let with_argument = [
    CD, ECHO, EJECT, MKDIR, MOUNT, OPEN_WITH, RENAME, SEARCH, SHELL, SORT, TAB_OPEN, TOUCH,
    TASKLOG, UNMOUNT, Z,
  ];
  names.extend(with_argument.map(|n| format!("{n} ")));
  names.extend(user_commands.iter().map(|n| n.to_string()));
  names.sort();
  names.dedup();
  names
}

/// Completed lines for Tab, in the order they are cycled through; empty when nothing
/// matches. The first word completes to a command name; after it, `rename` offers the
/// selected name, `sort` the sort types, `open_with [-d]` the programs on `PATH` and `cd`
/// the directories at the typed path. Hidden directories are offered once a `.` is typed.
/// `shell` completes like ranger's: see [`complete_shell`].
pub fn completions(line: &str, src: &CompletionSource) -> Vec<String> {
  let line = line.trim_start();
  let Some(split) = line.find(char::is_whitespace) else {
    return command_names(src.user_commands)
      .into_iter()
      .filter(|n| n.starts_with(line))
      .collect();
  };
  let (command, arg) = (&line[..split], line[split..].trim_start());
  match command {
    RENAME => src
      .selected
      .filter(|name| name.starts_with(arg))
      .map(|name| format!("{RENAME} {name}"))
      .into_iter()
      .collect(),
    CD if arg == "~" => vec![format!("{CD} ~/")],
    CD => {
      let (dir, prefix) = arg.split_at(arg.rfind('/').map_or(0, |i| i + 1));
      let hidden = prefix.starts_with('.');
      (src.subdirs)(dir)
        .into_iter()
        .filter(|n| n.starts_with(prefix) && (hidden || !n.starts_with('.')))
        .map(|n| format!("{CD} {dir}{n}/"))
        .collect()
    }
    SORT => SortKey::ALL
      .iter()
      .map(|k| k.name())
      .filter(|k| k.starts_with(arg))
      .map(|k| format!("{SORT} {k}"))
      .collect(),
    TASKLOG => (1..=src.task_logs)
      .map(|n| n.to_string())
      .filter(|n| n.starts_with(arg))
      .map(|n| format!("{TASKLOG} {n}"))
      .collect(),
    TAB_OPEN => (1..=9)
      .map(|n| n.to_string())
      .filter(|n| n.starts_with(arg))
      .map(|n| format!("{TAB_OPEN} {n}"))
      .collect(),
    OPEN_WITH => {
      let (head, program) = match arg.strip_prefix(DETACH_FLAG) {
        Some(after) if after.starts_with(char::is_whitespace) => {
          (format!("{OPEN_WITH} {DETACH_FLAG} "), after.trim_start())
        }
        _ => (format!("{OPEN_WITH} "), arg),
      };
      // Once the program is typed, its own arguments are not completed.
      if program.contains(char::is_whitespace) {
        return Vec::new();
      }
      (src.programs)()
        .iter()
        .filter(|p| p.starts_with(program))
        .map(|p| format!("{head}{p}"))
        .collect()
    }
    SHELL => complete_shell(line, arg, src),
    _ => Vec::new(),
  }
}

/// Completion for `shell [-flags] command`, as in ranger: the first word of the command
/// completes to a program on `PATH`; after a space the selected name is inserted; a partial
/// word completes to the names in the current directory. Names are backslash-escaped.
fn complete_shell(line: &str, arg: &str, src: &CompletionSource) -> Vec<String> {
  let command = match arg.strip_prefix('-') {
    Some(after) => match after.find(char::is_whitespace) {
      Some(end) => after[end..].trim_start(),
      // Still typing the flags.
      None => return Vec::new(),
    },
    None => arg,
  };
  let head = &line[..line.len() - command.len()];
  if !command.contains(' ') {
    return (src.programs)()
      .iter()
      .filter(|p| p.starts_with(command))
      .map(|p| format!("{head}{p} "))
      .collect();
  }
  if command.ends_with(' ') {
    return vec![match src.selected {
      Some(name) => format!("{line}{} ", crate::shell::shell_escape(name)),
      None => format!("{line}%s "),
    }];
  }
  let Some((before, word)) = line.rsplit_once(' ') else {
    return Vec::new();
  };
  (src.files)()
    .iter()
    .map(|n| crate::shell::shell_escape(n))
    .filter(|n| n.starts_with(word))
    .map(|n| format!("{before} {n}"))
    .collect()
}

/// `tasklog [n]`: no number is the latest log.
fn parse_task_log<'a>(
  mut args: impl Iterator<Item = &'a str>,
) -> Result<ConsoleCommand, ConsoleError> {
  let n = match args.next() {
    None => 1,
    Some(word) => match word.parse::<usize>() {
      Ok(n) if n >= 1 => n,
      _ => return Err(ConsoleError::BadTaskLogNumber(word.to_string())),
    },
  };
  if let Some(arg) = args.next() {
    return Err(ConsoleError::UnexpectedArgument {
      command: TASKLOG.to_string(),
      arg: arg.to_string(),
    });
  }
  Ok(ConsoleCommand::TaskLog(n))
}

fn parse_words<'a>(
  name: &str,
  mut args: impl Iterator<Item = &'a str>,
) -> Result<ConsoleCommand, ConsoleError> {
  if name == OPEN_WITH {
    let mut first = args.next();
    let detach = first == Some(DETACH_FLAG);
    if detach {
      first = args.next();
    }
    let program = first.ok_or(ConsoleError::MissingProgram(OPEN_WITH))?;
    let argv = std::iter::once(program)
      .chain(args)
      .map(str::to_string)
      .collect();
    return Ok(ConsoleCommand::OpenWith { argv, detach });
  }
  let action = match name {
    "q" => Action::Quit,
    "qa" | "quitall" => Action::QuitAll,
    "bulkrename" => Action::BulkRename,
    TAB_OPEN => {
      let n = args.next().unwrap_or_default();
      match n.parse::<u8>() {
        Ok(n @ 1..=9) => Action::TabOpen(n),
        _ => return Err(ConsoleError::BadTabNumber(n.to_string())),
      }
    }
    SORT => {
      let key = args.next().ok_or(ConsoleError::MissingSortKey)?;
      let key = key
        .parse::<SortKey>()
        .map_err(|_| ConsoleError::UnknownSortKey(key.to_string()))?;
      Action::Sort(key)
    }
    other => other
      .parse::<Action>()
      .map_err(|_| ConsoleError::Unknown(other.to_string()))?,
  };
  if let Some(arg) = args.next() {
    return Err(ConsoleError::UnexpectedArgument {
      command: name.to_string(),
      arg: arg.to_string(),
    });
  }
  Ok(ConsoleCommand::Action(action))
}

/// Lines kept in the command-line history.
pub const HISTORY_SIZE: usize = 100;

/// Lines run from the command line, oldest first, and the state of stepping through them
/// with `<Up>` and `<Down>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
  entries: Vec<String>,
  browse: Option<Browse>,
}

/// Where stepping through the history is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Browse {
  /// Index of the entry shown; `entries.len()` is the line being typed.
  index: usize,
  /// What was typed before stepping began. Only entries starting with it are visited, and it
  /// comes back when stepping past the newest one.
  draft: String,
}

impl History {
  /// A history holding `entries`, oldest first; blank lines are dropped and only the newest
  /// [`HISTORY_SIZE`] are kept.
  pub fn new(entries: impl IntoIterator<Item = String>) -> History {
    let mut history = History::default();
    for line in entries {
      history.push(&line);
    }
    history
  }

  pub fn entries(&self) -> &[String] {
    &self.entries
  }

  /// Adds a line that was run. A line already in the history moves to the end instead of
  /// being kept twice. Stepping starts over.
  pub fn push(&mut self, line: &str) {
    self.browse = None;
    let line = line.trim();
    if line.is_empty() {
      return;
    }
    self.entries.retain(|e| e != line);
    self.entries.push(line.to_string());
    let excess = self.entries.len().saturating_sub(HISTORY_SIZE);
    self.entries.drain(..excess);
  }

  /// Forgets where stepping was, after the line was edited or the command line closed.
  pub fn reset(&mut self) {
    self.browse = None;
  }

  /// The next older entry starting with what was typed (`current` when stepping begins),
  /// skipping ones equal to the line shown. `None` when there is none.
  pub fn older(&mut self, current: &str) -> Option<String> {
    let browse = self.browse.get_or_insert_with(|| Browse {
      index: self.entries.len(),
      draft: current.to_string(),
    });
    let found = self.entries[..browse.index]
      .iter()
      .rposition(|e| e.starts_with(&browse.draft) && e != current)?;
    browse.index = found;
    Some(self.entries[found].clone())
  }

  /// The next newer entry starting with what was typed, or that typed line itself after the
  /// newest one. `None` when not stepping.
  pub fn newer(&mut self, current: &str) -> Option<String> {
    let browse = self.browse.as_mut()?;
    let start = (browse.index + 1).min(self.entries.len());
    let next = self.entries[start..]
      .iter()
      .position(|e| e.starts_with(&browse.draft) && e != current);
    match next {
      Some(offset) => {
        browse.index = start + offset;
        Some(self.entries[browse.index].clone())
      }
      None => self.browse.take().map(|b| b.draft),
    }
  }
}
