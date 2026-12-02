use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crossterm::event::{self as ct, KeyEvent, MouseEvent, MouseEventKind};

use crate::fs::bulk::Outcome;
use crate::fs::mounts::{MountOp, Mounts, Volume};
use crate::fs::ops::Conflict;
use crate::fs::{DirCount, DirListing, PasteMode};
use crate::graphics::EncodedImage;
use crate::jobs::{JobId, Progress};
use crate::preview::Preview;
use crate::vcs::{DirVcs, RepoStatus};

/// Everything the main loop reacts to: terminal input, timer ticks, and results from
/// background jobs.
#[derive(Debug)]
pub enum Event {
  Key(KeyEvent),
  /// A button press or wheel step; motion and releases are dropped by the input thread.
  Mouse(MouseEvent),
  Resize(u16, u16),
  /// Emitted when no other event arrived within the tick interval.
  Tick,
  /// These directories changed since they were listed.
  DirsChanged(Vec<PathBuf>),
  /// Result of renaming entries of `dir` with `:bulk_rename`.
  BulkRenamed {
    dir: PathBuf,
    outcome: Outcome,
  },
  DirLoaded {
    path: PathBuf,
    result: Result<DirListing, String>,
  },
  PreviewReady {
    id: u64,
    path: PathBuf,
    result: Result<Preview, String>,
    /// The image of an image preview, encoded for the preview column.
    image: Option<EncodedImage>,
  },
  Counts(Vec<(PathBuf, DirCount)>),
  /// The directory zoxide picked for a `:z` query.
  Zoxide(Result<PathBuf, String>),
  /// Result of renaming `from` to `to`.
  Renamed {
    from: PathBuf,
    to: PathBuf,
    result: Result<(), String>,
  },
  /// How far a task got.
  JobProgress {
    job: JobId,
    progress: Progress,
  },
  /// A paste found these names taken and waits for answers; nothing was pasted.
  PasteConflicts {
    job: JobId,
    conflicts: Vec<Conflict>,
  },
  /// Result of pasting into `dest`: each source with where it ended up (`None`: skipped),
  /// or why it failed. A `stopped` task left the rest out.
  Pasted {
    job: JobId,
    dest: PathBuf,
    mode: PasteMode,
    results: Vec<(PathBuf, Result<Option<PathBuf>, String>)>,
    stopped: bool,
  },
  /// Result of deleting (or trashing) each path.
  Deleted {
    job: JobId,
    trashed: bool,
    results: Vec<(PathBuf, Result<(), String>)>,
    stopped: bool,
  },
  /// Result of extracting archives into `dest`: each archive with what it was extracted to,
  /// or why it failed.
  Extracted {
    job: JobId,
    dest: PathBuf,
    results: Vec<(
      PathBuf,
      Result<crate::archive::Extracted, crate::archive::ExtractError>,
    )>,
    stopped: bool,
  },
  /// Result of creating a directory (`dir`) or an empty file at `path`.
  Created {
    path: PathBuf,
    dir: bool,
    result: Result<(), String>,
  },
  /// Result of writing to the system clipboard.
  Clipboard(Result<(), String>),
  /// A program run in the background (`:shell -s`) finished.
  ProgramExited {
    program: String,
    result: Result<ExitStatus, String>,
    /// Command lines it wrote into `$TANSU_CMD`.
    commands: Result<Vec<String>, String>,
  },
  /// A shell task (`:shell -b`) started, writing its output into `log`.
  ShellTaskStarted {
    job: JobId,
    log: PathBuf,
  },
  /// A shell task exited (or could not start).
  ShellTaskDone {
    job: JobId,
    result: Result<ExitStatus, String>,
    /// Command lines it wrote into `$TANSU_CMD`.
    commands: Result<Vec<String>, String>,
  },
  /// A detached program (`:shell -f`, `:shell -t`) exited; it may have changed files.
  DetachedExited {
    /// Command lines it wrote into `$TANSU_CMD`.
    commands: Result<Vec<String>, String>,
  },
  /// The MIME type of a file being opened, for the `[[open]]` rules.
  MimeDetected {
    path: PathBuf,
    mime: Result<String, String>,
  },
  /// Free and total bytes of the volume mounted at `mount_point`; `None` when it could not
  /// be measured.
  VolumeSpace {
    mount_point: PathBuf,
    space: Option<(u64, u64)>,
  },
  /// Something was mounted or unmounted, or a device plugged in or out.
  MountsChanged,
  /// The volumes, as a scan found them.
  Mounts(Mounts),
  /// Result of mounting, unmounting or ejecting `volume`: where it is mounted now, when it
  /// is, and the volumes as they are after.
  MountDone {
    op: MountOp,
    volume: Volume,
    enter: bool,
    result: Result<Option<PathBuf>, String>,
    mounts: Mounts,
  },
  /// VCS status for the entries of `dir`, plus the repositories involved.
  Vcs {
    dir: PathBuf,
    info: DirVcs,
    repos: Vec<Arc<RepoStatus>>,
  },
}

