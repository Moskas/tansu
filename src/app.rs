//! Application state and its update logic. Input arrives as [`Event`]s, is turned into
//! [`Action`]s through the keymap, and updates state. Side effects (I/O) are not performed
//! here; they are queued as [`Command`]s for the runtime, whose results come back as events.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use crate::action::Action;
use crate::clipboard;
use crate::config::{Config, UserCommand};
use crate::console::{self, CompletionSource, ConsoleCommand, EditOutcome, History, LineEditor};
use crate::event::Event;
use crate::fs::bulk::{self, Rename};
use crate::fs::mounts::{Backend, MountOp, Mounts, Volume};
use crate::fs::ops::{Conflict, OnConflict, Resolution};
use crate::fs::sort::sort_entries_by;
use crate::fs::{DirCount, DirListing, Entry, PasteMode, SortKey};
use crate::graphics::EncodedImage;
use crate::jobs::{ConflictPrompt, FinishedLog, JobId, JobKind, Jobs, PasteRequest, Progress};
use crate::keymap::{Key, KeyResult, Keymap};
use crate::nav::{Cursor, ScrollPos, passive_offset};
use crate::preview::{Preview, PreviewLimits};
use crate::search::Pattern;
use crate::shell::{MacroContext, ShellFlags, ShellMode, TabMacros};
use crate::vcs::{DirVcs, FileStatus, Mark, RepoStatus, VcsRequest};

const PREVIEW_CACHE_LIMIT: usize = 128;
const IMAGE_CACHE_LIMIT: usize = 8;
const INFO_TIMEOUT: Duration = Duration::from_secs(4);
/// Rows the cursor moves per mouse wheel step.
const WHEEL_ROWS: isize = 3;
/// Shown by `n`, `N` and `ms` when there is no search to act on.
const NO_SEARCH: &str = "no active search; press / to search first";
/// Longest gap between two clicks on the same entry that counts as a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How often the visible directories are checked for changes made by other programs.
const DIR_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Directories on MTP devices are checked this seldom: each check is a USB round trip,
/// queued behind everything else the device is asked.
const MTP_CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// Most bytes a text preview reads after being extended by scrolling.
const EXTENDED_MAX_BYTES: usize = 16 * 1024 * 1024;

/// How deeply custom commands may run one another, so a command that runs itself stops.
const MAX_COMMAND_DEPTH: usize = 8;

/// The entry drawn on `row` of a parent or preview column `height` rows tall, scrolled the
/// way the renderer scrolls it.
fn passive_hit<'a>(
  entries: &[&'a Entry],
  selected: usize,
  height: usize,
  row: usize,
) -> Option<&'a Entry> {
  let offset = passive_offset(selected, entries.len(), height);
  entries.get(offset + row).copied()
}

/// `1 item`, `3 items`.
fn items(n: usize) -> String {
  if n == 1 {
    "1 item".to_string()
  } else {
    format!("{n} items")
  }
}

/// Side effects requested by the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
  LoadDir(PathBuf),
  /// Report which of these directories changed since their listing, by modification time.
  CheckDirs(Vec<(PathBuf, Option<SystemTime>)>),
  /// Let the user edit `names`, entries of `dir`, in $EDITOR on the terminal; answered with
  /// [`App::on_bulk_edited`].
  BulkEdit {
    dir: PathBuf,
    names: Vec<String>,
  },
  /// Rename entries of `dir`.
  BulkRename {
    dir: PathBuf,
    renames: Vec<Rename>,
  },
  Preview {
    id: u64,
    entry: Entry,
    /// Size of the preview column (columns, rows), for encoding images.
    cells: Option<(u16, u16)>,
    /// Replaces the configured limits, for a text preview extended by scrolling.
    limits: Option<PreviewLimits>,
  },
  /// The pending preview is no longer wanted.
  CancelPreview,
  CountDirs(Vec<PathBuf>),
  VcsScan(VcsRequest),
  Open(PathBuf),
  /// Find the MIME type of the file being opened; answered by `Event::MimeDetected`.
  DetectMime(PathBuf),
  /// Run `argv` with `path` appended. A foreground program gets the terminal while tansu
  /// waits; a detached one runs in the background.
  Spawn {
    argv: Vec<String>,
    path: PathBuf,
    foreground: bool,
  },
  Rename {
    from: PathBuf,
    to: PathBuf,
  },
  /// Copy or move `sources` into the directory `dest`, as task `job`.
  Paste {
    job: JobId,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    mode: PasteMode,
    on_conflict: OnConflict,
  },
  /// Delete these paths for good, or move them into the trash at `trash`.
  Delete {
    job: JobId,
    paths: Vec<PathBuf>,
    trash: Option<PathBuf>,
  },
  /// Extract each of `archives` into the directory `dest`; with `skip_damaged`, without
  /// their damaged members.
  Extract {
    job: JobId,
    archives: Vec<PathBuf>,
    dest: PathBuf,
    skip_damaged: bool,
  },
  /// Stop a task, running or queued, undoing what it was halfway through.
  CancelJob(JobId),
  /// Pause (`true`) or resume a task.
  PauseJob(JobId, bool),
  /// Create a directory (`dir`) or an empty file, with missing parents.
  Create {
    path: PathBuf,
    dir: bool,
  },
  /// Put this on the system clipboard.
  Clipboard(clipboard::Content),
  /// Run `script` with the user's shell in `cwd`, with `env` added to its environment.
  /// `program` names it in messages. The command lines it writes into `$TANSU_CMD` are run
  /// once it exits.
  Shell {
    script: OsString,
    cwd: PathBuf,
    mode: ShellMode,
    program: String,
    env: Vec<(OsString, OsString)>,
  },
  /// Run `script` as a shell task (`:shell -b`): in the background, with its output in a
  /// log, reported as the task `job`.
  ShellTask {
    job: JobId,
    script: OsString,
    cwd: PathBuf,
    program: String,
    env: Vec<(OsString, OsString)>,
  },
  /// Delete a shell task's log that is no longer kept.
  RemoveLog(PathBuf),
  /// Record a visit to this directory in the zoxide database.
  ZoxideAdd(PathBuf),
  /// Measure the free and total space of the volumes mounted at these paths, each on a
  /// thread of its own; answered by one `Event::VolumeSpace` each.
  VolumeSpace(Vec<PathBuf>),
  /// Find the volumes that are or could be mounted; answered by `Event::Mounts`. `home` tells
  /// the user's volumes from the system's.
  ScanMounts {
    home: Option<PathBuf>,
  },
  /// Mount, unmount or eject `volume` in the background; answered by `Event::MountDone`.
  /// With `enter`, the volume is entered once mounted.
  MountOp {
    op: MountOp,
    volume: Volume,
    enter: bool,
    home: Option<PathBuf>,
  },
  /// Look up the best zoxide match for `keywords`, other than `exclude`.
  Zoxide {
    keywords: Vec<String>,
    exclude: PathBuf,
  },
}

#[derive(Debug, Clone)]
pub enum DirState {
  Loading,
  Loaded(Arc<DirListing>),
  Failed(String),
}

#[derive(Debug, Clone)]
pub enum PreviewStatus {
  Loading,
  Ready(Arc<Preview>),
  Failed(String),
}

/// The preview for the currently selected entry.
#[derive(Debug, Clone)]
pub struct PreviewSlot {
  pub path: PathBuf,
  stamp: (i64, u64),
  /// Preview column size the content was requested for.
  cells: Option<(u16, u16)>,
  pub status: PreviewStatus,
  /// The encoded image of an image preview; `None` when it could not be encoded.
  pub image: Option<Arc<EncodedImage>>,
  /// First row of text or metadata shown; scrolls independently of the cursor.
  pub scroll: usize,
  /// How many times a truncated text preview was extended by scrolling to its end.
  level: u32,
}

impl PreviewSlot {
  fn new(path: PathBuf, stamp: (i64, u64), cells: Option<(u16, u16)>) -> Self {
    PreviewSlot {
      path,
      stamp,
      cells,
      status: PreviewStatus::Loading,
      image: None,
      scroll: 0,
      level: 0,
    }
  }

  /// Whether the content depends on the preview size and was made for a different one.
  fn stale_size(&self, cells: Option<(u16, u16)>) -> bool {
    let sized = match &self.status {
      PreviewStatus::Loading => true,
      PreviewStatus::Ready(p) => matches!(**p, Preview::Image(_)),
      PreviewStatus::Failed(_) => false,
    };
    sized && self.cells != cells
  }
}

struct CachedPreview {
  stamp: (i64, u64),
  cells: Option<(u16, u16)>,
  content: Arc<Preview>,
  image: Option<Arc<EncodedImage>>,
  level: u32,
}

/// A question waiting for the user to answer it with `y`; any other key says no.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
  pub action: ConfirmAction,
  /// The names to list above the question.
  pub names: Vec<String>,
}

/// What a `y` does. Fixed when the question was asked, so nothing that happens before the
/// answer (a reload, a moved cursor) changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
  /// Delete these paths, or move them to the trash. Directories are listed ending in `/`
  /// (they go with their contents).
  Delete { trash: bool, paths: Vec<PathBuf> },
  /// Extract these archives into `dest` without their damaged members (`damaged` of them,
  /// which are listed).
  ExtractDamaged {
    archives: Vec<PathBuf>,
    dest: PathBuf,
    damaged: usize,
  },
  /// Rename entries of `dir`, as edited in $EDITOR.
  BulkRename { dir: PathBuf, renames: Vec<Rename> },
}

impl Confirm {
  /// The question shown in the status bar.
  pub fn question(&self) -> String {
    match &self.action {
      ConfirmAction::Delete { trash, paths } => {
        let what = match paths.as_slice() {
          [one] => format!("`{}`", display_name(one)),
          many => items(many.len()),
        };
        if *trash {
          format!("Move {what} to the trash? (y/N)")
        } else {
          format!("Delete {what} permanently? (y/N)")
        }
      }
      ConfirmAction::ExtractDamaged {
        archives, damaged, ..
      } => {
        let files = if *damaged == 1 {
          "1 damaged file".to_string()
        } else {
          format!("{damaged} damaged files")
        };
        match archives.as_slice() {
          [one] => format!(
            "`{}` has {files}. Extract the rest? (y/N)",
            display_name(one)
          ),
          many => format!(
            "{} archives have {files}. Extract the rest? (y/N)",
            many.len()
          ),
        }
      }
      ConfirmAction::BulkRename { renames, .. } => match renames.as_slice() {
        [one] => format!(
          "Rename `{}` to `{}`? (y/N)",
          crate::fs::entry::sanitize(&one.from),
          crate::fs::entry::sanitize(&one.to)
        ),
        many => format!("Rename {}? (y/N)", items(many.len())),
      },
    }
  }

  /// The title of the list above the question.
  pub fn title(&self) -> &'static str {
    match self.action {
      ConfirmAction::Delete { trash: true, .. } => " Move to the trash ",
      ConfirmAction::Delete { trash: false, .. } => {
        " Delete permanently, directories with their contents "
      }
      ConfirmAction::ExtractDamaged { .. } => " Damaged: their data fails its checksum ",
      ConfirmAction::BulkRename { .. } => " Rename ",
    }
  }

  /// Whether to draw the question as a warning: something is lost or broken.
  pub fn is_warning(&self) -> bool {
    !matches!(
      self.action,
      ConfirmAction::Delete { trash: true, .. } | ConfirmAction::BulkRename { .. }
    )
  }
}

/// The last component of `path`, made safe to draw.
pub fn display_name(path: &Path) -> String {
  path
    .file_name()
    .map(|n| crate::fs::entry::sanitize(&n.to_string_lossy()))
    .unwrap_or_default()
}

/// The result of opening a file in chooser mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
  /// The opened file, for `--choosefile`.
  pub file: PathBuf,
  /// For `--choosefiles`, as ranger picks them: the marks left in other directories, then
  /// the marked or selected entries of the current one.
  pub files: Vec<PathBuf>,
}

/// Highest tab number; tabs are numbered 1 to 9 so `<A-1>`..`<A-9>` reach each of them.
const MAX_TABS: usize = 9;

/// The device list shown as the current column: the level above `/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevicesView {
  /// The volume under the cursor, in [`App::device_volumes`].
  pub index: usize,
}

/// A row of the device list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeviceRow<'a> {
  /// The heading of a group of kinds: `internal`, `removable`, `phone`, `network`.
  Group(&'static str),
  Volume(&'a Volume),
}

/// The group of the device list a kind of volume is shown in.
pub fn device_group(kind: crate::fs::mounts::VolumeKind) -> &'static str {
  use crate::fs::mounts::VolumeKind;
  match kind {
    VolumeKind::Disk => "internal",
    VolumeKind::Removable | VolumeKind::Optical => "removable",
    VolumeKind::Phone => "phone",
    VolumeKind::Network => "network",
  }
}

/// The row of `rows` showing the `index`-th volume.
pub fn device_row_of(rows: &[DeviceRow<'_>], index: usize) -> usize {
  rows
    .iter()
    .enumerate()
    .filter(|(_, r)| matches!(r, DeviceRow::Volume(_)))
    .nth(index)
    .map_or(0, |(i, _)| i)
}

/// A tab that is not shown, as it was left. Like ranger, a tab has its own directory and
/// selection; marks, the buffer, the search and the settings are shared.
#[derive(Debug, Clone)]
struct Tab {
  cwd: PathBuf,
  /// The entry selected in `cwd`.
  selected: Option<PathBuf>,
  /// Directory left by the tab's last directory change, for `:cd -`.
  previous_dir: Option<PathBuf>,
}

/// An open tab as its label in the header shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct TabSummary {
  pub number: usize,
  /// Its directory's name, safe to draw.
  pub name: String,
  /// The state of a task started from it.
  pub task: Option<TabTask>,
  /// Entries marked in its directory that file operations would act on.
  pub marks: usize,
}

/// The state of a tab's task, as far as its label shows it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TabTask {
  /// Waiting for an answer to a question (a paste conflict).
  Waiting,
  Paused,
  Running {
    since: Instant,
    /// The part done, when it is known.
    fraction: Option<f64>,
  },
}

/// Entries copied (`yy`) or cut (`dd`), waiting to be pasted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBuffer {
  pub paths: Vec<PathBuf>,
  pub mode: PasteMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageLevel {
  Info,
  Error,
}

#[derive(Debug, Clone)]
pub struct Message {
  pub text: String,
  pub level: MessageLevel,
  at: Instant,
}

