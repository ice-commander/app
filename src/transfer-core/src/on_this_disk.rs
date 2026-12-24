use crate::{
    cut_short, join_path, request_error_decision_blocking, same_file_on_disk, CopyMessage,
    ErrorAction, ErrorRequest, ThrottleTimer, TransferItem, COPY_BUFFER_MAX,
};
use common::AppError;
use ic_platform::fs_local::{close_file, create_file, open_file, set_mode};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::mpsc::UnboundedSender;

const OWNER_ALL: u32 = 0o700;

pub(crate) struct NewFolder {
    pub path: String,
    mode: Option<u32>,
    modified: Option<SystemTime>,
}

impl NewFolder {
    pub fn new(path: String, mode: Option<u32>, modified: Option<SystemTime>) -> Self {
        Self {
            path,
            mode,
            modified,
        }
    }

    pub fn mode_while_filled(mode: Option<u32>) -> Option<u32> {
        mode.map(|mode| mode | OWNER_ALL)
    }

    pub fn mode_once_filled(&self) -> Option<u32> {
        self.mode.filter(|mode| mode & OWNER_ALL != OWNER_ALL)
    }
}

pub(crate) fn settle(folders: &[NewFolder]) {
    for folder in folders.iter().rev() {
        let path = Path::new(&folder.path);
        set_modified(path, folder.modified);
        set_mode(path, folder.mode_once_filled());
    }
}

pub(crate) fn set_modified(path: &Path, modified: Option<SystemTime>) {
    let Some(modified) = modified else {
        return;
    };
    let held = File::options().read(true).write(cfg!(windows)).open(path);
    let _ = held.and_then(|held| held.set_modified(modified));
}

pub(crate) fn carry(
    items: &[TransferItem],
    dest_parent: &str,
    is_move: bool,
    progress: Sender<CopyMessage>,
    errors: UnboundedSender<ErrorRequest>,
    stop: Arc<AtomicBool>,
) -> Result<Vec<String>, AppError> {
    let mut carrier = Carrier {
        is_move,
        progress,
        errors,
        stop,
        throttle: ThrottleTimer::new(),
        buffer: vec![0; COPY_BUFFER_MAX],
        carried: 0,
        folders: Vec::new(),
    };
    let mut skipped = Vec::new();
    for item in items {
        if !carrier.brings(item, &join_path(dest_parent, &item.relative_path))? {
            skipped.push(item.relative_path.clone());
            if !item.is_dir {
                carrier.say(CopyMessage::FileSkipped);
            }
        }
    }
    settle(&carrier.folders);
    Ok(skipped)
}

struct Carrier {
    is_move: bool,
    progress: Sender<CopyMessage>,
    errors: UnboundedSender<ErrorRequest>,
    stop: Arc<AtomicBool>,
    throttle: ThrottleTimer,
    buffer: Vec<u8>,
    carried: u64,
    folders: Vec<NewFolder>,
}

impl Carrier {
    fn say(&self, message: CopyMessage) {
        let _ = self.progress.send(message);
    }

    fn unless_stopped(&self) -> Result<(), AppError> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(AppError::Cancelled);
        }
        Ok(())
    }

    fn brings(&mut self, item: &TransferItem, dest: &str) -> Result<bool, AppError> {
        loop {
            self.unless_stopped()?;
            if same_file_on_disk(&item.src_path, dest) {
                return Ok(false);
            }
            let attempt = if item.is_dir {
                self.folder(item, dest)
            } else {
                self.file(item, Path::new(dest))
            };
            let why = match attempt {
                Ok(()) => return Ok(true),
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(why) => why.to_string(),
            };
            match request_error_decision_blocking(&self.errors, &item.name, why) {
                ErrorAction::Retry => {}
                ErrorAction::Skip => return Ok(false),
                ErrorAction::Abort => return Err(AppError::Cancelled),
            }
        }
    }

    fn folder(&mut self, item: &TransferItem, dest: &str) -> Result<(), AppError> {
        let path = Path::new(dest);
        if path.is_dir() {
            return Ok(());
        }
        std::fs::create_dir_all(path)?;
        set_mode(path, NewFolder::mode_while_filled(item.permissions));
        let made = NewFolder::new(dest.to_string(), item.permissions, item.modified);
        self.folders.push(made);
        Ok(())
    }

    fn file(&mut self, item: &TransferItem, dest: &Path) -> Result<(), AppError> {
        self.say(CopyMessage::FileStart {
            name: item.name.clone(),
            size: item.size,
        });
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let source = Path::new(&item.src_path);
        let linked = source.is_symlink().then(|| link_again(source, dest));
        let carried = match linked {
            Some(Ok(())) => item.size,
            Some(Err(why)) if !source.is_file() => return Err(why.into()),
            _ => self.contents(item, dest)?,
        };
        self.carried += carried;
        self.say(CopyMessage::Progress {
            file_bytes: carried,
            total_bytes_copied: self.carried,
        });
        self.say(CopyMessage::FileDone);
        Ok(())
    }

    fn contents(&mut self, item: &TransferItem, dest: &Path) -> Result<u64, AppError> {
        let mut from = open_file(Path::new(&item.src_path))?;
        self.unless_stopped()?;
        let first = from.read(&mut self.buffer)?;
        let mut into = create_file(dest)?;
        let arrived = self
            .pour(&mut from, first, &mut into, item.size)
            .and_then(|carried| {
                if let Some(modified) = item.modified {
                    let _ = into.set_modified(modified);
                }
                close_file(into)?;
                Ok(carried)
            });
        match arrived {
            Ok(_) => set_mode(dest, item.permissions),
            Err(_) => {
                let _ = std::fs::remove_file(dest);
            }
        }
        arrived
    }

    fn pour(
        &mut self,
        from: &mut File,
        first: usize,
        into: &mut File,
        size: u64,
    ) -> Result<u64, AppError> {
        let mut carried = 0;
        let mut got = first;
        while got > 0 {
            self.unless_stopped()?;
            into.write_all(&self.buffer[..got])?;
            carried += got as u64;
            if self.throttle.ready() {
                self.say(CopyMessage::Progress {
                    file_bytes: carried,
                    total_bytes_copied: self.carried + carried,
                });
            }
            got = from.read(&mut self.buffer)?;
        }
        if self.is_move && carried < size {
            return Err(cut_short(carried, size));
        }
        Ok(carried)
    }
}

fn link_again(from: &Path, to: &Path) -> std::io::Result<()> {
    match link_like(from, to) {
        Err(why) if why.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(to)?;
            link_like(from, to)
        }
        made => made,
    }
}

#[cfg(unix)]
fn link_like(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
}

#[cfg(windows)]
fn link_like(from: &Path, to: &Path) -> std::io::Result<()> {
    let target = std::fs::read_link(from)?;
    if from.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)
    } else {
        std::os::windows::fs::symlink_file(target, to)
    }
}