/// How long the input thread waits for input before checking whether it should pause.
const INPUT_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct InputState {
  pause_requested: bool,
  /// The thread is parked (or gone) and not reading the terminal.
  parked: bool,
}

/// Handle to the input thread, used to stop it reading while another program owns the
/// terminal.
#[derive(Clone)]
pub struct InputHandle {
  state: Arc<(Mutex<InputState>, Condvar)>,
}

impl InputHandle {
  /// Blocks until the input thread has stopped reading. crossterm reads pending bytes into
  /// its own buffer even when only polling, so the thread must be parked, not just flagged.
  pub fn pause(&self) {
    let (lock, cv) = &*self.state;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    s.pause_requested = true;
    while !s.parked {
      s = cv.wait(s).unwrap_or_else(|e| e.into_inner());
    }
  }

  pub fn resume(&self) {
    let (lock, cv) = &*self.state;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    s.pause_requested = false;
    cv.notify_all();
  }
}

/// Marks the thread as parked when it exits, so `pause` never waits for a dead thread.
struct ParkOnExit(Arc<(Mutex<InputState>, Condvar)>);

impl Drop for ParkOnExit {
  fn drop(&mut self) {
    let (lock, cv) = &*self.0;
    lock.lock().unwrap_or_else(|e| e.into_inner()).parked = true;
    cv.notify_all();
  }
}

/// Spawns a thread that forwards terminal input events until the receiver goes away.
pub fn spawn_input_thread(tx: Sender<Event>) -> InputHandle {
  let state = Arc::new((Mutex::new(InputState::default()), Condvar::new()));
  let handle = InputHandle {
    state: Arc::clone(&state),
  };
  thread::spawn(move || {
    let _exit = ParkOnExit(Arc::clone(&state));
    loop {
      wait_while_paused(&state);
      match ct::poll(INPUT_POLL) {
        Ok(true) => {}
        Ok(false) => continue,
        Err(_) => return,
      }
      let ev = match ct::read() {
        Ok(ct::Event::Key(k)) => Event::Key(k),
        // Capture reports every pointer move; forwarding those would redraw on each one.
        Ok(ct::Event::Mouse(m)) => match m.kind {
          MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            Event::Mouse(m)
          }
          _ => continue,
        },
        Ok(ct::Event::Resize(w, h)) => Event::Resize(w, h),
        Ok(_) => continue,
        Err(_) => return,
      };
      if tx.send(ev).is_err() {
        return;
      }
    }
  });
  handle
}

fn wait_while_paused(state: &(Mutex<InputState>, Condvar)) {
  let (lock, cv) = state;
  let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
  if !s.pause_requested {
    return;
  }
  s.parked = true;
  cv.notify_all();
  while s.pause_requested {
    s = cv.wait(s).unwrap_or_else(|e| e.into_inner());
  }
  s.parked = false;
}