pub struct App {
  pub config: Config,
  pub keymap: Keymap,
  /// `user@host` for the header.
  pub user_host: String,
  /// Uid of the user running tansu, for ownership-dependent styling.
  pub uid: u32,
  pub home: Option<PathBuf>,
  pub cwd: PathBuf,
  /// Components of `cwd` that are symlinks (as paths, `cwd` included), for the header.
  pub cwd_symlinks: HashSet<PathBuf>,
  pub show_hidden: bool,
  /// List directories only (`--show-only-dirs`), for picking a directory.
  pub show_only_dirs: bool,
  /// Order of entries in every listing; directories always come first.
  pub sort: SortKey,
  pub show_help: bool,
  /// First binding shown in the help overlay, when it does not fit on screen.
  pub help_scroll: usize,
  /// The `:` command line, while it is open.
  pub console: Option<LineEditor>,
  /// Lines run from the command line, recalled with `<Up>` and `<Down>`.
  pub history: History,
  /// A deletion waiting for confirmation; the next key answers it.
  pub confirm: Option<Confirm>,
  /// The trash `dT` moves entries into (`$XDG_DATA_HOME/Trash`). `None` refuses to trash.
  pub trash_dir: Option<PathBuf>,
  /// Tab completion candidates for the command line and the one currently shown.
  completion: Option<(Vec<String>, usize)>,
  /// Programs on `PATH`, scanned the first time `open_with` is completed.
  programs: OnceCell<Vec<String>>,
  /// Show file metadata instead of the content preview (directories keep their listing).
  pub show_metadata: bool,
  pub should_quit: bool,
  /// Set when running as a file chooser (`--choosefile`, `--choosefiles`): opening a file
  /// then records it in `chosen` and quits instead of starting the opener.
  pub chooser: bool,
  /// What was chosen, `None` when tansu quit without choosing.
  pub chosen: Option<Chosen>,
  /// Copy/cut buffer, kept across directory changes.
  pub buffer: Option<FileBuffer>,
  /// Marked entries (`<Space>`, `v`), by full path. Like ranger, marks are kept per directory
  /// across directory changes; operations use the marks of the current directory only.
  marked: HashSet<PathBuf>,
  pub message: Option<Message>,
  pub preview: Option<PreviewSlot>,
  /// Copies, moves, deletions and extractions, running or queued.
  pub jobs: Jobs,
  dirs: HashMap<PathBuf, DirState>,
  counts: HashMap<PathBuf, DirCount>,
  cursor: Cursor,
  /// Indices into the current listing that pass the hidden filter.
  visible: Vec<usize>,
  visible_file_bytes: u64,
  /// Selected entry name per directory, restored when coming back.
  remembered: HashMap<PathBuf, String>,
  rows: usize,
  width: u16,
  pending_dirs: HashSet<PathBuf>,
  preview_cache: HashMap<PathBuf, CachedPreview>,
  next_preview_id: u64,
  pending_preview: Option<u64>,
  /// VCS context per listed directory, and repository status per root.
  vcs_dirs: HashMap<PathBuf, DirVcs>,
  repos: HashMap<PathBuf, Arc<RepoStatus>>,
  /// Directories whose next VCS scan must bypass the cache (after reload).
  vcs_force: HashSet<PathBuf>,
  /// The active search as typed, and parsed. Kept across directory changes, like vim's,
  /// until cleared with `<Esc>` or by cancelling the search prompt. While it is set, entries
  /// that do not match it are drawn dim.
  search: Option<(String, Pattern)>,
  /// Directory left by the last directory change, for `:cd -`.
  previous_dir: Option<PathBuf>,
  /// Entry to select once the given directory is listed again (after a rename).
  select_after_load: Option<(PathBuf, String)>,
  /// When the visible directories were last checked for outside changes.
  last_dir_check: Instant,
  /// When directories on MTP devices were last checked for changes.
  last_mtp_check: Instant,
  /// The last left click in the current column (its row and the entry it selected), for
  /// detecting double clicks.
  last_click: Option<(Instant, usize, PathBuf)>,
  /// Number of the tab shown. Its state is the one in the fields above.
  current_tab: usize,
  /// The other tabs, by number. Numbers can have gaps (`<A-5>` with two tabs open).
  tabs: std::collections::BTreeMap<usize, Tab>,
  /// Closed tabs, the last closed at the end, for `uq`.
  closed_tabs: Vec<Tab>,
  commands: Vec<Command>,
  /// How many custom commands are running, one inside another.
  command_depth: usize,
  /// Command lines from `--cmd`, run once the current directory is first listed.
  startup_commands: Vec<String>,
  /// The volumes that are or could be mounted, as last scanned.
  pub mounts: Mounts,
  /// A volume scan is running; `mounts_stale`: something changed since it started.
  mounts_scanning: bool,
  mounts_stale: bool,
  /// The device list, while it is shown in place of the current directory.
  pub devices: Option<DevicesView>,
  /// Free and total bytes of mounted volumes by mount point, and those being measured.
  volume_space: HashMap<PathBuf, (u64, u64)>,
  space_pending: HashSet<PathBuf>,
}

impl App {
  /// Creates the app showing `start`, with `select` (a file name in it) under the cursor.
  pub fn new(
    config: Config,
    keymap: Keymap,
    start: PathBuf,
    select: Option<String>,
    user_host: String,
    home: Option<PathBuf>,
  ) -> Self {
    let mut app = App {
      show_hidden: config.show_hidden,
      show_only_dirs: false,
      sort: config.sort,
      config,
      keymap,
      user_host,
      uid: crate::fs::meta::current_uid(),
      home,
      cwd: start.clone(),
      cwd_symlinks: HashSet::new(),
      show_help: false,
      help_scroll: 0,
      console: None,
      history: History::default(),
      confirm: None,
      trash_dir: None,
      completion: None,
      programs: OnceCell::new(),
      show_metadata: false,
      should_quit: false,
      chooser: false,
      chosen: None,
      buffer: None,
      marked: HashSet::new(),
      message: None,
      preview: None,
      jobs: Jobs::default(),
      dirs: HashMap::new(),
      counts: HashMap::new(),
      cursor: Cursor::default(),
      visible: Vec::new(),
      visible_file_bytes: 0,
      remembered: HashMap::new(),
      rows: 0,
      width: 0,
      pending_dirs: HashSet::new(),
      preview_cache: HashMap::new(),
      next_preview_id: 0,
      pending_preview: None,
      vcs_dirs: HashMap::new(),
      repos: HashMap::new(),
      vcs_force: HashSet::new(),
      search: None,
      previous_dir: None,
      select_after_load: None,
      last_dir_check: Instant::now(),
      last_mtp_check: Instant::now(),
      last_click: None,
      current_tab: 1,
      tabs: std::collections::BTreeMap::new(),
      closed_tabs: Vec::new(),
      commands: Vec::new(),
      command_depth: 0,
      startup_commands: Vec::new(),
      mounts: Mounts::default(),
      mounts_scanning: false,
      mounts_stale: false,
      devices: None,
      volume_space: HashMap::new(),
      space_pending: HashSet::new(),
    };
    app.enter_dir(start, select);
    app
  }

  /// Drains the side effects requested since the last call.
  pub fn take_commands(&mut self) -> Vec<Command> {
    std::mem::take(&mut self.commands)
  }

  // ---- read access for rendering ----

  pub fn cursor(&self) -> Cursor {
    self.cursor
  }

  pub fn rows(&self) -> usize {
    self.rows
  }

  /// Number of the tab shown.
  pub fn current_tab(&self) -> usize {
    self.current_tab
  }

  /// Numbers of the open tabs, in order.
  pub fn tab_numbers(&self) -> Vec<usize> {
    let mut numbers: Vec<usize> = self.tabs.keys().copied().collect();
    numbers.push(self.current_tab);
    numbers.sort_unstable();
    numbers
  }

  /// The open tabs in order, with what their labels in the header show.
  pub fn tab_summaries(&self) -> Vec<TabSummary> {
    self
      .tab_numbers()
      .into_iter()
      .map(|number| {
        let cwd = match self.tabs.get(&number) {
          Some(tab) => tab.cwd.as_path(),
          None => self.cwd.as_path(),
        };
        let name = match display_name(cwd) {
          name if name.is_empty() => "/".to_string(),
          name => crate::fs::entry::sanitize(&name),
        };
        TabSummary {
          number,
          name,
          task: self.tab_task(number),
          marks: if self.marked.is_empty() {
            0
          } else {
            self.marked_in(cwd).len()
          },
        }
      })
      .collect()
  }

  /// The task tab `number`'s label shows, picked like the status bar's: one waiting for an
  /// answer, else a running one, else the first queued.
  fn tab_task(&self, number: usize) -> Option<TabTask> {
    let mut own = self.jobs.list.iter().filter(|j| j.tab == number);
    let job = own
      .clone()
      .find(|j| j.prompt.is_some())
      .or_else(|| own.clone().find(|j| j.is_running()))
      .or_else(|| own.next())?;
    Some(if job.prompt.is_some() {
      TabTask::Waiting
    } else if job.paused {
      TabTask::Paused
    } else {
      TabTask::Running {
        since: job.created,
        fraction: job.progress.fraction(),
      }
    })
  }

  pub fn dir_state(&self, path: &Path) -> Option<&DirState> {
    self.dirs.get(path)
  }

  pub fn listing(&self, path: &Path) -> Option<&Arc<DirListing>> {
    match self.dirs.get(path) {
      Some(DirState::Loaded(l)) => Some(l),
      _ => None,
    }
  }

  pub fn visible_len(&self) -> usize {
    self.visible.len()
  }

  pub fn visible_entry(&self, i: usize) -> Option<&Entry> {
    let idx = *self.visible.get(i)?;
    self.listing(&self.cwd)?.entries.get(idx)
  }

  pub fn selected(&self) -> Option<&Entry> {
    self.visible_entry(self.cursor.index)
  }

  pub fn is_marked(&self, path: &Path) -> bool {
    self.marked.contains(path)
  }

  /// Marked entries of the current directory that pass the hidden filter, in listing order.
  pub fn marked_entries(&self) -> Vec<&Entry> {
    (0..self.visible.len())
      .filter_map(|i| self.visible_entry(i))
      .filter(|e| self.marked.contains(&e.path))
      .collect()
  }

  /// What file operations act on: the marked entries, or the selected one when none are.
  pub fn selection(&self) -> Vec<&Entry> {
    let marked = self.marked_entries();
    if marked.is_empty() {
      self.selected().into_iter().collect()
    } else {
      marked
    }
  }

  /// Number of entries in a directory, hidden ones included (as ranger counts).
  pub fn dir_count(&self, path: &Path) -> Option<usize> {
    self.counts.get(path).map(|c| c.all)
  }

  /// Repository context for the status bar, as ranger shows it: when the selection is a
  /// repository root, or a file in a tracked current directory. Returns the repository and
  /// the selection's own status.
  pub fn vcs_selection(&self) -> Option<(&RepoStatus, FileStatus)> {
    if !self.config.vcs_aware {
      return None;
    }
    let entry = self.selected()?;
    if entry.is_dir() {
      let repo = self.repos.get(&entry.path)?;
      return Some((repo, repo.summary));
    }
    let root = self.vcs_dirs.get(&self.cwd)?.root.as_ref()?;
    let repo = self.repos.get(root)?;
    Some((repo, repo.status_of(&entry.path, false)))
  }

  /// VCS marks for `entry`, listed in `dir`: a remote mark for repository roots (or a
  /// blank when siblings are roots), then the file status. Empty outside version control.
  pub fn vcs_marks(&self, dir: &Path, entry: &Entry) -> Vec<Mark> {
    if !self.config.vcs_aware {
      return Vec::new();
    }
    let Some(info) = self.vcs_dirs.get(dir) else {
      return Vec::new();
    };
    // Like ranger, nothing is tracked inside the repository's own `.git` directory.
    if let Some(root) = &info.root
      && dir.starts_with(root.join(".git"))
    {
      return Vec::new();
    }
    let tracked = info.root.as_ref().and_then(|r| self.repos.get(r));
    let own = if entry.is_dir() {
      self.repos.get(&entry.path)
    } else {
      None
    };
    let status = match (own, tracked) {
      (Some(repo), _) => repo.summary,
      (None, Some(repo)) => repo.status_of(&entry.path, entry.is_dir()),
      (None, None) if info.has_repo_child => return vec![Mark::Blank, Mark::Blank],
      (None, None) => return Vec::new(),
    };
    let mut marks = Vec::with_capacity(2);
    match own {
      Some(repo) => marks.push(Mark::Remote(repo.remote)),
      None if info.has_repo_child => marks.push(Mark::Blank),
      None => {}
    }
    marks.push(Mark::File(status));
    marks
  }

  /// Name of the entry last selected in `dir`, if any.
  pub fn remembered(&self, dir: &Path) -> Option<&str> {
    self.remembered.get(dir).map(String::as_str)
  }

  pub fn visible_file_bytes(&self) -> u64 {
    self.visible_file_bytes
  }

  pub fn free_space(&self) -> Option<u64> {
    self.listing(&self.cwd).and_then(|l| l.free)
  }

  pub fn scroll_pos(&self) -> ScrollPos {
    ScrollPos::compute(self.cursor.offset, self.visible.len(), self.rows)
  }

  pub fn is_visible(&self, entry: &Entry) -> bool {
    (self.show_hidden || !entry.is_hidden()) && (!self.show_only_dirs || entry.is_dir())
  }

  /// The entries the parent column shows (`listing` is the parent's) and the position of the
  /// current directory among them. The current directory is kept even when it is hidden.
  pub fn parent_entries<'a>(&self, listing: &'a DirListing) -> (Vec<&'a Entry>, Option<usize>) {
    let entries: Vec<&Entry> = listing
      .entries
      .iter()
      .filter(|e| self.is_visible(e) || e.path == self.cwd)
      .collect();
    let selected = entries.iter().position(|e| e.path == self.cwd);
    (entries, selected)
  }

  /// The entries a directory preview shows and the one drawn selected: the entry last
  /// selected in that directory, or the first.
  pub fn preview_entries<'a>(&self, listing: &'a DirListing) -> (Vec<&'a Entry>, usize) {
    let entries: Vec<&Entry> = listing
      .entries
      .iter()
      .filter(|e| self.is_visible(e))
      .collect();
    let selected = self
      .remembered(&listing.path)
      .and_then(|name| entries.iter().position(|e| e.name == name))
      .unwrap_or(0);
    (entries, selected)
  }

  // ---- updates ----

  pub fn handle_event(&mut self, event: Event) {
    match event {
      Event::Key(k) => {
        let Some(key) = Key::from_event(&k) else {
          return;
        };
        self.handle_key(key);
      }
      Event::Mouse(m) => self.handle_mouse(m),
      Event::Resize(w, h) => self.set_size(w, h),
      Event::Tick => self.tick(),
      Event::DirLoaded { path, result } => self.on_dir_loaded(path, result),
      Event::DirsChanged(dirs) => self.on_dirs_changed(dirs),
      Event::BulkRenamed { dir, outcome } => self.on_bulk_renamed(dir, outcome),
      Event::PreviewReady {
        id,
        path,
        result,
        image,
      } => self.on_preview(id, path, result, image),
      Event::Counts(counts) => self.counts.extend(counts),
      Event::Renamed { from, to, result } => self.on_renamed(from, to, result),
      Event::JobProgress { job, progress } => self.on_job_progress(job, progress),
      Event::ShellTaskStarted { job, log } => {
        if let Some(j) = self.jobs.get_mut(job) {
          j.started.get_or_insert_with(Instant::now);
          j.log = Some(log);
        } else {
          self.commands.push(Command::RemoveLog(log));
        }
      }
      Event::ShellTaskDone {
        job,
        result,
        commands,
      } => self.on_shell_task_done(job, result, commands),
      Event::PasteConflicts { job, conflicts } => self.on_conflicts(job, conflicts),
      Event::Pasted {
        job,
        dest,
        mode,
        results,
        stopped,
      } => {
        let finished = self.jobs.remove(job);
        self.on_pasted(dest, mode, results, stopped);
        self.job_finished(finished);
      }
      Event::Deleted {
        job,
        trashed,
        results,
        stopped,
      } => {
        let finished = self.jobs.remove(job);
        self.on_deleted(trashed, results, stopped);
        self.job_finished(finished);
      }
      Event::Created { path, dir, result } => self.on_created(path, dir, result),
      Event::Extracted {
        job,
        dest,
        results,
        stopped,
      } => {
        let finished = self.jobs.remove(job);
        self.on_extracted(dest, results, stopped);
        self.job_finished(finished);
      }
      Event::Clipboard(result) => {
        if let Err(e) = result {
          self.set_error(e);
        }
      }
      Event::ProgramExited {
        program,
        result,
        commands,
      } => self.on_foreground_exit(&program, result, commands),
      Event::DetachedExited { commands } => {
        let cwd = self.cwd.clone();
        self.request_dir(&cwd, true);
        self.run_script_commands(commands);
      }
      Event::Zoxide(result) => match result {
        Ok(path) => self.go_to(path, console::Z),
        Err(e) => self.set_error(e),
      },
      Event::MimeDetected { path, mime } => self.on_mime_detected(path, mime),
      Event::MountsChanged => self.scan_mounts(),
      Event::VolumeSpace { mount_point, space } => self.on_volume_space(mount_point, space),
      Event::Mounts(mounts) => self.on_mounts(mounts),
      Event::MountDone {
        op,
        volume,
        enter,
        result,
        mounts,
      } => self.on_mount_done(op, &volume, enter, result, mounts),
      Event::Vcs { dir, info, repos } => {
        self.vcs_dirs.insert(dir, info);
        for repo in repos {
          self.repos.insert(repo.root.clone(), repo);
        }
      }
    }
  }

  pub fn handle_key(&mut self, key: Key) {
    // Answered before the keymap sees the key: `y` also starts the yank bindings.
    if let Some(confirm) = self.confirm.take() {
      if key.code == KeyCode::Char('y') && key.mods.is_empty() {
        self.run_confirmed(confirm.action);
      } else {
        self.set_info("cancelled");
      }
      return;
    }
    if self.show_help {
      // Scrolling keys move the list; any other key closes the overlay.
      if !self.scroll_help_key(key) {
        self.show_help = false;
        self.keymap.reset();
      }
      return;
    }
    if self.console.is_some() {
      let forward = match key.code {
        KeyCode::Tab if key.mods.is_empty() => Some(true),
        KeyCode::BackTab => Some(false),
        _ => None,
      };
      if let Some(forward) = forward {
        self.complete_command_line(forward);
        return;
      }
      if self.step_history(key) {
        return;
      }
    }
    if let Some(editor) = &mut self.console {
      let searching = editor.input().split_whitespace().next() == Some(console::SEARCH);
      match editor.handle_key(key) {
        EditOutcome::Continue => self.history.reset(),
        EditOutcome::Cancel => {
          self.console = None;
          self.history.reset();
          // Backing out of a search ends the previous one too, so `n` does not revive it.
          if searching {
            self.clear_search();
          }
        }
        EditOutcome::Submit(line) => {
          self.console = None;
          self.history.push(&line);
          self.run_command_line(&line);
        }
      }
      return;
    }
    if self.tasks_visible() {
      self.keymap.reset();
      self.tasks_key(key);
      return;
    }
    match self.keymap.feed(key) {
      KeyResult::Action(action) => self.dispatch(action),
      KeyResult::Line(line) => {
        self.message = None;
        self.run_command_line(&line);
      }
      KeyResult::Pending | KeyResult::Unbound => {}
    }
  }

  /// Mouse input, following ranger: the wheel moves the cursor (over the parent column it
  /// steps through sibling directories, over a text or metadata preview it scrolls that
  /// preview), a left click selects the entry under it (in the
  /// parent or preview column, by entering that column's directory), and a right click or
  /// a double click opens it.
  pub fn handle_mouse(&mut self, ev: MouseEvent) {
    if self.confirm.is_some() {
      // A click answers no; the wheel is ignored so it cannot move what is listed.
      if matches!(ev.kind, MouseEventKind::Down(_)) {
        self.confirm = None;
        self.set_info("cancelled");
      }
      return;
    }
    if self.show_help {
      // The wheel scrolls the help overlay; any click closes it, like any other key.
      match ev.kind {
        MouseEventKind::ScrollUp => self.scroll_help(-3),
        MouseEventKind::ScrollDown => self.scroll_help(3),
        _ => {}
      }
      if matches!(ev.kind, MouseEventKind::Down(_)) {
        self.show_help = false;
        self.keymap.reset();
      }
      return;
    }
    if self.console.is_some() || self.tasks_visible() {
      return;
    }
    if ev.row == 0 {
      self.header_mouse(ev);
      return;
    }
    let inner = crate::ui::layout::body_inner(self.width, self.rows as u16);
    let (cols, _) = crate::ui::layout::split_columns(inner, self.config.column_ratios);
    let pos = Position::new(ev.column, ev.row);
    let Some((column, area)) =
      (0..3).find_map(|i| cols[i].filter(|r| r.contains(pos)).map(|r| (i, r)))
    else {
      return;
    };
    let row = (ev.row - area.y) as usize;
    let last_click = self.last_click.take();
    self.keymap.reset();
    self.message = None;
    match ev.kind {
      MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
        let dir = if ev.kind == MouseEventKind::ScrollUp {
          -1
        } else {
          1
        };
        // A file's preview scrolls on its own (or not at all, for images), decided by the
        // selection rather than by whether the preview has loaded yet. Over a directory
        // listing the wheel moves the cursor like the other columns.
        let over_file = column == 2 && self.selected().is_some_and(|e| !e.is_dir());
        if self.devices.is_some() {
          self.move_device(dir);
        } else if column == 0 {
          // At a volume's root the parent column lists devices, not siblings.
          if self.volume_root().is_none() {
            self.step_parent(dir);
          }
        } else if over_file {
          self.scroll_preview(dir * WHEEL_ROWS);
        } else {
          self.move_cursor(dir * WHEEL_ROWS);
        }
      }
      MouseEventKind::Down(MouseButton::Left) => self.click(column, row, false, last_click),
      MouseEventKind::Down(MouseButton::Right) => self.click(column, row, true, last_click),
      _ => {}
    }
  }

  /// Mouse input on the header, as in ranger: a click on a tab's number goes to that tab and
  /// the wheel steps through the tabs.
  fn header_mouse(&mut self, ev: MouseEvent) {
    match ev.kind {
      MouseEventKind::Down(MouseButton::Left) => {
        let clicked = crate::ui::header::tab_bar(self, self.width)
          .into_iter()
          .find(|t| (t.x..t.x + t.width).contains(&ev.column))
          .and_then(|t| t.target);
        if let Some(number) = clicked {
          self.keymap.reset();
          self.open_tab(number);
        }
      }
      MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
        self.keymap.reset();
        self.step_tab(ev.kind == MouseEventKind::ScrollDown);
      }
      _ => {}
    }
  }

  /// A click on `row` of `column`; `open` for a right click.
  fn click(
    &mut self,
    column: usize,
    row: usize,
    open: bool,
    last_click: Option<(Instant, usize, PathBuf)>,
  ) {
    if self.devices.is_some() {
      match column {
        0 => self.click_device(row, open),
        1 => self.click_device_root(row, open),
        _ => {}
      }
      return;
    }
    if column == 0 && self.volume_root().is_some() {
      return self.click_device(row, open);
    }
    match column {
      0 => {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
          return;
        };
        let Some(listing) = self.listing(&parent).cloned() else {
          return;
        };
        let (entries, selected) = self.parent_entries(&listing);
        if let Some(entry) = passive_hit(&entries, selected.unwrap_or(0), self.rows, row) {
          self.click_passive(&parent, entry, open);
        }
      }
      1 => {
        // The first click may have scrolled the list, so a double click is two clicks on
        // the same row, whatever entry is under it now, while the selection is unchanged.
        let double = !open
          && last_click.is_some_and(|(at, r, p)| {
            r == row && at.elapsed() <= DOUBLE_CLICK && self.selected().is_some_and(|e| e.path == p)
          });
        if double {
          return self.open_selected();
        }
        let index = self.cursor.offset + row;
        let Some(path) = self.visible_entry(index).map(|e| e.path.clone()) else {
          return;
        };
        self.set_cursor(index);
        if open {
          self.open_selected();
        } else {
          self.last_click = Some((Instant::now(), row, path));
        }
      }
      _ => {
        let Some(slot) = &self.preview else {
          return;
        };
        let content = match &slot.status {
          PreviewStatus::Ready(p) => Arc::clone(p),
          _ => return,
        };
        let dir = slot.path.clone();
        match &*content {
          Preview::Directory(listing) => {
            let (entries, selected) = self.preview_entries(listing);
            if let Some(entry) = passive_hit(&entries, selected, self.rows, row) {
              self.click_passive(&dir, entry, open);
            }
          }
          // A file's preview: a right click opens the file, as in ranger.
          _ if open => self.open_selected(),
          _ => {}
        }
      }
    }
  }

  /// A click on `entry`, listed in `dir` in the parent or preview column. A right click on a
  /// directory enters it; otherwise `dir` is entered with `entry` selected.
  fn click_passive(&mut self, dir: &Path, entry: &Entry, open: bool) {
    if open && entry.is_dir() {
      self.enter_dir(entry.path.clone(), None);
    } else {
      self.enter_dir(dir.to_path_buf(), Some(entry.name.clone()));
    }
  }

  /// Enters the next (`delta` > 0) or previous sibling directory of the current one.
  fn step_parent(&mut self, delta: isize) {
    let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
      return;
    };
    let Some(listing) = self.listing(&parent).cloned() else {
      return;
    };
    let (entries, Some(at)) = self.parent_entries(&listing) else {
      return;
    };
    let next = if delta > 0 {
      entries[at + 1..].iter().find(|e| e.is_dir())
    } else {
      entries[..at].iter().rev().find(|e| e.is_dir())
    };
    if let Some(entry) = next {
      self.enter_dir(entry.path.clone(), None);
    }
  }

  /// Parses and runs a line typed into the command line, a custom command from the config
  /// included.
  pub fn run_command_line(&mut self, line: &str) {
    let (name, args) = console::split_command(line);
    if let Some(cmd) = self.config.commands.get(name) {
      let (name, args, cmd) = (name.to_string(), args.to_string(), cmd.clone());
      self.run_user_command(&name, &args, &cmd);
      return;
    }
    let parsed = console::parse(line);
    // Commands on the selection would act on the directory hidden under the device list.
    if self.devices.is_some()
      && let Some(Ok(
        ConsoleCommand::OpenWith { .. }
        | ConsoleCommand::Rename(_)
        | ConsoleCommand::Shell { .. }
        | ConsoleCommand::Search(_)
        | ConsoleCommand::Create { .. },
      )) = &parsed
    {
      self.set_error(format!("{name}: not in the device list"));
      return;
    }
    match parsed {
      None => {}
      Some(Err(e)) => self.set_error(e.to_string()),
      Some(Ok(ConsoleCommand::Action(action))) => self.dispatch(action),
      Some(Ok(ConsoleCommand::OpenWith { argv, detach })) => self.open_with(argv, detach),
      Some(Ok(ConsoleCommand::Rename(name))) => self.rename_selected(&name),
      Some(Ok(ConsoleCommand::Cd(path))) => self.cd(&path, console::CD),
      Some(Ok(ConsoleCommand::Zoxide(words))) => self.zoxide(words),
      Some(Ok(ConsoleCommand::Shell { flags, command })) => self.shell(&flags, &command),
      Some(Ok(ConsoleCommand::Search(pattern))) => self.start_search(pattern),
      Some(Ok(ConsoleCommand::Create { name, dir })) => self.create(&name, dir),
      Some(Ok(ConsoleCommand::TaskLog(n))) => self.task_log(n),
      Some(Ok(ConsoleCommand::Mount { op, target })) => self.mount_command(op, &target),
      Some(Ok(ConsoleCommand::Echo(text))) if text.is_empty() => self.message = None,
      Some(Ok(ConsoleCommand::Echo(text))) => {
        self.set_info(crate::fs::entry::sanitize(&text));
      }
    }
  }

  /// Runs `lines` (from `--cmd`) once the current directory is listed, so they can use the
  /// selection. Without a pending listing they run now.
  pub fn run_on_start(&mut self, lines: Vec<String>) {
    self.startup_commands = lines;
    if !self.pending_dirs.contains(&self.cwd) {
      self.run_startup_commands();
    }
  }

  fn run_startup_commands(&mut self) {
    for line in std::mem::take(&mut self.startup_commands) {
      self.run_command_line(&line);
    }
  }

  /// Runs a custom command's lines in order, with `%a` standing for `args`. A line that
  /// fails right away (an error in the status line) stops the rest.
  fn run_user_command(&mut self, name: &str, args: &str, cmd: &UserCommand) {
    if self.command_depth >= MAX_COMMAND_DEPTH {
      self.set_error(format!("{name}: commands nested too deeply"));
      return;
    }
    self.command_depth += 1;
    for line in &cmd.run {
      if line.trim().is_empty() {
        continue;
      }
      // Only an error from this line stops the rest.
      self.message = None;
      self.run_command_line(&console::expand_args(line, args));
      if self
        .message
        .as_ref()
        .is_some_and(|m| m.level == MessageLevel::Error)
      {
        break;
      }
    }
    self.command_depth -= 1;
  }

  /// Runs the command lines a shell command wrote into `$TANSU_CMD`, in order.
  fn run_script_commands(&mut self, commands: Result<Vec<String>, String>) {
    match commands {
      Ok(lines) => {
        for line in lines {
          self.run_command_line(&line);
        }
      }
      Err(e) => self.set_error(e),
    }
  }

  /// What a binding to `line` does, for the help and which-key popups: the custom command's
  /// description when it has one, otherwise the line itself.
  pub fn line_description(&self, line: &str) -> String {
    let (name, _) = console::split_command(line);
    self
      .config
      .commands
      .get(name)
      .and_then(|c| c.description.clone())
      .unwrap_or_else(|| line.to_string())
  }

  /// `:shell [-flags] command`: expands the macros and runs the command in the current
  /// directory, the way the flags ask for.
  fn shell(&mut self, flags: &str, command: &str) {
    let flags = ShellFlags::parse(flags);
    let selected = self.selected().map(|e| e.path.clone());
    let selection: Vec<PathBuf> = self.selection().iter().map(|e| e.path.clone()).collect();
    let copied = self
      .buffer
      .as_ref()
      .map_or_else(Vec::new, |b| b.paths.clone());
    let next = self.next_tab().map(|tab| {
      (
        tab.cwd.clone(),
        tab.selected.clone(),
        self.tab_selection(tab),
      )
    });
    let ctx = MacroContext {
      dir: &self.cwd,
      selected: selected.as_deref(),
      selection: &selection,
      copied: copied.as_slice(),
      next_tab: next.as_ref().map(|(dir, selected, selection)| TabMacros {
        dir,
        selected: selected.as_deref(),
        selection,
      }),
    };
    let script = match crate::shell::expand_macros(command, &ctx) {
      Ok(script) => flags.apply_sudo(script),
      Err(e) => {
        self.set_error(format!("{}: {e}", console::SHELL));
        return;
      }
    };
    let program = command
      .split_whitespace()
      .next()
      .unwrap_or_default()
      .to_string();
    if matches!(flags.mode, ShellMode::Detached | ShellMode::Terminal) {
      self.set_info(format!("running {program}"));
    }
    let env = self.shell_env(selected.as_deref(), &selection);
    if flags.mode == ShellMode::Task {
      let what = crate::fs::entry::sanitize(command.trim());
      let job = self.jobs.add(JobKind::Shell, what, None, self.current_tab);
      self.commands.push(Command::ShellTask {
        job,
        script,
        cwd: self.cwd.clone(),
        program,
        env,
      });
      return;
    }
    self.commands.push(Command::Shell {
      script,
      cwd: self.cwd.clone(),
      mode: flags.mode,
      program,
      env,
    });
  }

  /// What a shell command learns about tansu from its environment, besides `TANSU_CMD` and
  /// `TANSU_LEVEL`, which are added when it is run.
  fn shell_env(&self, selected: Option<&Path>, selection: &[PathBuf]) -> Vec<(OsString, OsString)> {
    let mut joined = OsString::new();
    for (i, path) in selection.iter().enumerate() {
      if i > 0 {
        joined.push("\n");
      }
      joined.push(path);
    }
    let mut env = vec![
      ("TANSU_DIR".into(), self.cwd.clone().into_os_string()),
      ("TANSU_SELECTION".into(), joined),
    ];
    if let Some(selected) = selected {
      env.push(("TANSU_SELECTED".into(), selected.as_os_str().to_os_string()));
    }
    if self.chooser {
      env.push(("TANSU_CHOOSER".into(), "1".into()));
    }
    env
  }

  /// Opens the command line as `command `, ready for its argument.
  fn prompt(&mut self, command: &str) {
    self.keymap.reset();
    self.console = Some(LineEditor::with_input(format!("{command} ")));
  }

  /// `:search`: remembers the pattern and jumps to the best match.
  fn start_search(&mut self, text: String) {
    let Some(pattern) = Pattern::parse(&text) else {
      return;
    };
    self.search = Some((text, pattern));
    self.jump_to_match(None);
  }

  /// Indices of the visible entries matching the search, best first. Equal scores (every
  /// wildcard match) keep listing order.
  fn search_matches(&self) -> Vec<usize> {
    let Some((_, pattern)) = &self.search else {
      return Vec::new();
    };
    let mut scored: Vec<(i64, usize)> = (0..self.visible.len())
      .filter_map(|i| Some((pattern.score(&self.visible_entry(i)?.name)?, i)))
      .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
  }

  /// Selects a match of the last search: the best one for `None`, otherwise the next
  /// (`Some(true)`) or previous one in match order from the selected entry, wrapping around.
  /// From an entry that does not match, `n` goes to the best match and `N` to the worst.
  fn jump_to_match(&mut self, forward: Option<bool>) {
    let Some((text, _)) = &self.search else {
      self.set_info(NO_SEARCH);
      return;
    };
    let text = text.clone();
    let matches = self.search_matches();
    if matches.is_empty() {
      self.set_error(format!("no match for `{text}`"));
      return;
    }
    let n = matches.len();
    let at = matches.iter().position(|&i| i == self.cursor.index);
    let k = match (forward, at) {
      (None, _) | (Some(true), None) => 0,
      (Some(true), Some(k)) => (k + 1) % n,
      (Some(false), Some(k)) => (k + n - 1) % n,
      (Some(false), None) => n - 1,
    };
    self.set_cursor(matches[k]);
    self.set_info(format!("match {}/{n} for `{text}`", k + 1));
  }

  /// `<Esc>`: ends the active search; entries are no longer dimmed and `n`/`N` have nothing
  /// to go to until the next search.
  fn clear_search(&mut self) {
    if self.search.take().is_some() {
      self.set_info("search cleared");
    }
  }

  /// Whether `entry` is drawn dim for not matching the active search.
  pub fn dimmed_by_search(&self, entry: &Entry) -> bool {
    match &self.search {
      Some((_, pattern)) => pattern.score(&entry.name).is_none(),
      _ => false,
    }
  }

  /// `ms`: marks every visible entry matching the last search, keeping existing marks.
  fn mark_matches(&mut self) {
    let Some((text, _)) = &self.search else {
      self.set_info(NO_SEARCH);
      return;
    };
    let text = text.clone();
    let paths: Vec<PathBuf> = self
      .search_matches()
      .into_iter()
      .filter_map(|i| self.visible_entry(i).map(|e| e.path.clone()))
      .collect();
    if paths.is_empty() {
      self.set_error(format!("no match for `{text}`"));
      return;
    }
    self.set_info(format!("marked {} matching `{text}`", items(paths.len())));
    self.marked.extend(paths);
  }

  /// `:cd`: no argument goes home, `-` to the previous directory, anything else is a path.
  fn cd(&mut self, arg: &str, command: &str) {
    let target = match arg {
      "" => self.home.clone(),
      "-" => self.previous_dir.clone(),
      _ => Some(crate::fs::path::resolve(
        arg,
        &self.cwd,
        self.home.as_deref(),
      )),
    };
    match target {
      Some(path) => self.go_to(path, command),
      None if arg == "-" => self.set_error(format!("{command}: no previous directory")),
      None => self.set_error(format!("{command}: home directory unknown")),
    }
  }

  /// `:z`, behaving like the shell function: no argument, `-` or an existing directory
  /// path work as in `:cd`; anything else is a zoxide query.
  fn zoxide(&mut self, words: Vec<String>) {
    if let [word] = words.as_slice() {
      let path = crate::fs::path::resolve(word, &self.cwd, self.home.as_deref());
      if word == "-" || path.is_dir() {
        let word = word.clone();
        self.cd(&word, console::Z);
        return;
      }
    }
    if words.is_empty() {
      self.cd("", console::Z);
      return;
    }
    self.commands.push(Command::Zoxide {
      keywords: words,
      exclude: self.cwd.clone(),
    });
  }

  /// Opens `path`: a directory is entered, a file is selected in its directory.
  fn go_to(&mut self, path: PathBuf, command: &str) {
    match std::fs::metadata(&path) {
      Ok(m) if m.is_dir() => self.enter_dir(path, None),
      Ok(_) => {
        let name = path
          .file_name()
          .map(|n| crate::fs::entry::sanitize(&n.to_string_lossy()));
        if let Some(parent) = path.parent() {
          self.enter_dir(parent.to_path_buf(), name);
        }
      }
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
        self.set_error(format!("{command}: {}: no such directory", path.display()));
      }
      Err(e) => self.set_error(format!("{command}: {}: {e}", path.display())),
    }
  }

  // ---- volumes ----

  /// Asks for the volumes to be scanned. While a scan runs, another one follows it instead,
  /// so a burst of changes costs at most two.
  pub fn scan_mounts(&mut self) {
    if self.mounts_scanning {
      self.mounts_stale = true;
      return;
    }
    self.mounts_scanning = true;
    self.commands.push(Command::ScanMounts {
      home: self.home.clone(),
    });
  }

  pub fn on_mounts(&mut self, mounts: Mounts) {
    // Volumes unmounted by other programs or pulled out: tabs inside them move out. Not
    // automount points, which the system unmounts when idle, even while they are browsed.
    let gone: Vec<PathBuf> = self
      .mounts
      .volumes
      .iter()
      .filter(|v| v.mounted && v.backend != Backend::Automount)
      .filter_map(|v| v.mount_point.clone())
      .filter(|mp| {
        !mounts
          .volumes
          .iter()
          .any(|v| v.mounted && v.mount_point.as_ref() == Some(mp))
      })
      .collect();
    let before = self.selected_device().cloned();
    self.mounts = mounts;
    for mount_point in gone {
      self.leave_mount(&mount_point);
    }
    self.keep_device_cursor(before);
    self.measure_volumes();
    self.mounts_scanning = false;
    if std::mem::take(&mut self.mounts_stale) {
      self.scan_mounts();
    }
  }

  /// `:mount`, `:unmount` and `:eject`. `target` is a device, a mount point, a volume's name
  /// or a URI; empty means the volume of the current directory (not for `:mount`).
  fn mount_command(&mut self, op: MountOp, target: &str) {
    let command = op.name();
    if target.contains("://") {
      let known = self
        .mounts
        .volumes
        .iter()
        .find(|v| matches!(&v.backend, Backend::Gvfs { uri: Some(u) } if crate::fs::mounts::same_uri(u, target)))
        .cloned();
      match (known, op) {
        (Some(volume), _) => self.start_mount(op, volume),
        // gio asks for passwords on the terminal, so it gets it.
        (None, MountOp::Mount) => self.commands.push(Command::Spawn {
          argv: vec!["gio".to_string(), "mount".to_string()],
          path: PathBuf::from(target),
          foreground: true,
        }),
        (None, _) => {
          let mut volume = crate::fs::mounts::uri_volume(target);
          volume.mounted = true;
          self.start_mount(op, volume);
        }
      }
      return;
    }
    let volume = if target.is_empty()
      && let Some(device) = self.selected_device()
    {
      Some(device.clone())
    } else if target.is_empty() {
      if op == MountOp::Mount {
        self.set_error("mount: name a device, mount point, volume or URI");
        return;
      }
      self
        .mounts
        .volume_of(&self.cwd)
        .filter(|v| !v.system && v.mount_point.as_deref() != Some(Path::new("/")))
        .cloned()
    } else {
      self.find_volume(target)
    };
    match volume {
      Some(volume) => self.start_mount(op, volume),
      None if target.is_empty() => {
        self.set_error(format!(
          "{command}: the current directory is on no volume to {command}"
        ));
      }
      None => self.set_error(format!(
        "{command}: no volume `{}`",
        crate::fs::entry::sanitize(target)
      )),
    }
  }

  /// The volume `target` names: by device, by mount point (resolved like `:cd`), or by name
  /// ignoring case.
  fn find_volume(&self, target: &str) -> Option<Volume> {
    let path = crate::fs::path::resolve(target, &self.cwd, self.home.as_deref());
    let volumes = &self.mounts.volumes;
    volumes
      .iter()
      .find(|v| matches!(&v.backend, Backend::Block { device, .. } if *device == path))
      .or_else(|| {
        volumes
          .iter()
          .find(|v| v.mount_point.as_ref() == Some(&path))
      })
      .or_else(|| {
        volumes
          .iter()
          .find(|v| v.name.to_lowercase() == target.to_lowercase())
      })
      .cloned()
  }

  /// Mounts, unmounts or ejects `volume` in the background. Mounting one that is mounted
  /// already enters it.
  fn start_mount(&mut self, op: MountOp, volume: Volume) {
    if op == MountOp::Mount
      && volume.mounted
      && let Some(at) = volume.mount_point
    {
      self.go_to(at, op.name());
      return;
    }
    if let Err(e) = crate::fs::mounts::plan(&volume, op) {
      self.set_error(e);
      return;
    }
    self.set_info(format!(
      "{} {}…",
      op.verb(),
      crate::fs::entry::sanitize(&volume.name)
    ));
    self.commands.push(Command::MountOp {
      op,
      volume,
      enter: op == MountOp::Mount,
      home: self.home.clone(),
    });
  }

  pub fn on_mount_done(
    &mut self,
    op: MountOp,
    volume: &Volume,
    enter: bool,
    result: Result<Option<PathBuf>, String>,
    mounts: Mounts,
  ) {
    let before = self.selected_device().cloned();
    self.mounts = mounts;
    self.keep_device_cursor(before);
    self.measure_volumes();
    let name = crate::fs::entry::sanitize(&volume.name);
    let at = match result {
      Err(e) => {
        self.set_error(e);
        return;
      }
      Ok(at) => at,
    };
    if op == MountOp::Mount {
      match at {
        Some(at) => {
          self.set_info(format!("Mounted {name} at {}", at.display()));
          if enter {
            self.go_to(at, op.name());
          }
        }
        None => self.set_info(format!("Mounted {name}")),
      }
      return;
    }
    self.set_info(format!("{} {name}", op.past()));
    if let Some(mount_point) = &volume.mount_point {
      self.leave_mount(mount_point);
    }
  }

  /// Moves the tabs inside `mount_point`, which is gone, to the directory holding it.
  fn leave_mount(&mut self, mount_point: &Path) {
    let parent = mount_point
      .parent()
      .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
    for tab in self.tabs.values_mut() {
      if tab.cwd.starts_with(mount_point) {
        tab.cwd = parent.clone();
        tab.selected = Some(mount_point.to_path_buf());
      }
    }
    if self.cwd.starts_with(mount_point) {
      let name = mount_point
        .file_name()
        .map(|n| crate::fs::entry::sanitize(&n.to_string_lossy()));
      self.enter_dir(parent, name);
    }
  }

  // ---- the device list ----
  //
  // Devices are the level above `/` and above the root of every other volume: there the
  // parent column lists them, and `h` makes the list the current column. The current
  // directory stays where it was underneath, so nothing outside the list sees a fake path;
  // what acts on the selection is refused while the list is shown.

  /// The volumes the device list shows: all but the system's (`/boot`, `/nix`...), the root
  /// first, then by kind.
  pub fn device_volumes(&self) -> Vec<&Volume> {
    self.mounts.volumes.iter().filter(|v| !v.system).collect()
  }

  /// The device list's rows: a heading before each group of kinds, then its volumes.
  pub fn device_rows(&self) -> Vec<DeviceRow<'_>> {
    let mut rows = Vec::new();
    let mut group = None;
    for volume in self.device_volumes() {
      let g = device_group(volume.kind);
      if group != Some(g) {
        group = Some(g);
        rows.push(DeviceRow::Group(g));
      }
      rows.push(DeviceRow::Volume(volume));
    }
    rows
  }

  /// When the current directory is the root of a volume in the device list (`/` included),
  /// that volume's index in [`App::device_volumes`]. The parent column then lists devices.
  pub fn volume_root(&self) -> Option<usize> {
    self
      .device_volumes()
      .iter()
      .position(|v| v.mounted && v.mount_point.as_ref() == Some(&self.cwd))
  }

  /// The volume under the device list's cursor, while the list is shown.
  pub fn selected_device(&self) -> Option<&Volume> {
    let index = self.devices.as_ref()?.index;
    self.device_volumes().get(index).copied()
  }

  /// Whether `path` is on an MTP device: a phone, tablet, camera or player (MTP, PTP, AFC,
  /// all of the [`crate::fs::mounts::VolumeKind::Phone`] kind). The device answers one
  /// request at a time, each
  /// a USB round trip, so work that is cheap on a disk (item counts, git markers, previews)
  /// is skipped there.
  pub fn on_mtp_device(&self, path: &Path) -> bool {
    self
      .mounts
      .volume_of(path)
      .is_some_and(|v| v.kind == crate::fs::mounts::VolumeKind::Phone)
  }

  /// Free and total bytes of the volume mounted at `mount_point`, once measured.
  pub fn volume_space(&self, mount_point: &Path) -> Option<(u64, u64)> {
    self.volume_space.get(mount_point).copied()
  }

  /// Shows the device list with the cursor on the `index`-th volume.
  fn open_devices(&mut self, index: usize) {
    self.keymap.reset();
    self.devices = Some(DevicesView { index });
    self.measure_volumes();
    self.device_moved();
  }

  /// Leaves the device list for the current directory.
  fn close_devices(&mut self) {
    self.devices = None;
    self.refresh_preview();
  }

  fn move_device(&mut self, delta: isize) {
    let len = self.device_volumes().len();
    if let Some(view) = &mut self.devices
      && len > 0
    {
      view.index = view.index.saturating_add_signed(delta).min(len - 1);
    }
    self.device_moved();
  }

  /// Lists the root of the volume under the cursor for the preview column. A volume that is
  /// not mounted is never touched: listing an automount point would mount it.
  fn device_moved(&mut self) {
    let Some(volume) = self.selected_device() else {
      return;
    };
    if volume.mounted
      && let Some(mount_point) = volume.mount_point.clone()
    {
      self.request_dir(&mount_point, false);
    }
    // The right column previews the root's selected directory, but not on MTP devices,
    // where each listing is a USB round trip per file.
    if let Some(entry) = self.device_root_entry().filter(|e| e.is_dir())
      && !self.on_mtp_device(&entry.path)
    {
      let path = entry.path.clone();
      self.request_dir(&path, false);
    }
  }

  /// The entry selected in the root of the volume under the device list's cursor, as the
  /// middle column shows it, once that root is listed.
  pub fn device_root_entry(&self) -> Option<&Entry> {
    let volume = self.selected_device().filter(|v| v.mounted)?;
    let listing = self.listing(volume.mount_point.as_deref()?)?;
    let (entries, selected) = self.preview_entries(listing);
    entries.get(selected).copied()
  }

  /// `l` on a device: enters it, mounting it first when needed.
  fn open_device(&mut self) {
    let Some(volume) = self.selected_device().cloned() else {
      return;
    };
    match (&volume.mount_point, volume.mounted, &volume.backend) {
      (Some(mount_point), true, _) | (Some(mount_point), false, Backend::Automount) => {
        self.enter_dir(mount_point.clone(), None);
      }
      _ => self.start_mount(MountOp::Mount, volume),
    }
  }

  /// Asks for the free space of the mounted volumes not being measured already, each on a
  /// thread of its own, so a dead network share holds up only itself.
  fn measure_volumes(&mut self) {
    let paths: Vec<PathBuf> = self
      .device_volumes()
      .into_iter()
      .filter(|v| v.mounted)
      .filter_map(|v| v.mount_point.clone())
      .filter(|p| !self.space_pending.contains(p))
      .collect();
    if paths.is_empty() {
      return;
    }
    self.space_pending.extend(paths.iter().cloned());
    self.commands.push(Command::VolumeSpace(paths));
  }

  pub fn on_volume_space(&mut self, mount_point: PathBuf, space: Option<(u64, u64)>) {
    self.space_pending.remove(&mount_point);
    match space {
      Some(space) => {
        self.volume_space.insert(mount_point, space);
      }
      None => {
        self.volume_space.remove(&mount_point);
      }
    }
  }

  /// Handles `action` while the device list is shown. Returns whether the usual handling
  /// should follow: for actions that do not touch the selection (tabs, help, quitting...).
  fn device_action(&mut self, action: Action) -> bool {
    let page = self.rows.max(1) as isize;
    match action {
      Action::MoveUp => self.move_device(-1),
      Action::MoveDown => self.move_device(1),
      Action::HalfPageUp => self.move_device(-(page / 2).max(1)),
      Action::HalfPageDown => self.move_device((page / 2).max(1)),
      Action::PageUp => self.move_device(-page),
      Action::PageDown => self.move_device(page),
      Action::MoveTop => self.move_device(isize::MIN / 2),
      Action::MoveBottom => self.move_device(isize::MAX / 2),
      Action::Open => self.open_device(),
      // Nothing is above the devices.
      Action::GoParent => {}
      Action::ClearSearch => self.close_devices(),
      Action::Reload => {
        self.scan_mounts();
        self.space_pending.clear();
        self.measure_volumes();
      }
      Action::GoHome
      | Action::PromptCd
      | Action::PromptZ
      | Action::ToggleHidden
      | Action::Sort(_)
      | Action::Tasks
      | Action::ToggleHelp
      | Action::CommandLine
      | Action::TabNew
      | Action::TabClose
      | Action::TabNext
      | Action::TabPrev
      | Action::TabRestore
      | Action::TabOpen(_)
      | Action::Quit
      | Action::QuitAll => return true,
      other => self.set_error(format!("{}: not in the device list", other.name())),
    }
    false
  }

  /// A click on `row` of the middle column while the device list is shown, which lists the
  /// selected volume's root: enters the volume there, as a click in a preview does.
  fn click_device_root(&mut self, row: usize, open: bool) {
    let Some(mount_point) = self
      .selected_device()
      .filter(|v| v.mounted)
      .and_then(|v| v.mount_point.clone())
    else {
      return;
    };
    let Some(listing) = self.listing(&mount_point).cloned() else {
      return;
    };
    let (entries, selected) = self.preview_entries(&listing);
    if let Some(entry) = passive_hit(&entries, selected, self.rows, row) {
      let entry = entry.clone();
      self.click_passive(&mount_point, &entry, open);
    }
  }

  /// A click on `row` of the device list, always drawn in the left column; `open` for a right
  /// click, which enters the volume.
  fn click_device(&mut self, row: usize, open: bool) {
    let rows = self.device_rows();
    let selected = match &self.devices {
      Some(view) => Some(view.index),
      None => self.volume_root(),
    };
    let selected_row = device_row_of(&rows, selected.unwrap_or(0));
    let offset = passive_offset(selected_row, rows.len(), self.rows);
    let Some(DeviceRow::Volume(volume)) = rows.get(offset + row) else {
      return;
    };
    let volume = (*volume).clone();
    let Some(index) = self.device_volumes().iter().position(|v| v.same(&volume)) else {
      return;
    };
    if self.devices.is_none() {
      self.open_devices(index);
    } else if let Some(view) = &mut self.devices {
      view.index = index;
      self.device_moved();
    }
    if open {
      self.open_device();
    }
  }

  /// Keeps the device list's cursor on the same volume when the list changes, or near where
  /// it was when that volume is gone.
  fn keep_device_cursor(&mut self, before: Option<Volume>) {
    let len = self.device_volumes().len();
    let found = before.and_then(|b| self.device_volumes().iter().position(|v| v.same(&b)));
    if let Some(view) = &mut self.devices {
      view.index = found.unwrap_or(view.index).min(len.saturating_sub(1));
    }
    if self.devices.is_some() {
      self.device_moved();
    }
  }

  /// `<Up>`/`<C-p>` and `<Down>`/`<C-n>` in the command line: steps through the lines run
  /// before that start with what was typed. Returns whether the key was one of those.
  fn step_history(&mut self, key: Key) -> bool {
    let ctrl = key.mods == KeyModifiers::CONTROL;
    let older = match key.code {
      KeyCode::Up if key.mods.is_empty() => true,
      KeyCode::Char('p') if ctrl => true,
      KeyCode::Down if key.mods.is_empty() => false,
      KeyCode::Char('n') if ctrl => false,
      _ => return false,
    };
    let Some(editor) = &mut self.console else {
      return false;
    };
    let current = editor.input().to_string();
    let line = if older {
      self.history.older(&current)
    } else {
      self.history.newer(&current)
    };
    if let Some(line) = line {
      editor.set_input(line);
      self.completion = None;
    }
    true
  }

  /// Tab (`forward`) or Shift-Tab in the command line. When several candidates match,
  /// pressing it again cycles through them, like ranger.
  fn complete_command_line(&mut self, forward: bool) {
    let Some(input) = self.console.as_ref().map(|e| e.input().to_string()) else {
      return;
    };
    let cycling = self
      .completion
      .as_ref()
      .is_some_and(|(lines, i)| lines.len() > 1 && lines[*i] == input);
    if !cycling {
      let programs = || {
        self
          .programs
          .get_or_init(crate::opener::path_programs)
          .as_slice()
      };
      let subdirs = |typed: &str| {
        let dir = crate::fs::path::resolve(typed, &self.cwd, self.home.as_deref());
        crate::fs::path::subdirectories(&dir)
      };
      let files = || {
        (0..self.visible.len())
          .filter_map(|i| self.visible_entry(i))
          .map(|e| e.name.clone())
          .collect()
      };
      let user_commands: Vec<&str> = self.config.commands.keys().map(String::as_str).collect();
      let src = CompletionSource {
        selected: self.selected().map(|e| e.name.as_str()),
        programs: &programs,
        subdirs: &subdirs,
        files: &files,
        user_commands: &user_commands,
        task_logs: self.jobs.finished_logs.len(),
      };
      let lines = console::completions(&input, &src);
      if lines.is_empty() {
        self.completion = None;
        return;
      }
      // Shift-Tab starts from the last candidate, so the first step lands on it.
      let start = if forward { lines.len() - 1 } else { 0 };
      self.completion = Some((lines, start));
    }
    let Some((lines, i)) = &mut self.completion else {
      return;
    };
    let len = lines.len();
    *i = if forward {
      (*i + 1) % len
    } else {
      (*i + len - 1) % len
    };
    let line = lines[*i].clone();
    if let Some(editor) = &mut self.console {
      editor.set_input(line);
    }
  }

  /// Opens the command line as `rename <selected name>`, ready for editing.
  fn prompt_rename(&mut self) {
    let Some(name) = self.selected().map(|e| e.name.clone()) else {
      self.set_error("nothing selected");
      return;
    };
    self.keymap.reset();
    self.console = Some(LineEditor::with_input(format!(
      "{} {name}",
      console::RENAME
    )));
  }

  /// Renames the selected entry within the current directory.
  fn rename_selected(&mut self, new_name: &str) {
    let Some(entry) = self.selected().cloned() else {
      self.set_error("nothing selected");
      return;
    };
    if new_name == "." || new_name == ".." || new_name.contains(['/', '\0']) {
      self.set_error(format!("rename: invalid name `{new_name}`"));
      return;
    }
    if new_name == entry.name {
      return;
    }
    let Some(dir) = entry.path.parent() else {
      return;
    };
    let to = dir.join(new_name);
    self.commands.push(Command::Rename {
      from: entry.path,
      to,
    });
  }

  fn on_renamed(&mut self, from: PathBuf, to: PathBuf, result: Result<(), String>) {
    if let Err(e) = result {
      self.set_error(e);
      return;
    }
    let (Some(dir), Some(name)) = (to.parent(), to.file_name()) else {
      return;
    };
    let dir = dir.to_path_buf();
    let name = crate::fs::entry::sanitize(&name.to_string_lossy());
    // Listings under a renamed directory are stale.
    self.dirs.retain(|p, _| !p.starts_with(&from));
    self.counts.retain(|p, _| !p.starts_with(&from));
    self.preview_cache.remove(&from);
    self.set_info(format!("renamed to {name}"));
    self.remembered.insert(dir.clone(), name.clone());
    self.select_after_load = Some((dir.clone(), name));
    self.request_dir(&dir, true);
  }

  /// Runs `argv` on the selected entry. Directories are passed as they are, not entered.
  fn open_with(&mut self, argv: Vec<String>, detach: bool) {
    let Some(entry) = self.selected().cloned() else {
      self.set_error("nothing selected");
      return;
    };
    if detach {
      self.set_info(format!("opening {} with {}", entry.name, argv[0]));
    }
    self.commands.push(Command::Spawn {
      argv,
      path: entry.path,
      foreground: !detach,
    });
  }

  /// `<Space>`: toggles the mark on the selected entry and moves down, like ranger.
  fn toggle_mark(&mut self) {
    let Some(path) = self.selected().map(|e| e.path.clone()) else {
      return;
    };
    if !self.marked.remove(&path) {
      self.marked.insert(path);
    }
    self.move_cursor(1);
  }

  /// `v`: toggles the mark on every visible entry, like ranger's `mark_files all=True
  /// toggle=True`. Starting with no marks, it marks everything; pressed again, it unmarks.
  fn invert_marks(&mut self) {
    let paths: Vec<PathBuf> = (0..self.visible.len())
      .filter_map(|i| self.visible_entry(i))
      .map(|e| e.path.clone())
      .collect();
    for path in paths {
      if !self.marked.remove(&path) {
        self.marked.insert(path);
      }
    }
  }

  /// `yy` / `dd`: puts the marked entries (or the selected one) into the buffer, replacing
  /// what was there.
  fn fill_buffer(&mut self, mode: PasteMode) {
    let (paths, what) = match self.selection().as_slice() {
      [] => {
        self.set_error("nothing selected");
        return;
      }
      [one] => (vec![one.path.clone()], one.name.clone()),
      many => (
        many.iter().map(|e| e.path.clone()).collect(),
        items(many.len()),
      ),
    };
    self.buffer = Some(FileBuffer { paths, mode });
    let verb = match mode {
      PasteMode::Copy => "copied",
      PasteMode::Move => "cut",
    };
    self.set_info(format!("{verb} {what}"));
  }

  /// `pp` / `po`: pastes the buffer into the current directory.
  fn paste(&mut self, overwrite: bool) {
    let Some(buffer) = self.buffer.clone() else {
      self.set_error("nothing to paste");
      return;
    };
    let verb = match buffer.mode {
      PasteMode::Copy => "copying",
      PasteMode::Move => "moving",
    };
    self.set_info(format!("{verb} {}", items(buffer.paths.len())));
    let what = match buffer.paths.as_slice() {
      [one] => display_name(one),
      many => items(many.len()),
    };
    let job = self.jobs.add(
      JobKind::from_paste(buffer.mode),
      what,
      Some(self.cwd.clone()),
      self.current_tab,
    );
    let request = PasteRequest {
      sources: buffer.paths,
      dest: self.cwd.clone(),
      mode: buffer.mode,
    };
    if let Some(j) = self.jobs.get_mut(job) {
      j.request = Some(request.clone());
    }
    let on_conflict = if overwrite {
      OnConflict::Overwrite
    } else {
      OnConflict::Ask
    };
    self.push_paste(job, request, on_conflict);
  }

  fn push_paste(&mut self, job: JobId, request: PasteRequest, on_conflict: OnConflict) {
    self.commands.push(Command::Paste {
      job,
      sources: request.sources,
      dest: request.dest,
      mode: request.mode,
      on_conflict,
    });
  }

  /// A paste found names taken: its conflicts are asked about one by one in the task popup.
  fn on_conflicts(&mut self, job: JobId, conflicts: Vec<Conflict>) {
    let Some(j) = self.jobs.get_mut(job) else {
      return;
    };
    j.started = None;
    j.prompt = Some(ConflictPrompt {
      conflicts,
      answers: Vec::new(),
      apply_all: false,
    });
    self.jobs.hidden = false;
    self.keymap.reset();
  }

  /// Answers the conflict on screen. Once every conflict of the paste is answered, the paste
  /// is queued again with the answers.
  fn answer_conflict(&mut self, job: JobId, resolution: Resolution) {
    let Some(j) = self.jobs.get_mut(job) else {
      return;
    };
    let Some(prompt) = &mut j.prompt else {
      return;
    };
    if !prompt.answer(resolution) {
      return;
    }
    let answers = std::mem::take(&mut prompt.answers);
    j.prompt = None;
    j.created = Instant::now();
    if let Some(request) = j.request.clone() {
      self.push_paste(job, request, OnConflict::Answered(answers));
    }
  }

  fn on_job_progress(&mut self, job: JobId, progress: Progress) {
    if let Some(j) = self.jobs.get_mut(job) {
      j.update(progress, Instant::now());
    }
  }

  /// A shell task (`:shell -b`) exited: its log is kept for `:tasklog`, the directory is
  /// listed again and the command lines it wrote are run.
  pub fn on_shell_task_done(
    &mut self,
    job: JobId,
    result: Result<ExitStatus, String>,
    commands: Result<Vec<String>, String>,
  ) {
    let Some(finished) = self.jobs.remove(job) else {
      return;
    };
    let what = finished.what.clone();
    let last = &finished.progress.current;
    let ok = matches!(&result, Ok(status) if status.success());
    if finished.cancelled {
      self.set_info(format!("cancelled `{what}`"));
    } else {
      let failure = match &result {
        Ok(status) if status.success() => None,
        Ok(status) => Some(match status.code() {
          Some(code) => format!("exited with status {code}"),
          None => format!("was terminated ({status})"),
        }),
        Err(e) => Some(e.clone()),
      };
      match failure {
        None => self.set_info(format!("finished `{what}`")),
        Some(why) if last.is_empty() => self.set_error(format!("`{what}` {why}")),
        Some(why) => self.set_error(format!("`{what}` {why}: {last}")),
      }
    }
    if let Some(log) = finished.log.clone() {
      for old in self.jobs.keep_log(FinishedLog { what, log, ok }) {
        self.commands.push(Command::RemoveLog(old));
      }
    }
    self.job_finished(Some(finished));
    let cwd = self.cwd.clone();
    self.request_dir(&cwd, true);
    self.run_script_commands(commands);
  }

  /// Opens a shell task's log in `less`, following new output while `follow`.
  fn view_log(&mut self, log: PathBuf, follow: bool) {
    let mut argv = vec!["less".to_string()];
    if follow {
      argv.push("+F".to_string());
    }
    self.commands.push(Command::Spawn {
      argv,
      path: log,
      foreground: true,
    });
  }

  /// `:tasklog [n]`: the log of the `n`-th most recently finished shell task.
  fn task_log(&mut self, n: usize) {
    let logs = &self.jobs.finished_logs;
    if logs.is_empty() {
      self.set_error("tasklog: no finished task logs");
      return;
    }
    match logs.len().checked_sub(n).and_then(|i| logs.get(i)) {
      Some(entry) => {
        let log = entry.log.clone();
        self.view_log(log, false);
      }
      None => self.set_error(format!(
        "tasklog: only {} logs kept",
        self.jobs.finished_logs.len()
      )),
    }
  }

  /// Whether the task popup is up, and takes the keys.
  pub fn tasks_visible(&self) -> bool {
    self.console.is_none()
      && !self.show_help
      && self.confirm.is_none()
      && !self.jobs.list.is_empty()
      && self.jobs.popup_wanted()
  }

  /// `w`: brings the task popup back.
  fn show_tasks(&mut self) {
    if self.jobs.list.is_empty() {
      self.set_info("no tasks");
      return;
    }
    self.jobs.hidden = false;
    self.jobs.forced = true;
  }

  /// Keys while the task popup is up. It is modal: other keys do nothing.
  /// Scrolls the help overlay for `key`, or returns false when it is not a scrolling key.
  fn scroll_help_key(&mut self, key: Key) -> bool {
    let page = crate::ui::help::page_rows(self, self.screen_height()).max(1) as isize;
    let ctrl = key.mods == KeyModifiers::CONTROL;
    let plain = key.mods.is_empty() || key.mods == KeyModifiers::SHIFT;
    let delta = match key.code {
      KeyCode::Char('j') | KeyCode::Down if plain => 1,
      KeyCode::Char('k') | KeyCode::Up if plain => -1,
      KeyCode::Char('d') if ctrl => page / 2,
      KeyCode::Char('u') if ctrl => -page / 2,
      KeyCode::Char('f') if ctrl => page,
      KeyCode::Char('b') if ctrl => -page,
      KeyCode::PageDown if plain => page,
      KeyCode::PageUp if plain => -page,
      KeyCode::Char('g') | KeyCode::Home if plain => isize::MIN,
      KeyCode::Char('G') | KeyCode::End if plain => isize::MAX,
      _ => return false,
    };
    self.scroll_help(delta);
    true
  }

  /// Moves the help overlay `delta` bindings, within what it can scroll.
  fn scroll_help(&mut self, delta: isize) {
    let max = crate::ui::help::max_scroll(self, self.screen_height());
    self.help_scroll = self.help_scroll.saturating_add_signed(delta).min(max);
  }

  /// Terminal height, as last given to [`App::set_size`].
  fn screen_height(&self) -> u16 {
    (self.rows as u16).saturating_add(crate::ui::layout::CHROME_ROWS)
  }

  fn tasks_key(&mut self, key: Key) {
    if key
      .mods
      .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
      return;
    }
    if let Some(job) = self.jobs.prompting() {
      // Copied into its own directory, it can only be skipped or renamed.
      let itself = job
        .prompt
        .as_ref()
        .and_then(|p| p.current())
        .is_some_and(|c| c.itself);
      let job = job.id;
      match key.code {
        KeyCode::Char('o') if !itself => self.answer_conflict(job, Resolution::Overwrite),
        KeyCode::Char('s') => self.answer_conflict(job, Resolution::Skip),
        KeyCode::Char('n') if !itself => self.answer_conflict(job, Resolution::KeepNewer),
        KeyCode::Char('r') => self.answer_conflict(job, Resolution::Rename),
        KeyCode::Char('a') => {
          if let Some(prompt) = self.jobs.get_mut(job).and_then(|j| j.prompt.as_mut()) {
            prompt.apply_all = !prompt.apply_all;
          }
        }
        KeyCode::Char('X') => {
          // It is not on the worker while it waits: dropping it is all there is to do.
          if let Some(j) = self.jobs.remove(job) {
            self.set_info(format!(
              "cancelled {} of {}",
              j.kind.name().to_lowercase(),
              j.what
            ));
          }
        }
        KeyCode::Esc => self.hide_tasks(),
        _ => {}
      }
      return;
    }
    let last = self.jobs.list.len().saturating_sub(1);
    match key.code {
      KeyCode::Esc | KeyCode::Char('b') => self.hide_tasks(),
      KeyCode::Char('j') | KeyCode::Down => {
        self.jobs.selected = (self.jobs.selected + 1).min(last);
      }
      KeyCode::Char('k') | KeyCode::Up => {
        self.jobs.selected = self.jobs.selected.saturating_sub(1);
      }
      KeyCode::Char('p') => {
        if let Some(j) = self.jobs.list.get_mut(self.jobs.selected)
          && !j.cancelled
        {
          let paused = !j.paused;
          j.set_paused(paused);
          let id = j.id;
          self.commands.push(Command::PauseJob(id, paused));
        }
      }
      KeyCode::Char('x') => {
        if let Some(j) = self.jobs.list.get_mut(self.jobs.selected)
          && !j.cancelled
        {
          j.cancelled = true;
          let id = j.id;
          self.commands.push(Command::CancelJob(id));
        }
      }
      KeyCode::Char('l') => {
        if let Some(log) = self.jobs.selected_job().and_then(|j| j.log.clone()) {
          self.view_log(log, true);
        }
      }
      _ => {}
    }
  }

  /// Sends the tasks to the background; the status bar shows them.
  fn hide_tasks(&mut self) {
    self.jobs.hidden = true;
    self.jobs.forced = false;
  }

  /// A toast for a task that ran long enough to be shown; quick ones only leave the status
  /// message.
  fn job_finished(&mut self, job: Option<crate::jobs::Job>) {
    let Some(job) = job else {
      return;
    };
    // Nothing to celebrate while damaged archives wait for an answer.
    if job.cancelled || job.created.elapsed() < crate::jobs::SHOW_AFTER || self.confirm.is_some() {
      return;
    }
    let what = match &job.dest {
      Some(dest) if job.kind != JobKind::Delete && job.kind != JobKind::Trash => {
        format!("{} → {}", job.what, self.short_path(dest))
      }
      _ => job.what.clone(),
    };
    let failed = self
      .message
      .as_ref()
      .filter(|m| m.level == MessageLevel::Error)
      .map(|m| m.text.clone());
    match failed {
      Some(reason) => {
        let title = format!("{} failed", job.kind.name());
        self.jobs.toast(false, title, what, reason);
      }
      None => {
        let took = job
          .started
          .map(|t| crate::jobs::format_duration(t.elapsed()))
          .unwrap_or_default();
        let bytes = job.progress.bytes_done;
        let detail = if bytes > 0 {
          let size = crate::fs::meta::human_size(bytes, self.config.binary_size_prefix);
          format!("{size} in {took}")
        } else {
          format!("in {took}")
        };
        self
          .jobs
          .toast(true, job.kind.past().to_string(), what, detail);
      }
    }
  }

  /// `path` with the home directory as `~`, safe to draw.
  pub fn short_path(&self, path: &Path) -> String {
    let shown = match self.home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
      Some(rel) if rel.as_os_str().is_empty() => "~".to_string(),
      Some(rel) => format!("~/{}", rel.display()),
      None => path.display().to_string(),
    };
    crate::fs::entry::sanitize(&shown)
  }

  /// `dD` / `dT`: asks to delete (or trash) the marked entries, or the selection. Nothing
  /// happens until the answer; every way of deleting goes through here.
  fn ask_delete(&mut self, trash: bool) {
    if trash && self.trash_dir.is_none() {
      self.set_error("trash: no trash directory (XDG_DATA_HOME or HOME is unset)");
      return;
    }
    let selection = self.selection();
    if selection.is_empty() {
      self.set_error("nothing selected");
      return;
    }
    let paths = selection.iter().map(|e| e.path.clone()).collect();
    // Symlinks to directories are removed themselves, so they are listed as plain entries.
    let names = selection
      .iter()
      .map(|e| match e.kind {
        crate::fs::EntryKind::Dir if !e.is_symlink() => format!("{}/", e.name),
        _ => e.name.clone(),
      })
      .collect();
    self.keymap.reset();
    self.confirm = Some(Confirm {
      action: ConfirmAction::Delete { trash, paths },
      names,
    });
  }

  /// Carries out what a question was answered `y` to.
  fn run_confirmed(&mut self, action: ConfirmAction) {
    match action {
      ConfirmAction::Delete { trash, paths } => self.run_delete(trash, paths),
      ConfirmAction::ExtractDamaged { archives, dest, .. } => {
        self.set_info(format!("extracting the rest of {}", items(archives.len())));
        self.push_extract(archives, dest, true);
      }
      ConfirmAction::BulkRename { dir, renames } => {
        self.commands.push(Command::BulkRename { dir, renames });
      }
    }
  }

  /// `:bulk_rename`: opens the names of the marked entries (or the selected one) in
  /// `$EDITOR`, one per line.
  fn bulk_rename(&mut self) {
    let paths: Vec<PathBuf> = self.selection().iter().map(|e| e.path.clone()).collect();
    if paths.is_empty() {
      self.set_error("nothing selected");
      return;
    }
    let mut names = Vec::with_capacity(paths.len());
    for path in &paths {
      // The editor sees lines of text: other names cannot be written back unchanged.
      match path.file_name().and_then(|n| n.to_str()) {
        Some(name) if !name.contains('\n') => names.push(name.to_string()),
        _ => {
          self.set_error(format!(
            "bulk rename: cannot edit the name `{}`",
            display_name(path)
          ));
          return;
        }
      }
    }
    let dir = self.cwd.clone();
    self.commands.push(Command::BulkEdit { dir, names });
  }

  /// The names given to [`Command::BulkEdit`] (`old`) came back from the editor as `edited`:
  /// asks to rename the entries whose name changed.
  pub fn on_bulk_edited(&mut self, dir: PathBuf, old: Vec<String>, edited: Result<String, String>) {
    let renames = edited.and_then(|text| bulk::parse_edit(&old, &text));
    match renames {
      Err(e) => self.set_error(format!("bulk rename: {e}; nothing renamed")),
      Ok(renames) if renames.is_empty() => self.set_info("no names changed"),
      Ok(renames) => {
        let names = renames
          .iter()
          .map(|r| {
            let (from, to) = (&r.from, &r.to);
            crate::fs::entry::sanitize(&format!("{from} -> {to}"))
          })
          .collect();
        self.confirm = Some(Confirm {
          action: ConfirmAction::BulkRename { dir, renames },
          names,
        });
      }
    }
  }

  fn on_bulk_renamed(&mut self, dir: PathBuf, outcome: bulk::Outcome) {
    let selected = self.selected().map(|e| e.path.clone());
    for (from, to) in &outcome.renamed {
      // Listings under a renamed directory are stale.
      self.dirs.retain(|p, _| !p.starts_with(from));
      self.counts.retain(|p, _| !p.starts_with(from));
      self.preview_cache.remove(from);
      if self.marked.remove(from) {
        self.marked.insert(to.clone());
      }
      if selected.as_ref() == Some(from)
        && let Some(name) = to.file_name()
      {
        let name = crate::fs::entry::sanitize(&name.to_string_lossy());
        self.remembered.insert(dir.clone(), name.clone());
        self.select_after_load = Some((dir.clone(), name));
      }
    }
    let done = items(outcome.renamed.len());
    match outcome.errors.as_slice() {
      [] => self.set_info(format!("renamed {done}")),
      [first, rest @ ..] => {
        let more = if rest.is_empty() {
          String::new()
        } else {
          format!(" (+{} more)", rest.len())
        };
        let first = crate::fs::entry::sanitize(first);
        self.set_error(format!("renamed {done}, failed: {first}{more}"));
      }
    }
    if !outcome.renamed.is_empty() {
      self.vcs_force.insert(dir.clone());
      self.request_dir(&dir, true);
    }
  }

  /// Carries out a confirmed deletion.
  fn run_delete(&mut self, to_trash: bool, paths: Vec<PathBuf>) {
    let trash = if to_trash {
      match &self.trash_dir {
        Some(dir) => Some(dir.clone()),
        None => {
          self.set_error("trash: no trash directory (XDG_DATA_HOME or HOME is unset)");
          return;
        }
      }
    } else {
      None
    };
    let verb = if to_trash { "trashing" } else { "deleting" };
    self.set_info(format!("{verb} {}", items(paths.len())));
    let kind = if to_trash {
      JobKind::Trash
    } else {
      JobKind::Delete
    };
    let what = match paths.as_slice() {
      [one] => display_name(one),
      many => items(many.len()),
    };
    let job = self.jobs.add(kind, what, None, self.current_tab);
    self.commands.push(Command::Delete { job, paths, trash });
  }

  fn push_extract(&mut self, archives: Vec<PathBuf>, dest: PathBuf, skip_damaged: bool) {
    let what = match archives.as_slice() {
      [one] => display_name(one),
      many => items(many.len()),
    };
    let job = self
      .jobs
      .add(JobKind::Extract, what, Some(dest.clone()), self.current_tab);
    self.commands.push(Command::Extract {
      job,
      archives,
      dest,
      skip_damaged,
    });
  }

  /// `cancelled, copied 2 items`, for a task stopped before it finished.
  fn report_stopped(&mut self, past: &str, done: usize) {
    self.set_info(format!("cancelled, {past} {}", items(done)));
  }

  fn on_deleted(
    &mut self,
    trashed: bool,
    results: Vec<(PathBuf, Result<(), String>)>,
    stopped: bool,
  ) {
    let mut done = 0;
    let mut errors = Vec::new();
    let mut refresh = Vec::new();
    for (path, result) in results {
      if let Err(e) = result {
        errors.push(e);
        continue;
      }
      done += 1;
      let gone = |p: &PathBuf| p.starts_with(&path);
      self.dirs.retain(|p, _| !gone(p));
      self.counts.retain(|p, _| !gone(p));
      self.preview_cache.retain(|p, _| !gone(p));
      self.marked.retain(|p| !gone(p));
      if let Some(buffer) = &mut self.buffer {
        buffer.paths.retain(|p| !gone(p));
      }
      if let Some(parent) = path.parent() {
        refresh.push(parent.to_path_buf());
      }
    }
    if self.buffer.as_ref().is_some_and(|b| b.paths.is_empty()) {
      self.buffer = None;
    }
    let verb = if trashed { "trashed" } else { "deleted" };
    match errors.as_slice() {
      [] if stopped => self.report_stopped(verb, done),
      [] => self.set_info(format!("{verb} {}", items(done))),
      [first, rest @ ..] => {
        let more = if rest.is_empty() {
          String::new()
        } else {
          format!(" (+{} more)", rest.len())
        };
        self.set_error(format!("{verb} {}, failed: {first}{more}", items(done)));
      }
    }
    refresh.sort();
    refresh.dedup();
    for dir in refresh {
      if dir == self.cwd || self.dirs.contains_key(&dir) {
        self.vcs_force.insert(dir.clone());
        self.request_dir(&dir, true);
      }
    }
  }

  /// `:mkdir` / `:touch`: creates `name`, a path relative to the current directory where a
  /// leading `~` is the home directory, as in `:cd`.
  fn create(&mut self, name: &str, dir: bool) {
    let command = if dir { console::MKDIR } else { console::TOUCH };
    if name.split('/').all(|c| c.is_empty() || c == ".") {
      self.set_error(format!("{command}: invalid name `{name}`"));
      return;
    }
    // Never create a directory literally named `~`: removing it later is a classic way to
    // lose a home directory.
    if name.starts_with('~') && self.home.is_none() {
      self.set_error(format!("{command}: home directory unknown"));
      return;
    }
    let path = crate::fs::path::resolve(name, &self.cwd, self.home.as_deref());
    self.commands.push(Command::Create { path, dir });
  }

  fn on_created(&mut self, path: PathBuf, dir: bool, result: Result<(), String>) {
    if let Err(e) = result {
      self.set_error(e);
      return;
    }
    let kind = if dir { "directory" } else { "file" };
    self.set_info(format!("created {kind} {}", display_name(&path)));
    // Select what was created, or the directory leading to it, when it is in view.
    let cwd = self.cwd.clone();
    if let Some(first) = path
      .strip_prefix(&cwd)
      .ok()
      .and_then(|rel| rel.components().next())
    {
      let name = crate::fs::entry::sanitize(&first.as_os_str().to_string_lossy());
      self.remembered.insert(cwd.clone(), name.clone());
      self.select_after_load = Some((cwd.clone(), name));
    }
    self.vcs_force.insert(cwd.clone());
    self.request_dir(&cwd, true);
  }

  /// `x`: extracts the marked archives (or the selected one) into the current directory.
  /// Marked entries that are not archives are left alone.
  fn extract(&mut self) {
    let selection = self.selection();
    let selected = selection.len();
    let first = selection.first().map(|e| e.name.clone());
    let archives: Vec<(String, PathBuf)> = selection
      .into_iter()
      .filter(|e| {
        e.kind == crate::fs::EntryKind::File && crate::archive::Format::from_name(&e.name).is_some()
      })
      .map(|e| (e.name.clone(), e.path.clone()))
      .collect();
    let what = match (selected, archives.as_slice()) {
      (0, _) => {
        self.set_error("nothing selected");
        return;
      }
      (1, []) => {
        let name = first.unwrap_or_default();
        self.set_error(format!("extract: {name} is not an archive"));
        return;
      }
      (_, []) => {
        self.set_error("extract: no archives marked");
        return;
      }
      (_, [(name, _)]) => name.clone(),
      (_, many) => items(many.len()),
    };
    let skipped = selected - archives.len();
    let note = if skipped > 0 {
      format!(" (skipping {} that are not archives)", items(skipped))
    } else {
      String::new()
    };
    let archives = archives.into_iter().map(|(_, path)| path).collect();
    self.set_info(format!("extracting {what}{note}"));
    self.push_extract(archives, self.cwd.clone(), false);
  }

  /// Reports extractions. Archives with damaged members were not extracted; they lead to
  /// a question whether to extract the rest of them.
  fn on_extracted(
    &mut self,
    dest: PathBuf,
    results: Vec<(
      PathBuf,
      Result<crate::archive::Extracted, crate::archive::ExtractError>,
    )>,
    stopped: bool,
  ) {
    use crate::archive::ExtractError;
    let mut done = Vec::new();
    let mut skipped = 0;
    let mut errors = Vec::new();
    let mut damaged = Vec::new();
    for (archive, result) in results {
      match result {
        Ok(extracted) => {
          let target = extracted.path;
          let stale = |p: &PathBuf| p.starts_with(&target);
          self.dirs.retain(|p, _| !stale(p));
          self.counts.retain(|p, _| !stale(p));
          self.preview_cache.retain(|p, _| !stale(p));
          skipped += extracted.skipped.len();
          done.push((archive, target));
        }
        Err(ExtractError::Damaged { members, .. }) => damaged.push((archive, members)),
        Err(ExtractError::Failed(e)) => errors.push(e),
      }
    }
    let note = match skipped {
      0 => String::new(),
      1 => ", skipped 1 damaged file".to_string(),
      n => format!(", skipped {n} damaged files"),
    };
    match (errors.as_slice(), done.as_slice()) {
      ([first, rest @ ..], _) => {
        let more = if rest.is_empty() {
          String::new()
        } else {
          format!(" (+{} more)", rest.len())
        };
        self.set_error(format!("{first}{more}"));
      }
      ([], done) if stopped => self.report_stopped("extracted", done.len()),
      ([], []) => {}
      ([], [(archive, target)]) => {
        let mut to = display_name(target);
        if target.is_dir() {
          to.push('/');
        }
        let text = format!("extracted {} to {to}{note}", display_name(archive));
        if skipped > 0 {
          self.set_error(text);
        } else {
          self.set_info(text);
        }
      }
      ([], many) if skipped > 0 => {
        self.set_error(format!("extracted {}{note}", items(many.len())));
      }
      ([], many) => self.set_info(format!("extracted {}", items(many.len()))),
    }
    if !damaged.is_empty() {
      let several = damaged.len() > 1;
      let names = damaged
        .iter()
        .flat_map(|(archive, members)| {
          let prefix = if several {
            format!("{}: ", display_name(archive))
          } else {
            String::new()
          };
          members
            .iter()
            .map(move |m| format!("{prefix}{}", crate::fs::entry::sanitize(m)))
        })
        .collect::<Vec<_>>();
      self.keymap.reset();
      self.confirm = Some(Confirm {
        action: ConfirmAction::ExtractDamaged {
          archives: damaged.into_iter().map(|(a, _)| a).collect(),
          dest: dest.clone(),
          damaged: names.len(),
        },
        names,
      });
    }
    if let Some(name) = done.first().and_then(|(_, t)| t.file_name()) {
      let name = crate::fs::entry::sanitize(&name.to_string_lossy());
      self.remembered.insert(dest.clone(), name.clone());
      self.select_after_load = Some((dest.clone(), name));
    }
    if dest == self.cwd || self.dirs.contains_key(&dest) {
      self.vcs_force.insert(dest.clone());
      self.request_dir(&dest, true);
    }
  }

  fn on_pasted(
    &mut self,
    dest: PathBuf,
    mode: PasteMode,
    results: Vec<(PathBuf, Result<Option<PathBuf>, String>)>,
    stopped: bool,
  ) {
    let mut refresh = vec![dest.clone()];
    let mut pasted = Vec::new();
    let mut errors = Vec::new();
    let mut skipped = 0;
    for (src, result) in results {
      let target = match result {
        Ok(Some(target)) => target,
        Ok(None) => {
          skipped += 1;
          continue;
        }
        Err(e) => {
          errors.push(e);
          continue;
        }
      };
      // Listings under a moved source, or a directory merged into, are stale.
      let stale =
        |p: &PathBuf| p.starts_with(&target) || (mode == PasteMode::Move && p.starts_with(&src));
      self.dirs.retain(|p, _| !stale(p));
      self.counts.retain(|p, _| !stale(p));
      self.preview_cache.retain(|p, _| !stale(p));
      if mode == PasteMode::Move {
        if let Some(parent) = src.parent() {
          refresh.push(parent.to_path_buf());
        }
        // A moved entry can only be pasted once.
        if let Some(buffer) = &mut self.buffer
          && buffer.mode == PasteMode::Move
        {
          buffer.paths.retain(|p| *p != src);
        }
      }
      pasted.push(target);
    }
    if self.buffer.as_ref().is_some_and(|b| b.paths.is_empty()) {
      self.buffer = None;
    }

    if let Some(first) = errors.first() {
      let more = errors.len() - 1;
      let suffix = if more > 0 {
        format!(" (+{more} more)")
      } else {
        String::new()
      };
      self.set_error(format!("{first}{suffix}"));
    } else {
      let verb = match mode {
        PasteMode::Copy => "copied",
        PasteMode::Move => "moved",
      };
      let what = match pasted.as_slice() {
        [one] => one
          .file_name()
          .map(|n| crate::fs::entry::sanitize(&n.to_string_lossy()))
          .unwrap_or_default(),
        many => items(many.len()),
      };
      let note = match skipped {
        0 => String::new(),
        n => format!(", skipped {n}"),
      };
      if stopped {
        self.report_stopped(verb, pasted.len());
      } else if pasted.is_empty() {
        self.set_info(format!("skipped {}", items(skipped)));
      } else {
        self.set_info(format!("{verb} {what}{note}"));
      }
    }
    if let Some(name) = pasted.first().and_then(|t| t.file_name()) {
      let name = crate::fs::entry::sanitize(&name.to_string_lossy());
      self.remembered.insert(dest.clone(), name.clone());
      self.select_after_load = Some((dest.clone(), name));
    }
    refresh.dedup();
    for dir in refresh {
      if dir == self.cwd || self.dirs.contains_key(&dir) {
        self.vcs_force.insert(dir.clone());
        self.request_dir(&dir, true);
      }
    }
  }

  /// `yp`, `yd`, `yn`, `y.` and `yf`: puts paths, names or the files themselves on the
  /// system clipboard. All but `yd` act on the marked entries (or the selected one); several
  /// paths or names are put one per line.
  fn yank(&mut self, action: Action) {
    let paths: Vec<PathBuf> = if action == Action::YankDir {
      vec![self.cwd.clone()]
    } else {
      self.selection().iter().map(|e| e.path.clone()).collect()
    };
    if paths.is_empty() {
      self.set_error("nothing selected");
      return;
    }
    let name = |p: &Path| p.file_name().unwrap_or(p.as_os_str()).to_owned();
    let text = |p: &PathBuf| {
      let s = match action {
        Action::YankName => name(p),
        Action::YankNameWithoutExt => p.file_stem().map_or_else(|| name(p), ToOwned::to_owned),
        _ => p.as_os_str().to_owned(),
      };
      s.to_string_lossy().into_owned()
    };
    let content = match action {
      Action::YankFile => clipboard::Content::Files(paths.clone()),
      _ => clipboard::Content::Text(paths.iter().map(text).collect::<Vec<_>>().join("\n")),
    };
    let shown = match (&content, paths.as_slice()) {
      (_, [_, _, ..]) => items(paths.len()),
      (clipboard::Content::Text(text), _) => crate::fs::entry::sanitize(text),
      (clipboard::Content::Files(_), _) => format!(
        "file {}",
        crate::fs::entry::sanitize(&name(&paths[0]).to_string_lossy())
      ),
    };
    self.set_info(format!("yanked {shown}"));
    self.commands.push(Command::Clipboard(content));
  }

  /// Called after a foreground program returned the terminal, or a silent shell command
  /// finished. The program may have changed files, so the current directory is listed again.
  pub fn on_foreground_exit(
    &mut self,
    program: &str,
    result: Result<ExitStatus, String>,
    commands: Result<Vec<String>, String>,
  ) {
    match result {
      Ok(status) if status.success() => {}
      Ok(status) => match status.code() {
        Some(code) => self.set_error(format!("`{program}` exited with status {code}")),
        None => self.set_error(format!("`{program}` was terminated ({status})")),
      },
      Err(e) => self.set_error(e),
    }
    let cwd = self.cwd.clone();
    self.request_dir(&cwd, true);
    self.run_script_commands(commands);
  }

  pub fn set_size(&mut self, width: u16, height: u16) {
    self.width = width;
    self.rows = crate::ui::layout::body_rows(height);
    self
      .cursor
      .fix_offset(self.visible.len(), self.rows, self.config.scroll_offset);
    // Image previews are encoded for the column size, so a new size needs a new encoding.
    if self
      .preview
      .as_ref()
      .is_some_and(|slot| slot.stale_size(self.preview_cells()))
    {
      self.refresh_preview();
    }
  }

  /// Size of the preview column (columns, rows), or `None` when it is hidden or empty.
  pub fn preview_cells(&self) -> Option<(u16, u16)> {
    let inner = crate::ui::layout::body_inner(self.width, self.rows as u16);
    let (cols, _) = crate::ui::layout::split_columns(inner, self.config.column_ratios);
    cols[2]
      .filter(|r| r.width > 0 && r.height > 0)
      .map(|r| (r.width, r.height))
  }

  pub fn tick(&mut self) {
    self.jobs.expire_toasts();
    if let Some(m) = &self.message
      && m.level == MessageLevel::Info
      && m.at.elapsed() >= INFO_TIMEOUT
    {
      self.message = None;
    }
    if self.config.auto_refresh && self.last_dir_check.elapsed() >= DIR_CHECK_INTERVAL {
      self.check_dirs();
    }
  }

  /// Asks for the visible directories (current, parent, previewed) to be checked for changes
  /// made outside tansu; the ones that changed are listed again.
  pub fn check_dirs(&mut self) {
    self.last_dir_check = Instant::now();
    let check_mtp = self.last_mtp_check.elapsed() >= MTP_CHECK_INTERVAL;
    let mut paths = vec![self.cwd.clone()];
    paths.extend(self.cwd.parent().map(Path::to_path_buf));
    paths.extend(
      self
        .selected()
        .filter(|e| e.is_dir())
        .map(|e| e.path.clone()),
    );
    let dirs: Vec<_> = paths
      .into_iter()
      .filter(|p| !self.pending_dirs.contains(p))
      .filter(|p| check_mtp || !self.on_mtp_device(p))
      .filter_map(|p| match self.dirs.get(&p) {
        Some(DirState::Loaded(listing)) => Some((p, listing.mtime)),
        _ => None,
      })
      .collect();
    if check_mtp {
      self.last_mtp_check = Instant::now();
    }
    if !dirs.is_empty() {
      self.commands.push(Command::CheckDirs(dirs));
    }
  }

  fn on_dirs_changed(&mut self, dirs: Vec<PathBuf>) {
    for dir in dirs {
      if self.dirs.contains_key(&dir) {
        self.vcs_force.insert(dir.clone());
        self.request_dir(&dir, true);
      }
    }
  }

  pub fn set_error(&mut self, text: impl Into<String>) {
    self.set_message(text.into(), MessageLevel::Error);
  }

  pub fn set_info(&mut self, text: impl Into<String>) {
    self.set_message(text.into(), MessageLevel::Info);
  }

  fn set_message(&mut self, text: String, level: MessageLevel) {
    self.message = Some(Message {
      text,
      level,
      at: Instant::now(),
    });
  }

  pub fn dispatch(&mut self, action: Action) {
    self.message = None;
    if self.devices.is_some() && !self.device_action(action) {
      return;
    }
    let page = self.rows.max(1) as isize;
    match action {
      Action::MoveUp => self.move_cursor(-1),
      Action::MoveDown => self.move_cursor(1),
      Action::HalfPageUp => self.move_cursor(-(page / 2).max(1)),
      Action::HalfPageDown => self.move_cursor((page / 2).max(1)),
      Action::PageUp => self.move_cursor(-page),
      Action::PageDown => self.move_cursor(page),
      Action::PreviewUp => {
        self.scroll_preview(-1);
      }
      Action::PreviewDown => {
        self.scroll_preview(1);
      }
      Action::MoveTop => self.set_cursor(0),
      Action::MoveBottom => self.set_cursor(self.visible.len().saturating_sub(1)),
      Action::GoParent => self.go_parent(),
      Action::Open => self.open_selected(),
      Action::GoHome => match self.home.clone() {
        Some(home) => self.enter_dir(home, None),
        None => self.set_error("home directory unknown"),
      },
      Action::PromptCd => self.prompt(console::CD),
      Action::PromptZ => self.prompt(console::Z),
      Action::ToggleHidden => {
        self.show_hidden = !self.show_hidden;
        let want = self.selected().map(|e| e.name.clone());
        self.rebuild_visible(want);
        self.refresh_preview();
        let state = if self.show_hidden { "shown" } else { "hidden" };
        self.set_info(format!("hidden files {state}"));
      }
      Action::Sort(key) => self.set_sort(key),
      Action::ToggleMark => self.toggle_mark(),
      Action::InvertMarks => self.invert_marks(),
      Action::UnmarkAll => {
        let cwd = self.cwd.clone();
        self.marked.retain(|p| p.parent() != Some(cwd.as_path()));
      }
      Action::Rename => self.prompt_rename(),
      Action::BulkRename => self.bulk_rename(),
      Action::Copy => self.fill_buffer(PasteMode::Copy),
      Action::Cut => self.fill_buffer(PasteMode::Move),
      Action::Paste => self.paste(false),
      Action::PasteOverwrite => self.paste(true),
      Action::Delete => self.ask_delete(false),
      Action::Trash => self.ask_delete(true),
      Action::MakeDir => self.prompt(console::MKDIR),
      Action::Touch => self.prompt(console::TOUCH),
      Action::Extract => self.extract(),
      Action::Tasks => self.show_tasks(),
      Action::ClearBuffer => {
        self.buffer = None;
        self.set_info("buffer cleared");
      }
      Action::YankPath
      | Action::YankDir
      | Action::YankName
      | Action::YankNameWithoutExt
      | Action::YankFile => self.yank(action),
      Action::Shell => self.prompt(console::SHELL),
      Action::Search => self.prompt(console::SEARCH),
      Action::SearchNext => self.jump_to_match(Some(true)),
      Action::SearchPrev => self.jump_to_match(Some(false)),
      Action::ClearSearch => self.clear_search(),
      Action::MarkMatches => self.mark_matches(),
      Action::Reload => self.reload(),
      Action::ToggleMetadata => {
        self.show_metadata = !self.show_metadata;
        if let Some(slot) = &mut self.preview {
          slot.scroll = 0;
        }
        let mode = if self.show_metadata {
          "metadata"
        } else {
          "content"
        };
        self.set_info(format!("preview shows {mode}"));
      }
      Action::ToggleHelp => {
        self.show_help = !self.show_help;
        self.help_scroll = 0;
      }
      Action::CommandLine => {
        self.keymap.reset();
        self.console = Some(LineEditor::new());
      }
      Action::TabNew => self.new_tab(),
      Action::TabClose => {
        if !self.close_tab() {
          self.set_info("this is the only tab");
        }
      }
      Action::TabNext => self.step_tab(true),
      Action::TabPrev => self.step_tab(false),
      Action::TabRestore => self.restore_tab(),
      Action::TabOpen(n) => self.open_tab(usize::from(n)),
      // Like ranger, `q` closes the tab and quits only with the last one.
      Action::Quit => {
        if !self.close_tab() {
          self.should_quit = true;
        }
      }
      Action::QuitAll => self.should_quit = true,
    }
  }

  fn move_cursor(&mut self, delta: isize) {
    let before = self.cursor.index;
    let margin = self.config.scroll_offset;
    self
      .cursor
      .move_by(delta, self.visible.len(), self.rows, margin);
    if self.cursor.index != before {
      self.refresh_preview();
    }
  }

  fn set_cursor(&mut self, index: usize) {
    let before = self.cursor.index;
    self.cursor.set(
      index,
      self.visible.len(),
      self.rows,
      self.config.scroll_offset,
    );
    if self.cursor.index != before {
      self.refresh_preview();
    }
  }

  fn go_parent(&mut self) {
    // The devices are the level above the root of every volume.
    if let Some(index) = self.volume_root() {
      self.open_devices(index);
      return;
    }
    let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
      return;
    };
    let name = self
      .cwd
      .file_name()
      .map(|n| crate::fs::entry::sanitize(&n.to_string_lossy()));
    self.enter_dir(parent, name);
  }

  /// The shown tab's state, to keep while another tab is shown.
  fn this_tab(&self) -> Tab {
    Tab {
      cwd: self.cwd.clone(),
      selected: self.selected().map(|e| e.path.clone()),
      previous_dir: self.previous_dir.clone(),
    }
  }

  /// The lowest tab number not in use.
  fn free_tab_number(&self) -> Option<usize> {
    (1..=MAX_TABS).find(|n| *n != self.current_tab && !self.tabs.contains_key(n))
  }

  /// Shows `tab` as tab `number`. The tab shown until now must already be kept or dropped.
  fn show_tab(&mut self, number: usize, tab: Tab) {
    // The tab's directory may be gone since it was left: show the closest one still there,
    // with the way back into the missing part selected.
    let mut cwd = tab.cwd;
    let mut select = tab.selected.as_deref().map(display_name);
    while !cwd.is_dir() {
      let Some(parent) = cwd.parent().map(Path::to_path_buf) else {
        break;
      };
      select = Some(display_name(&cwd));
      cwd = parent;
    }
    self.current_tab = number;
    self.show_dir(cwd, select);
    self.previous_dir = tab.previous_dir;
  }

  /// `<A-n>`: goes to tab `number`, opening it on the current directory when there is none.
  fn open_tab(&mut self, number: usize) {
    if number == self.current_tab {
      return;
    }
    let target = match self.tabs.remove(&number) {
      Some(tab) => tab,
      None => Tab {
        previous_dir: None,
        ..self.this_tab()
      },
    };
    self.tabs.insert(self.current_tab, self.this_tab());
    self.show_tab(number, target);
  }

  /// `gn`: opens a tab on the current directory, numbered with the lowest free number.
  fn new_tab(&mut self) {
    match self.free_tab_number() {
      Some(number) => self.open_tab(number),
      None => self.set_error(format!("{MAX_TABS} tabs are open already")),
    }
  }

  /// `gt` / `gT`: goes to the next or previous tab by number, wrapping around.
  fn step_tab(&mut self, forward: bool) {
    let numbers = self.tab_numbers();
    let len = numbers.len();
    let at = numbers
      .iter()
      .position(|&n| n == self.current_tab)
      .unwrap_or(0);
    let next = if forward {
      (at + 1) % len
    } else {
      (at + len - 1) % len
    };
    self.open_tab(numbers[next]);
  }

  /// Closes the shown tab and goes to the next one, or to the previous one when it was the
  /// last. Returns false, closing nothing, when it is the only tab.
  fn close_tab(&mut self) -> bool {
    let numbers = self.tab_numbers();
    let Some(at) = numbers.iter().position(|&n| n == self.current_tab) else {
      return false;
    };
    let next = if at + 1 < numbers.len() {
      numbers[at + 1]
    } else if at > 0 {
      numbers[at - 1]
    } else {
      return false;
    };
    let Some(target) = self.tabs.remove(&next) else {
      return false;
    };
    // Its tasks go on: the tab shown next takes them over so they stay in sight.
    for job in &mut self.jobs.list {
      if job.tab == self.current_tab {
        job.tab = next;
      }
    }
    self.closed_tabs.push(self.this_tab());
    self.show_tab(next, target);
    true
  }

  /// `uq`: reopens the last closed tab, with the lowest free number.
  fn restore_tab(&mut self) {
    if self.closed_tabs.is_empty() {
      self.set_info("no closed tab to reopen");
      return;
    }
    let Some(number) = self.free_tab_number() else {
      self.set_error(format!("{MAX_TABS} tabs are open already"));
      return;
    };
    let Some(tab) = self.closed_tabs.pop() else {
      return;
    };
    self.tabs.insert(self.current_tab, self.this_tab());
    self.show_tab(number, tab);
  }

  /// The next tab by number, wrapping around; `None` when this is the only tab.
  fn next_tab(&self) -> Option<&Tab> {
    self
      .tabs
      .range(self.current_tab + 1..)
      .next()
      .or_else(|| self.tabs.iter().next())
      .map(|(_, tab)| tab)
  }

  /// What file operations would act on in `tab`: its marked entries that pass the hidden
  /// filter, in listing order, or its selected entry when none are marked.
  fn tab_selection(&self, tab: &Tab) -> Vec<PathBuf> {
    let marked = self.marked_in(&tab.cwd);
    if marked.is_empty() {
      tab.selected.iter().cloned().collect()
    } else {
      marked
    }
  }

  /// The marked entries of `dir` that pass the hidden filter, in listing order.
  fn marked_in(&self, dir: &Path) -> Vec<PathBuf> {
    match self.listing(dir) {
      Some(listing) => listing
        .entries
        .iter()
        .filter(|e| self.is_visible(e) && self.marked.contains(&e.path))
        .map(|e| e.path.clone())
        .collect(),
      // Not listed any more: the marks alone, in path order.
      None => {
        let mut marked: Vec<PathBuf> = self
          .marked
          .iter()
          .filter(|p| p.parent() == Some(dir))
          .filter(|p| self.show_hidden || !display_name(p).starts_with('.'))
          .filter(|p| !self.show_only_dirs || p.is_dir())
          .cloned()
          .collect();
        marked.sort();
        marked
      }
    }
  }

  fn open_selected(&mut self) {
    let Some(entry) = self.selected().cloned() else {
      return;
    };
    if entry.is_dir() {
      self.enter_dir(entry.path, None);
    } else if self.chooser {
      self.chosen = Some(Chosen {
        files: self.chosen_files(),
        file: entry.path,
      });
      self.should_quit = true;
    } else if self.config.open.iter().any(|r| r.needs_mime()) {
      self.commands.push(Command::DetectMime(entry.path));
    } else {
      self.open_by_rules(&entry, None);
    }
  }

  /// The type of the file being opened is known: opens it if it is still selected.
  fn on_mime_detected(&mut self, path: PathBuf, mime: Result<String, String>) {
    let Some(entry) = self.selected().filter(|e| e.path == path).cloned() else {
      return;
    };
    let mime = match mime {
      Ok(mime) => Some(mime),
      Err(e) => {
        self.set_error(e);
        None
      }
    };
    self.open_by_rules(&entry, mime.as_deref());
  }

  /// Runs the first `[[open]]` rule that matches `entry`, or the opener when none does.
  fn open_by_rules(&mut self, entry: &Entry, mime: Option<&str>) {
    let rule = self
      .config
      .open
      .iter()
      .find(|r| r.matches(&entry.name, mime))
      .map(|r| r.run.clone());
    let failed = self
      .message
      .as_ref()
      .is_some_and(|m| m.level == MessageLevel::Error);
    if !failed {
      self.set_info(format!("opening {}", entry.name));
    }
    match rule {
      Some(line) => self.run_command_line(&line),
      None => self.commands.push(Command::Open(entry.path.clone())),
    }
  }

  /// See `Chosen::files`.
  fn chosen_files(&self) -> Vec<PathBuf> {
    let mut dirs: Vec<&Path> = self
      .marked
      .iter()
      .filter_map(|p| p.parent())
      .filter(|d| *d != self.cwd)
      .collect();
    dirs.sort();
    dirs.dedup();
    let mut paths: Vec<PathBuf> = dirs.into_iter().flat_map(|d| self.marked_in(d)).collect();
    for entry in self.selection() {
      if !paths.contains(&entry.path) {
        paths.push(entry.path.clone());
      }
    }
    paths
  }

  /// Makes `path` the current directory, recording the change for `:cd -` and zoxide.
  pub fn enter_dir(&mut self, path: PathBuf, select: Option<String>) {
    if path != self.cwd {
      self.previous_dir = Some(self.cwd.clone());
      if self.config.zoxide_add {
        self.commands.push(Command::ZoxideAdd(path.clone()));
      }
    }
    self.show_dir(path, select);
  }

  /// Shows `path` as the current directory, with `select` (or the entry last selected there)
  /// under the cursor. Cached listings show immediately; a fresh listing is always requested
  /// so the view does not go stale.
  fn show_dir(&mut self, path: PathBuf, select: Option<String>) {
    self.devices = None;
    if let Some(e) = self.selected() {
      let name = e.name.clone();
      self.remembered.insert(self.cwd.clone(), name);
    }
    if let Some(name) = select {
      self.remembered.insert(path.clone(), name);
    }
    self.cwd = path.clone();
    self.cwd_symlinks = crate::fs::path::symlinked_ancestors(&path);
    self.cursor = Cursor::default();
    self.visible.clear();
    self.rebuild_visible(None);
    self.request_dir(&path, true);
    if let Some(parent) = path.parent() {
      self.request_dir(parent, false);
    }
    if let Some(DirState::Failed(msg)) = self.dirs.get(&path) {
      let msg = msg.clone();
      self.set_error(msg);
    }
    self.refresh_preview();
  }

  fn request_dir(&mut self, path: &Path, force: bool) {
    if self.pending_dirs.contains(path) {
      return;
    }
    match self.dirs.get(path) {
      Some(_) if !force => return,
      Some(_) => {}
      None => {
        self.dirs.insert(path.to_path_buf(), DirState::Loading);
      }
    }
    self.pending_dirs.insert(path.to_path_buf());
    self.commands.push(Command::LoadDir(path.to_path_buf()));
  }

  fn reload(&mut self) {
    let parent = self.cwd.parent().map(Path::to_path_buf);
    let cwd = self.cwd.clone();
    self
      .dirs
      .retain(|p, _| *p == cwd || Some(p.as_path()) == parent.as_deref());
    self.preview_cache.clear();
    self.preview = None;
    self.cancel_preview();
    self.vcs_force.insert(cwd.clone());
    if let Some(parent) = &parent {
      self.vcs_force.insert(parent.clone());
    }
    self.request_dir(&cwd, true);
    if let Some(parent) = parent {
      self.request_dir(&parent, true);
    }
    self.refresh_preview();
    self.set_info("reloaded");
  }

  /// Re-sorts every loaded listing by `key`, keeping the selected entry under the cursor.
  fn set_sort(&mut self, key: SortKey) {
    self.sort = key;
    let want = self.selected().map(|e| e.name.clone());
    for state in self.dirs.values_mut() {
      if let DirState::Loaded(listing) = state {
        sort_entries_by(&mut Arc::make_mut(listing).entries, key);
      }
    }
    // A directory preview not backed by `dirs` (a truncated listing) is re-sorted on its own.
    if let Some(slot) = &mut self.preview
      && let PreviewStatus::Ready(content) = &slot.status
      && let Preview::Directory(listing) = &**content
    {
      let mut listing = DirListing::clone(listing);
      sort_entries_by(&mut listing.entries, key);
      slot.status = PreviewStatus::Ready(Arc::new(Preview::Directory(Arc::new(listing))));
    }
    self.rebuild_visible(want);
    self.refresh_preview();
    self.set_info(format!("sorted by {key}"));
  }

  /// Applies the current sort order to a listing, which arrives in name order.
  fn sort_listing(&self, listing: &mut DirListing) {
    if self.sort != SortKey::Name {
      sort_entries_by(&mut listing.entries, self.sort);
    }
  }

  /// Recomputes the filtered view of the current directory, keeping `want` (or the
  /// remembered entry) under the cursor when it still exists.
  fn rebuild_visible(&mut self, want: Option<String>) {
    let want = want.or_else(|| self.remembered.get(&self.cwd).cloned());
    let Some(listing) = self.listing(&self.cwd).cloned() else {
      self.visible.clear();
      self.visible_file_bytes = 0;
      self.cursor = Cursor::default();
      return;
    };
    self.visible = listing
      .entries
      .iter()
      .enumerate()
      .filter(|(_, e)| self.is_visible(e))
      .map(|(i, _)| i)
      .collect();
    self.visible_file_bytes = self
      .visible
      .iter()
      .map(|&i| &listing.entries[i])
      .filter(|e| !e.is_dir())
      .map(|e| e.size)
      .sum();
    let index = want
      .and_then(|name| {
        self
          .visible
          .iter()
          .position(|&i| listing.entries[i].name == name)
      })
      .unwrap_or(self.cursor.index);
    self.cursor.set(
      index,
      self.visible.len(),
      self.rows,
      self.config.scroll_offset,
    );
  }

  fn on_dir_loaded(&mut self, path: PathBuf, result: Result<DirListing, String>) {
    self.pending_dirs.remove(&path);
    let is_cwd = path == self.cwd;
    let select = self
      .select_after_load
      .take_if(|(dir, _)| *dir == path)
      .map(|(_, name)| name);
    let want = if is_cwd {
      select.or_else(|| self.selected().map(|e| e.name.clone()))
    } else {
      None
    };
    match result {
      Ok(mut listing) => {
        // Entries that are gone (renamed, moved, deleted) lose their marks.
        let present: HashSet<&Path> = listing.entries.iter().map(|e| e.path.as_path()).collect();
        self
          .marked
          .retain(|p| p.parent() != Some(path.as_path()) || present.contains(p.as_path()));
        self.sort_listing(&mut listing);
        self.counts.insert(path.clone(), listing.count());
        self.request_vcs(&listing);
        // Counting lists every subdirectory: on an MTP device, a USB round trip per file in them.
        let subdirs: Vec<PathBuf> = if is_cwd && !self.on_mtp_device(&path) {
          listing
            .entries
            .iter()
            .filter(|e| e.is_dir())
            .map(|e| e.path.clone())
            .collect()
        } else {
          Vec::new()
        };
        self
          .dirs
          .insert(path.clone(), DirState::Loaded(Arc::new(listing)));
        if is_cwd {
          self.rebuild_visible(want);
          if !subdirs.is_empty() {
            self.commands.push(Command::CountDirs(subdirs));
          }
        }
      }
      Err(msg) => {
        self
          .dirs
          .insert(path.clone(), DirState::Failed(msg.clone()));
        if is_cwd {
          self.rebuild_visible(None);
          self.set_error(msg);
        }
      }
    }
    // A volume's root arrived: the right column wants its selected directory next.
    if self.devices.is_some() {
      self.device_moved();
    }
    let previewing = self.preview.as_ref().is_some_and(|p| p.path == path);
    if is_cwd || previewing {
      self.refresh_preview();
    }
    if is_cwd {
      self.run_startup_commands();
    }
  }

  /// Queues a VCS scan for a freshly loaded listing.
  fn request_vcs(&mut self, listing: &DirListing) {
    if !self.config.vcs_aware || self.on_mtp_device(&listing.path) {
      return;
    }
    let subdirs = listing
      .entries
      .iter()
      .filter(|e| e.is_dir())
      .map(|e| e.path.clone())
      .collect();
    self.commands.push(Command::VcsScan(VcsRequest {
      dir: listing.path.clone(),
      subdirs,
      force: self.vcs_force.remove(&listing.path),
    }));
  }

  /// Abandons an in-flight preview job, if any, so the worker stops early.
  fn cancel_preview(&mut self) {
    if self.pending_preview.take().is_some() {
      self.commands.push(Command::CancelPreview);
    }
  }

  /// Points the preview at the selected entry, reusing cached content or requesting it.
  fn refresh_preview(&mut self) {
    let Some(entry) = self.selected().cloned() else {
      self.preview = None;
      self.cancel_preview();
      return;
    };
    let stamp = (entry.mtime, entry.size);
    let cells = self.preview_cells();
    if entry.is_dir()
      && let Some(listing) = self.listing(&entry.path).cloned()
    {
      self.preview = Some(PreviewSlot {
        status: PreviewStatus::Ready(Arc::new(Preview::Directory(listing))),
        ..PreviewSlot::new(entry.path, stamp, cells)
      });
      self.cancel_preview();
      return;
    }
    // Reading a file on an MTP device downloads it: its details stand in for its contents.
    if !entry.is_dir() && !self.config.mtp_previews && self.on_mtp_device(&entry.path) {
      let label = crate::ui::columns::unread_label(&entry);
      let rows = crate::preview::metadata_lines(&entry, label);
      self.preview = Some(PreviewSlot {
        status: PreviewStatus::Ready(Arc::new(Preview::Metadata(rows))),
        ..PreviewSlot::new(entry.path, stamp, cells)
      });
      self.cancel_preview();
      return;
    }
    if let Some(slot) = &self.preview
      && slot.path == entry.path
      && slot.stamp == stamp
      && !slot.stale_size(cells)
    {
      return;
    }
    if let Some(cached) = self.preview_cache.get(&entry.path)
      && cached.stamp == stamp
      && (cached.cells == cells || !matches!(*cached.content, Preview::Image(_)))
    {
      self.preview = Some(PreviewSlot {
        status: PreviewStatus::Ready(Arc::clone(&cached.content)),
        image: cached.image.clone(),
        level: cached.level,
        ..PreviewSlot::new(entry.path, stamp, cells)
      });
      self.cancel_preview();
      return;
    }
    self.preview = Some(PreviewSlot::new(entry.path.clone(), stamp, cells));
    self.request_preview(entry, cells, None);
  }

  fn request_preview(
    &mut self,
    entry: Entry,
    cells: Option<(u16, u16)>,
    limits: Option<PreviewLimits>,
  ) {
    self.next_preview_id += 1;
    let id = self.next_preview_id;
    self.pending_preview = Some(id);
    self.commands.push(Command::Preview {
      id,
      entry,
      cells,
      limits,
    });
  }

  /// Rows of the preview that can scroll: text, highlighted text and metadata. `None` for
  /// directory listings, images and previews that are not ready.
  fn preview_len(&self) -> Option<usize> {
    let slot = self.preview.as_ref()?;
    if self.show_metadata
      && let Some(entry) = self
        .selected()
        .filter(|e| !e.is_dir() && e.path == slot.path)
    {
      return Some(crate::ui::columns::metadata_rows(entry, &slot.status).len());
    }
    match &slot.status {
      PreviewStatus::Ready(p) => match &**p {
        Preview::Text { lines, .. } => Some(lines.len()),
        Preview::Highlighted { lines, .. } => Some(lines.len()),
        Preview::Metadata(rows) => Some(rows.len()),
        Preview::Listing(listing) => Some(listing.len()),
        Preview::Directory(_) | Preview::Image(_) => None,
      },
      _ => None,
    }
  }

  /// Scrolls the preview by `delta` rows, keeping its last row at the bottom of the column
  /// at most. Returns false when the preview does not scroll.
  fn scroll_preview(&mut self, delta: isize) -> bool {
    let Some(len) = self.preview_len() else {
      return false;
    };
    let height = self.preview_cells().map_or(0, |(_, h)| h as usize);
    let Some(slot) = self.preview.as_mut() else {
      return false;
    };
    let max = len.saturating_sub(height);
    slot.scroll = slot.scroll.saturating_add_signed(delta).min(max);
    // Nearing the end of a truncated text: ask for more of the file in the background.
    if !self.show_metadata && slot.scroll + 2 * height >= len {
      self.extend_preview();
    }
    true
  }

  /// Requests the selected text preview again with larger limits when it was truncated.
  /// The current content stays shown, at the same scroll position, until the result comes.
  fn extend_preview(&mut self) {
    if self.pending_preview.is_some() {
      return;
    }
    let Some(slot) = &self.preview else {
      return;
    };
    let truncated = match &slot.status {
      PreviewStatus::Ready(p) => match &**p {
        Preview::Text { truncated, .. } | Preview::Highlighted { truncated, .. } => *truncated,
        _ => false,
      },
      _ => false,
    };
    let Some(entry) = self.selected().filter(|e| e.path == slot.path).cloned() else {
      return;
    };
    // Each extension reads 4 times more bytes, up to a ceiling. Lines are no longer capped,
    // so a file of many short lines is not cut off before the byte limit.
    let base = self.config.preview;
    let bytes = |level: u32| {
      base
        .max_bytes
        .saturating_mul(4usize.saturating_pow(level))
        .min(EXTENDED_MAX_BYTES)
    };
    if !truncated || (slot.level > 0 && bytes(slot.level) >= EXTENDED_MAX_BYTES) {
      return;
    }
    let level = slot.level + 1;
    let limits = PreviewLimits {
      max_bytes: bytes(level),
      max_lines: usize::MAX,
      ..base
    };
    let cells = slot.cells;
    if let Some(slot) = self.preview.as_mut() {
      slot.level = level;
    }
    self.request_preview(entry, cells, Some(limits));
  }

  fn on_preview(
    &mut self,
    id: u64,
    path: PathBuf,
    result: Result<Preview, String>,
    image: Option<EncodedImage>,
  ) {
    if self.pending_preview != Some(id) {
      return; // stale result for an entry the cursor already left
    }
    self.pending_preview = None;
    if self.preview.as_ref().is_none_or(|s| s.path != path) {
      return;
    }
    let result = result.map(|mut preview| {
      if let Preview::Directory(listing) = &mut preview {
        self.sort_listing(Arc::make_mut(listing));
      }
      preview
    });
    let Some(slot) = self.preview.as_mut() else {
      return;
    };
    let mut scan = None;
    match result {
      Ok(preview) => {
        if let Preview::Directory(listing) = &preview {
          scan = Some(Arc::clone(listing));
          if !listing.truncated {
            self.counts.insert(path.clone(), listing.count());
            self
              .dirs
              .insert(path.clone(), DirState::Loaded(Arc::clone(listing)));
          }
        }
        let content = Arc::new(preview);
        let image = image.map(Arc::new);
        if !matches!(*content, Preview::Directory(_)) {
          let is_image = |c: &CachedPreview| matches!(*c.content, Preview::Image(_));
          if self.preview_cache.len() >= PREVIEW_CACHE_LIMIT {
            self.preview_cache.clear();
          }
          // Decoded images are large; keep only a few of them.
          if matches!(*content, Preview::Image(_))
            && self.preview_cache.values().filter(|c| is_image(c)).count() >= IMAGE_CACHE_LIMIT
          {
            self.preview_cache.retain(|_, c| !is_image(c));
          }
          self.preview_cache.insert(
            path,
            CachedPreview {
              stamp: slot.stamp,
              cells: slot.cells,
              content: Arc::clone(&content),
              image: image.clone(),
              level: slot.level,
            },
          );
        }
        slot.status = PreviewStatus::Ready(content);
        slot.image = image;
      }
      Err(msg) => {
        slot.status = PreviewStatus::Failed(msg.clone());
        self.set_error(msg);
      }
    }
    if let Some(listing) = scan {
      self.request_vcs(&listing);
    }
  }
}
