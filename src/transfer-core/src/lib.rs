mod on_this_disk;
pub mod unattended;

use common::AppError;
use fm_core::names::{folded, Comparison};
use fm_core::rpc::{FileSystemRpc, RemoteFileEntry};
use on_this_disk::NewFolder;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const PROGRESS_THROTTLE_MS: u64 = 40;
const SETID_BITS: u32 = 0o6000;

pub struct ThrottleTimer {
    last: Option<std::time::Instant>,
}

impl ThrottleTimer {
    pub fn new() -> Self {
        Self { last: None }
    }

    pub fn ready(&mut self) -> bool {
        let now = std::time::Instant::now();
        let due = match self.last {
            None => true,
            Some(last) => {
                now.duration_since(last) >= std::time::Duration::from_millis(PROGRESS_THROTTLE_MS)
            }
        };
        if due {
            self.last = Some(now);
        }
        due
    }
}

pub fn join_path(parent: &str, child: &str) -> String {
    if parent.ends_with('/') || parent.is_empty() {
        format!("{}{}", parent, child)
    } else {
        format!("{}/{}", parent, child)
    }
}

pub fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.mode())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

#[derive(Clone, Debug)]
pub struct TransferItem {
    pub src_path: String,
    pub relative_path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub permissions: Option<u32>,
    pub modified: Option<SystemTime>,
}

impl TransferItem {
    fn on_disk(src_path: &Path, relative_path: String, name: String) -> Self {
        let own = std::fs::symlink_metadata(src_path);
        let is_dir = own.as_ref().is_ok_and(|own| own.is_dir());
        let held = match own {
            Ok(own) if own.is_symlink() => std::fs::metadata(src_path),
            own => own,
        }
        .ok();
        Self {
            src_path: src_path.to_string_lossy().to_string(),
            relative_path,
            name,
            is_dir,
            size: held
                .as_ref()
                .filter(|held| held.is_file())
                .map_or(0, |held| held.len()),
            permissions: held.as_ref().and_then(mode_of),
            modified: held.and_then(|held| held.modified().ok()),
        }
    }

    fn listed(src_path: String, relative_path: String, entry: RemoteFileEntry) -> Self {
        let since_epoch = Duration::from_secs(entry.modified);
        Self {
            src_path,
            relative_path,
            name: entry.name,
            is_dir: entry.is_dir,
            size: if entry.is_dir { 0 } else { entry.size },
            permissions: entry.permissions,
            modified: SystemTime::UNIX_EPOCH
                .checked_add(since_epoch)
                .filter(|_| !since_epoch.is_zero()),
        }
    }
}

pub fn retarget_top_level(
    items: &mut [TransferItem],
    renames: &std::collections::HashMap<String, String>,
) {
    for item in items.iter_mut() {
        let top = top_level_of(&item.relative_path);
        let Some(new_top) = renames.get(top) else {
            continue;
        };
        let rest = item.relative_path[top.len()..].to_string();
        if rest.is_empty() {
            item.name = new_top.clone();
        }
        item.relative_path = format!("{new_top}{rest}");
    }
}

#[derive(Clone, Debug)]
pub enum CopyMessage {
    FileStart {
        name: String,
        size: u64,
    },
    Progress {
        file_bytes: u64,
        total_bytes_copied: u64,
    },
    FileDone,
    FileSkipped,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ErrorAction {
    Retry,
    Skip,
    Abort,
}

pub struct ErrorRequest {
    pub file: String,
    pub message: String,
    pub reply: tokio::sync::oneshot::Sender<ErrorAction>,
}

pub fn request_error_decision_blocking(
    error_tx: &tokio::sync::mpsc::UnboundedSender<ErrorRequest>,
    file: &str,
    message: String,
) -> ErrorAction {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if error_tx
        .send(ErrorRequest {
            file: file.to_string(),
            message,
            reply: reply_tx,
        })
        .is_err()
    {
        return ErrorAction::Abort;
    }
    reply_rx.blocking_recv().unwrap_or(ErrorAction::Abort)
}

pub async fn request_error_decision_async(
    error_tx: &tokio::sync::mpsc::UnboundedSender<ErrorRequest>,
    file: &str,
    message: String,
) -> ErrorAction {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if error_tx
        .send(ErrorRequest {
            file: file.to_string(),
            message,
            reply: reply_tx,
        })
        .is_err()
    {
        return ErrorAction::Abort;
    }
    reply_rx.await.unwrap_or(ErrorAction::Abort)
}

pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

pub async fn read_file_async(
    provider: std::rc::Rc<dyn FileSystemRpc>,
    path: String,
    progress_callback: Rc<dyn Fn(u64)>,
) -> Result<Vec<u8>, AppError> {
    provider
        .read_file(
            path,
            Some(Box::new(move |bytes_read| progress_callback(bytes_read))),
        )
        .await
        .map_err(AppError::from)
}

async fn on_this_disk(path: &str) -> Option<Box<dyn fm_core::rpc::ReadStream>> {
    struct FromDisk(std::fs::File);

    #[async_trait::async_trait(?Send)]
    impl fm_core::rpc::ReadStream for FromDisk {
        async fn fill(&mut self, into: &mut [u8]) -> Result<usize, AppError> {
            self.0.read(into).map_err(AppError::from)
        }
    }

    let file = ic_platform::fs_local::open_file(Path::new(path)).ok()?;
    Some(Box::new(FromDisk(file)))
}

pub const COPY_BUFFER_MAX: usize = 256 * 1024;

pub fn buffer_for(size: u64) -> usize {
    if size == 0 {
        return COPY_BUFFER_MAX;
    }
    (size as usize).min(COPY_BUFFER_MAX).max(1)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Poured {
    NoStreams,
    Unread(AppError),
    Cancelled { opened: bool },
    Done(u64),
    Failed(AppError),
}

impl Poured {
    fn after_opening(why: AppError) -> Self {
        match why {
            AppError::Cancelled => Self::Cancelled { opened: true },
            why => Self::Failed(why),
        }
    }
}

fn cut_short(arrived: u64, size: u64) -> AppError {
    AppError::Other(format!("the source ended after {arrived} of {size} bytes"))
}

pub async fn pour(
    from: &Rc<dyn FileSystemRpc>,
    src_path: &str,
    into: &Rc<dyn FileSystemRpc>,
    dest_path: &str,
    size: u64,
    permissions: Option<u32>,
    report: Option<&dyn Fn(u64)>,
    cancellation_flag: &Arc<AtomicBool>,
) -> Poured {
    let held_here = match from.on_disk(src_path.to_string()).await {
        Some(real) => on_this_disk(&real).await,
        None => None,
    };
    let source = match held_here {
        Some(source) => Ok(Some(source)),
        None => from.open_read(src_path.to_string(), Some(size)).await,
    };
    let mut source = match source {
        Ok(Some(source)) => source,
        Ok(None) => return Poured::NoStreams,
        Err(why) => return Poured::Unread(why),
    };
    let mut carrying = vec![0u8; buffer_for(size)];
    let mut got = 0;
    // A phone answers nothing else while a file is read off it, so there the destination opens first.
    let destination_first = on_one_server(from, into);
    if !destination_first {
        got = match source.fill(&mut carrying).await {
            Ok(got) => got,
            Err(AppError::Cancelled) => return Poured::Cancelled { opened: false },
            Err(why) => return Poured::Unread(why),
        };
    }
    if cancellation_flag.load(Ordering::Relaxed) {
        return Poured::Cancelled { opened: false };
    }
    let mut sink = match into
        .open_write(dest_path.to_string(), permissions, Some(size))
        .await
    {
        Ok(Some(sink)) => sink,
        Ok(None) => return Poured::NoStreams,
        Err(why) => return Poured::after_opening(why),
    };
    if destination_first {
        got = match source.fill(&mut carrying).await {
            Ok(got) => got,
            Err(why) => return Poured::after_opening(why),
        };
    }

    let mut moved = 0u64;
    let mut throttle = ThrottleTimer::new();
    while got > 0 {
        if cancellation_flag.load(Ordering::Relaxed) {
            return Poured::Cancelled { opened: true };
        }
        if let Err(e) = sink.put(&carrying[..got]).await {
            return Poured::after_opening(e);
        }
        moved += got as u64;
        if let (Some(report), true) = (report, throttle.ready()) {
            report(moved);
        }
        got = match source.fill(&mut carrying).await {
            Ok(got) => got,
            Err(e) => return Poured::after_opening(e),
        };
    }
    if let Err(e) = sink.finish().await {
        return Poured::after_opening(e);
    }
    if let Some(report) = report {
        report(moved);
    }
    Poured::Done(moved)
}

type Unfinished = (bool, AppError);

async fn carry_whole(
    from: &Rc<dyn FileSystemRpc>,
    item: &TransferItem,
    into: &Rc<dyn FileSystemRpc>,
    dest_path: &str,
    permissions: Option<u32>,
    is_move: bool,
    report: Rc<dyn Fn(u64)>,
    cancellation_flag: &Arc<AtomicBool>,
) -> Result<u64, Unfinished> {
    let reading = throttled(&report, |fetched| fetched / 2);
    let content = read_file_async(from.clone(), item.src_path.clone(), reading)
        .await
        .map_err(|why| (false, why))?;
    let arrived = content.len() as u64;
    if is_move && arrived < item.size {
        return Err((false, cut_short(arrived, item.size)));
    }
    if cancellation_flag.load(Ordering::Relaxed) {
        return Err((false, AppError::Cancelled));
    }
    let writing = throttled(&report, move |stored| arrived / 2 + stored / 2);
    write_file_async(
        into.clone(),
        dest_path.to_string(),
        content,
        permissions,
        writing,
    )
    .await
    .map_err(|why| (true, why))?;
    report(item.size);
    Ok(item.size)
}

fn throttled(report: &Rc<dyn Fn(u64)>, share: impl Fn(u64) -> u64 + 'static) -> Rc<dyn Fn(u64)> {
    let report = report.clone();
    let throttle = std::cell::RefCell::new(ThrottleTimer::new());
    Rc::new(move |bytes| {
        if throttle.borrow_mut().ready() {
            report(share(bytes));
        }
    })
}

pub async fn write_file_async(
    provider: std::rc::Rc<dyn FileSystemRpc>,
    path: String,
    content: Vec<u8>,
    permissions: Option<u32>,
    progress_callback: Rc<dyn Fn(u64)>,
) -> Result<(), AppError> {
    provider
        .write_file(
            path,
            content,
            permissions,
            Some(Box::new(move |bytes_written| {
                progress_callback(bytes_written)
            })),
        )
        .await
        .map_err(AppError::from)
}

pub async fn list_dir_async(
    provider: std::rc::Rc<dyn FileSystemRpc>,
    path: String,
) -> Result<Vec<fm_core::rpc::RemoteFileEntry>, AppError> {
    provider.list_dir(path).await.map_err(AppError::from)
}

pub async fn create_dir_async(
    provider: std::rc::Rc<dyn FileSystemRpc>,
    parent_path: String,
    dir_name: String,
    permissions: Option<u32>,
) -> Result<(), AppError> {
    provider
        .create_directory(parent_path, dir_name, permissions)
        .await
        .map_err(AppError::from)
}

pub async fn scan_items(
    provider: std::rc::Rc<dyn FileSystemRpc>,
    chosen: Vec<RemoteFileEntry>,
    src_parent: String,
    on_update: impl Fn(usize, usize, u64) + 'static,
    cancellation_flag: Arc<AtomicBool>,
) -> Result<Vec<TransferItem>, AppError> {
    let provider_is_local =
        provider.is_local() && !fm_core::plugin_fs::path_crosses_plugin_fs(&src_parent);

    if provider_is_local {
        let cancellation_flag_c = cancellation_flag.clone();

        #[derive(Debug)]
        enum ScanMessage {
            Progress {
                files: usize,
                dirs: usize,
                bytes: u64,
            },
            Done(Vec<TransferItem>),
            Failed(String),
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel(100);

        tokio::task::spawn_blocking(move || {
            struct LocalScanner {
                cancellation_flag: Arc<AtomicBool>,
                tx: tokio::sync::mpsc::Sender<ScanMessage>,
                items: Vec<TransferItem>,
                total_files: usize,
                total_dirs: usize,
                total_bytes: u64,
                throttle: ThrottleTimer,
            }

            impl LocalScanner {
                fn scan(
                    &mut self,
                    src_path: PathBuf,
                    relative_path: String,
                    name: String,
                ) -> Result<(), std::io::Error> {
                    if self.cancellation_flag.load(Ordering::Relaxed) {
                        return Err(std::io::ErrorKind::Interrupted.into());
                    }
                    let item = TransferItem::on_disk(&src_path, relative_path.clone(), name);
                    let is_dir = item.is_dir;
                    self.total_dirs += usize::from(is_dir);
                    self.total_files += usize::from(!is_dir);
                    self.total_bytes += item.size;
                    self.items.push(item);
                    if self.throttle.ready() {
                        let _ = self.tx.blocking_send(ScanMessage::Progress {
                            files: self.total_files,
                            dirs: self.total_dirs,
                            bytes: self.total_bytes,
                        });
                    }
                    if is_dir {
                        for entry in std::fs::read_dir(&src_path)? {
                            let entry = entry?;
                            let name = entry.file_name().to_string_lossy().to_string();
                            self.scan(entry.path(), join_path(&relative_path, &name), name)?;
                        }
                    }
                    Ok(())
                }
            }

            let mut scanner = LocalScanner {
                cancellation_flag: cancellation_flag_c,
                tx,
                items: Vec::new(),
                total_files: 0,
                total_dirs: 0,
                total_bytes: 0,
                throttle: ThrottleTimer::new(),
            };

            let parent = Path::new(&src_parent);
            let scanned = chosen.into_iter().try_for_each(|entry| {
                scanner.scan(parent.join(&entry.name), entry.name.clone(), entry.name)
            });
            if scanner.cancellation_flag.load(Ordering::Relaxed) {
                return;
            }
            let outcome = match scanned {
                Ok(()) => ScanMessage::Done(scanner.items),
                Err(why) => ScanMessage::Failed(why.to_string()),
            };
            let _ = scanner.tx.blocking_send(outcome);
        });

        let mut items = Vec::new();
        while let Some(msg) = rx.recv().await {
            if cancellation_flag.load(Ordering::Relaxed) {
                return Err(AppError::Cancelled);
            }
            match msg {
                ScanMessage::Progress { files, dirs, bytes } => {
                    on_update(files, dirs, bytes);
                }
                ScanMessage::Done(scanned_items) => {
                    items = scanned_items;
                }
                ScanMessage::Failed(why) => return Err(AppError::Other(why)),
            }
        }
        if cancellation_flag.load(Ordering::Relaxed) {
            return Err(AppError::Cancelled);
        }
        Ok(items)
    } else {
        let mut items = Vec::new();
        let mut total_files = 0;
        let mut total_dirs = 0;
        let mut total_bytes = 0;
        let mut throttle = ThrottleTimer::new();

        let mut queue = Vec::new();
        for entry in chosen {
            let item = TransferItem::listed(
                join_path(&src_parent, &entry.name),
                entry.name.clone(),
                entry,
            );
            if item.is_dir {
                queue.push(item);
            } else {
                total_files += 1;
                total_bytes += item.size;
                items.push(item);
            }
        }
        on_update(total_files, total_dirs, total_bytes);

        while let Some(folder) = queue.pop() {
            if cancellation_flag.load(Ordering::Relaxed) {
                return Err(AppError::Cancelled);
            }
            total_dirs += 1;

            if throttle.ready() {
                on_update(total_files, total_dirs, total_bytes);
            }

            let (src_dir, rel_dir) = (folder.src_path.clone(), folder.relative_path.clone());
            items.push(folder);

            for entry in list_dir_async(provider.clone(), src_dir.clone()).await? {
                let item = TransferItem::listed(
                    join_path(&src_dir, &entry.name),
                    format!("{}/{}", rel_dir, entry.name),
                    entry,
                );
                if item.is_dir {
                    queue.push(item);
                } else {
                    total_files += 1;
                    total_bytes += item.size;

                    if throttle.ready() {
                        on_update(total_files, total_dirs, total_bytes);
                    }

                    items.push(item);
                }
            }
        }
        on_update(total_files, total_dirs, total_bytes);
        Ok(items)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClashKind {
    ReplacesFile { size: u64 },
    FileOverFolder,
    FolderOverFile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clash {
    pub relative_path: String,
    pub kind: ClashKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unchecked {
    Failed(AppError),
    Unreadable { folder: String, why: AppError },
}

impl From<AppError> for Unchecked {
    fn from(why: AppError) -> Self {
        Self::Failed(why)
    }
}

#[cfg(windows)]
const SEPARATORS: &[char] = &['/', '\\'];
#[cfg(not(windows))]
const SEPARATORS: &[char] = &['/'];

fn parent_and_name(relative_path: &str) -> (&str, &str) {
    relative_path
        .rsplit_once(SEPARATORS)
        .unwrap_or(("", relative_path))
}

fn and_above(relative_path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(relative_path), |at| {
        (!at.is_empty()).then(|| parent_and_name(at).0)
    })
}

fn held_by(relative_path: &str) -> impl Iterator<Item = &str> {
    and_above(relative_path).skip(1).filter(|at| !at.is_empty())
}

pub fn top_level_of(relative_path: &str) -> &str {
    relative_path
        .split(SEPARATORS)
        .next()
        .unwrap_or(relative_path)
}

fn folder_above(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.trim_end_matches(SEPARATORS);
    let (above, own) = trimmed.rsplit_once(SEPARATORS)?;
    if own == "." || own == ".." {
        return None;
    }
    if above.is_empty() || above.ends_with(':') {
        return Some((&trimmed[..=above.len()], own));
    }
    Some((above, own))
}

fn matching<'a>(
    entries: &'a [fm_core::rpc::RemoteFileEntry],
    name: &str,
    by: Comparison,
) -> Option<&'a fm_core::rpc::RemoteFileEntry> {
    let name = folded(name, by);
    entries.iter().find(|entry| folded(&entry.name, by) == name)
}

struct Listing {
    path: String,
    by: Comparison,
    entries: std::collections::HashMap<String, fm_core::rpc::RemoteFileEntry>,
}

impl Listing {
    fn of(path: String, entries: Vec<fm_core::rpc::RemoteFileEntry>, by: Comparison) -> Self {
        let entries = entries
            .into_iter()
            .map(|entry| (folded(&entry.name, by).into_owned(), entry))
            .collect();
        Self { path, by, entries }
    }

    fn find(&self, name: &str) -> Option<&fm_core::rpc::RemoteFileEntry> {
        self.entries.get(folded(name, self.by).as_ref())
    }
}

async fn listing_of(
    dest: &Rc<dyn FileSystemRpc>,
    path: String,
    shown_as_folder: bool,
    cancellation_flag: &Arc<AtomicBool>,
) -> Result<Option<Listing>, AppError> {
    if cancellation_flag.load(Ordering::Relaxed) {
        return Err(AppError::Cancelled);
    }
    match dest.list_dir(path.clone()).await {
        Ok(entries) => Ok(Some(Listing::of(path, entries, dest.name_comparison()))),
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(why) if shown_as_folder => Err(AppError::Other(format!("{path}: {why}"))),
        Err(_) => Ok(None),
    }
}

async fn listed_or_why(
    dest: &Rc<dyn FileSystemRpc>,
    path: &str,
    cancellation_flag: &Arc<AtomicBool>,
) -> Result<Result<Vec<fm_core::rpc::RemoteFileEntry>, AppError>, AppError> {
    if cancellation_flag.load(Ordering::Relaxed) {
        return Err(AppError::Cancelled);
    }
    match dest.list_dir(path.to_string()).await {
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        listed => Ok(listed),
    }
}

async fn root_listing(
    dest: &Rc<dyn FileSystemRpc>,
    dest_parent: &str,
    cancellation_flag: &Arc<AtomicBool>,
) -> Result<Option<Listing>, Unchecked> {
    let by = dest.name_comparison();
    let first = match listed_or_why(dest, dest_parent, cancellation_flag).await? {
        Ok(entries) => return Ok(Some(Listing::of(dest_parent.to_string(), entries, by))),
        Err(why) => why,
    };
    let (mut unread, mut why) = (dest_parent, first.clone());
    while let Some((above, own)) = folder_above(unread) {
        match listed_or_why(dest, above, cancellation_flag).await? {
            Ok(entries) if matching(&entries, own, by).is_none() => return Ok(None),
            Ok(_) => {
                return Err(Unchecked::Unreadable {
                    folder: unread.to_string(),
                    why,
                })
            }
            Err(next) => (unread, why) = (above, next),
        }
    }
    Err(Unchecked::Unreadable {
        folder: dest_parent.to_string(),
        why: first,
    })
}

pub async fn find_clashes(
    dest: Rc<dyn FileSystemRpc>,
    items: &[TransferItem],
    dest_parent: &str,
    cancellation_flag: &Arc<AtomicBool>,
) -> Result<Vec<Clash>, Unchecked> {
    let by = dest.name_comparison();
    let mut listed: std::collections::HashMap<&str, Option<Listing>> =
        std::collections::HashMap::new();
    let mut landing: std::collections::HashMap<String, &TransferItem> =
        std::collections::HashMap::new();
    let mut clashes = Vec::new();
    for item in items {
        let (folder, name) = parent_and_name(&item.relative_path);
        let unlisted: Vec<&str> = and_above(folder)
            .take_while(|dir| !listed.contains_key(dir))
            .collect();
        for dir in unlisted.into_iter().rev() {
            let listing = if dir.is_empty() {
                root_listing(&dest, dest_parent, cancellation_flag).await?
            } else {
                let (above, own) = parent_and_name(dir);
                let found = listed
                    .get(above)
                    .and_then(Option::as_ref)
                    .and_then(|there| {
                        there
                            .find(own)
                            .map(|entry| (join_path(&there.path, &entry.name), entry.is_dir))
                    });
                match found {
                    Some((path, is_dir)) => {
                        listing_of(&dest, path, is_dir, cancellation_flag).await?
                    }
                    None => None,
                }
            };
            listed.insert(dir, listing);
        }
        let key = folded(&item.relative_path, by);
        let kind = match landing.get(key.as_ref()) {
            Some(earlier) => match (item.is_dir, earlier.is_dir) {
                (true, true) => None,
                (true, false) => Some(ClashKind::FolderOverFile),
                (false, true) => Some(ClashKind::FileOverFolder),
                (false, false) => Some(ClashKind::ReplacesFile { size: earlier.size }),
            },
            None => 'there: {
                let Some(Some(there)) = listed.get(folder) else {
                    break 'there None;
                };
                let Some((is_dir, size, path)) = there.find(name).map(|entry| {
                    (
                        entry.is_dir,
                        entry.size,
                        join_path(&there.path, &entry.name),
                    )
                }) else {
                    break 'there None;
                };
                match (item.is_dir, is_dir) {
                    (true, true) => None,
                    (true, false) => {
                        if !listed.contains_key(item.relative_path.as_str()) {
                            let inside = listing_of(&dest, path, false, cancellation_flag).await?;
                            listed.insert(item.relative_path.as_str(), inside);
                        }
                        match listed.get(item.relative_path.as_str()) {
                            Some(Some(_)) => None,
                            _ => Some(ClashKind::FolderOverFile),
                        }
                    }
                    (false, true) => Some(ClashKind::FileOverFolder),
                    (false, false) => Some(ClashKind::ReplacesFile { size }),
                }
            }
        };
        let lands = !matches!(
            kind,
            Some(ClashKind::FileOverFolder | ClashKind::FolderOverFile)
        );
        if lands {
            landing.insert(key.into_owned(), item);
        }
        if let Some(kind) = kind {
            clashes.push(Clash {
                relative_path: item.relative_path.clone(),
                kind,
            });
        }
    }
    Ok(clashes)
}

pub fn skip_clashes(items: &mut Vec<TransferItem>, skipped: &[Clash]) {
    let left_out: std::collections::HashSet<&str> = skipped
        .iter()
        .map(|clash| clash.relative_path.as_str())
        .collect();
    let holding: std::collections::HashSet<&str> = left_out
        .iter()
        .flat_map(|path| and_above(path).skip(1))
        .collect();
    items.retain(|item| {
        !holding.contains(item.relative_path.as_str())
            && !and_above(&item.relative_path).any(|at| left_out.contains(at))
    });
}

fn refusal(item: &TransferItem) -> Option<AppError> {
    std::iter::once(item.name.as_str())
        .chain(item.relative_path.split(SEPARATORS))
        .find_map(|part| fm_core::names::one_component(part).err())
}

pub fn refused_names(dest: &Rc<dyn FileSystemRpc>, items: &[TransferItem]) -> Vec<String> {
    if !dest.is_local() {
        return Vec::new();
    }
    let refused: std::collections::HashSet<&str> = items
        .iter()
        .filter(|item| refusal(item).is_some())
        .map(|item| item.relative_path.as_str())
        .collect();
    items
        .iter()
        .map(|item| item.relative_path.as_str())
        .filter(|path| refused.contains(path) && !held_by(path).any(|at| refused.contains(at)))
        .map(str::to_string)
        .collect()
}

pub fn skip_refused(items: &mut Vec<TransferItem>, refused: &[String]) {
    let left_out: std::collections::HashSet<&str> = refused.iter().map(String::as_str).collect();
    items.retain(|item| {
        !left_out.contains(item.relative_path.as_str())
            && !held_by(&item.relative_path).any(|at| left_out.contains(at))
    });
}

#[cfg(unix)]
fn identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn one_link(one: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let entry = |link: &Path| {
        let own = std::fs::symlink_metadata(link).ok()?;
        Some((own.dev(), own.ino()))
    };
    entry(one).is_some_and(|one| entry(other) == Some(one))
}

#[cfg(windows)]
fn identity(path: &std::path::Path) -> Option<same_file::Handle> {
    same_file::Handle::from_path(path).ok()
}

#[cfg(not(any(unix, windows)))]
fn identity(_path: &std::path::Path) -> Option<()> {
    None
}

fn same_file_on_disk(src_path: &str, dest_path: &str) -> bool {
    let (src, dest) = (
        std::path::Path::new(src_path),
        std::path::Path::new(dest_path),
    );
    if src == dest {
        return true;
    }
    #[cfg(unix)]
    if src.is_symlink() && dest.is_symlink() {
        return one_link(src, dest);
    }
    match (identity(src), identity(dest)) {
        (Some(src), Some(dest)) => src == dest,
        _ => std::fs::canonicalize(dest)
            .is_ok_and(|dest| std::fs::canonicalize(src).is_ok_and(|src| src == dest)),
    }
}

fn steps(path: &str) -> Vec<&str> {
    let mut kept = Vec::new();
    for step in path.split(SEPARATORS) {
        match step {
            "" | "." => {}
            ".." => {
                kept.pop();
            }
            step => kept.push(step),
        }
    }
    kept
}

fn within(folder: &str, path: &str) -> bool {
    steps(path).starts_with(&steps(folder))
}

fn real_path(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let parts: Vec<Component> = path.components().collect();
    (0..=parts.len()).rev().find_map(|kept| {
        let real =
            std::fs::canonicalize(parts[..kept].iter().collect::<std::path::PathBuf>()).ok()?;
        Some(parts[kept..].iter().fold(real, |mut real, part| {
            match part {
                Component::ParentDir => {
                    real.pop();
                }
                Component::Normal(name) => real.push(name),
                _ => {}
            }
            real
        }))
    })
}

fn inside_on_disk(folder: &str, dest: &str) -> bool {
    let Some(dest) = real_path(std::path::Path::new(dest)) else {
        return false;
    };
    if std::fs::canonicalize(folder).is_ok_and(|folder| dest.starts_with(folder)) {
        return true;
    }
    identity(std::path::Path::new(folder)).is_some_and(|folder| {
        dest.ancestors()
            .any(|up| identity(up).is_some_and(|up| up == folder))
    })
}

fn one_filesystem(src: &Rc<dyn FileSystemRpc>, dest: &Rc<dyn FileSystemRpc>) -> bool {
    if Rc::ptr_eq(src, dest) {
        return true;
    }
    let fs_id = src.fs_id();
    (!fs_id.is_empty() && fs_id == dest.fs_id())
        || (src.connection_id().is_some() && src.connection_id() == dest.connection_id())
}

fn on_one_server(src: &Rc<dyn FileSystemRpc>, dest: &Rc<dyn FileSystemRpc>) -> bool {
    let (src_id, dest_id) = (src.fs_id(), dest.fs_id());
    dest.runs_off_thread() && src_id.split('/').next() == dest_id.split('/').next()
}

fn mount_point_in(src: &Rc<dyn FileSystemRpc>, dest: &Rc<dyn FileSystemRpc>) -> Option<String> {
    let holding = src.fs_id();
    if holding.is_empty() {
        return None;
    }
    dest.fs_id()
        .strip_prefix(&holding)?
        .strip_prefix('/')
        .map(str::to_string)
}

pub fn mounted_twice(src: &Rc<dyn FileSystemRpc>, dest: &Rc<dyn FileSystemRpc>) -> bool {
    if Rc::ptr_eq(src, dest) || src.plugin_scope().is_none() || dest.plugin_scope().is_none() {
        return false;
    }
    let fs_id = src.fs_id();
    if fs_id.is_empty() || fs_id != dest.fs_id() {
        return false;
    }
    !matches!(
        (src.plugin_mount(), dest.plugin_mount()),
        (Some(one), Some(other)) if one == other
    )
}

fn tops(items: &[TransferItem]) -> impl Iterator<Item = &TransferItem> {
    let folders: std::collections::HashSet<&str> = items
        .iter()
        .filter(|item| item.is_dir)
        .map(|item| item.relative_path.as_str())
        .collect();
    items
        .iter()
        .filter(move |item| !folders.contains(parent_and_name(&item.relative_path).0))
}

fn roots(items: &[TransferItem]) -> impl Iterator<Item = &TransferItem> {
    tops(items).filter(|item| item.is_dir)
}

async fn on_disk_path(provider: &Rc<dyn FileSystemRpc>, path: &str) -> Option<String> {
    if provider.is_local() {
        return Some(path.to_string());
    }
    provider.on_disk(path.to_string()).await
}

pub async fn into_itself(
    src_provider: &Rc<dyn FileSystemRpc>,
    dest_provider: &Rc<dyn FileSystemRpc>,
    items: &[TransferItem],
    dest_parent: &str,
) -> Option<(String, String)> {
    let one_filesystem = one_filesystem(src_provider, dest_provider);
    let mount_point = mount_point_in(src_provider, dest_provider);
    let dest_on_disk = on_disk_path(dest_provider, dest_parent).await;
    for item in tops(items) {
        let on_one_filesystem = match (
            on_disk_path(src_provider, &item.src_path).await,
            &dest_on_disk,
        ) {
            (Some(held), Some(dest)) => {
                let link_to_folder = !item.is_dir && Path::new(&held).is_dir();
                !link_to_folder && inside_on_disk(&held, dest)
            }
            _ => one_filesystem && within(&item.src_path, dest_parent),
        };
        let in_a_mount_of_it = mount_point
            .as_deref()
            .is_some_and(|at| within(&item.src_path, dest_parent) || within(&item.src_path, at));
        if on_one_filesystem || in_a_mount_of_it {
            return Some((item.src_path.clone(), dest_parent.to_string()));
        }
    }
    None
}

pub fn is_the_same_entry(
    src_provider: &Rc<dyn FileSystemRpc>,
    src_path: &str,
    dest_provider: &Rc<dyn FileSystemRpc>,
    dest_path: &str,
) -> bool {
    if src_provider.is_local() && dest_provider.is_local() {
        return same_file_on_disk(src_path, dest_path);
    }
    one_filesystem(src_provider, dest_provider) && steps(src_path) == steps(dest_path)
}

pub fn leave_out_items_onto_themselves(
    src_provider: &Rc<dyn FileSystemRpc>,
    dest_provider: &Rc<dyn FileSystemRpc>,
    dest_parent: &str,
    items: &mut Vec<TransferItem>,
) {
    let themselves: std::collections::HashSet<String> = items
        .iter()
        .filter(|item| top_level_of(&item.relative_path) == item.relative_path)
        .filter(|item| {
            is_the_same_entry(
                src_provider,
                &item.src_path,
                dest_provider,
                &join_path(dest_parent, &item.relative_path),
            )
        })
        .map(|item| item.relative_path.clone())
        .collect();
    items.retain(|item| !themselves.contains(top_level_of(&item.relative_path)));
}

pub fn move_by_rename(items: &mut Vec<TransferItem>, dest_parent: &str, skipped: &[String]) {
    if roots(items).any(|item| inside_on_disk(&item.src_path, dest_parent)) {
        return;
    }
    let _ = std::fs::create_dir_all(dest_parent);
    let holding: std::collections::HashSet<&str> =
        skipped.iter().map(|path| top_level_of(path)).collect();
    let mut moved = std::collections::HashSet::new();
    for item in items.iter() {
        if top_level_of(&item.relative_path) == item.relative_path
            && !holding.contains(item.relative_path.as_str())
            && std::fs::rename(
                &item.src_path,
                std::path::Path::new(dest_parent).join(&item.relative_path),
            )
            .is_ok()
        {
            moved.insert(item.relative_path.clone());
        }
    }
    items.retain(|item| !moved.contains(top_level_of(&item.relative_path)));
}

async fn same_entry(
    one_filesystem: bool,
    src: &Rc<dyn FileSystemRpc>,
    src_path: &str,
    dest: &Rc<dyn FileSystemRpc>,
    dest_path: &str,
) -> bool {
    if one_filesystem && steps(src_path) == steps(dest_path) {
        return true;
    }
    let Some(into) = on_disk_path(dest, dest_path).await else {
        return false;
    };
    on_disk_path(src, src_path)
        .await
        .is_some_and(|from| same_file_on_disk(&from, &into))
}

enum Before {
    Unknown,
    Absent,
    Was(fm_core::rpc::RemoteFileEntry),
}

async fn remove_if_changed(
    dest: &Rc<dyn FileSystemRpc>,
    folder: &str,
    name: &str,
    path: &str,
    before: &Before,
) {
    if matches!(before, Before::Unknown) {
        return;
    }
    let Ok(entries) = dest.list_dir(folder.to_string()).await else {
        return;
    };
    let Some(now) = matching(&entries, name, dest.name_comparison()).filter(|entry| !entry.is_dir)
    else {
        return;
    };
    let changed = match before {
        Before::Was(was) => was.is_dir || was.size != now.size || was.modified != now.modified,
        _ => true,
    };
    if changed {
        dest.delete_entries(vec![path.to_string()]).await.ok();
    }
}

#[derive(Default)]
struct DestFolders {
    made: std::collections::HashSet<String>,
    listed: std::collections::HashMap<String, Option<Listing>>,
    unsettled: Vec<NewFolder>,
}

impl DestFolders {
    async fn listing(&mut self, dest: &Rc<dyn FileSystemRpc>, folder: &str) -> Option<&Listing> {
        if !self.listed.contains_key(folder) {
            let listing =
                dest.list_dir(folder.to_string()).await.ok().map(|entries| {
                    Listing::of(folder.to_string(), entries, dest.name_comparison())
                });
            self.listed.insert(folder.to_string(), listing);
        }
        self.listed.get(folder).and_then(Option::as_ref)
    }

    async fn before(&mut self, dest: &Rc<dyn FileSystemRpc>, folder: &str, name: &str) -> Before {
        if self.made.contains(folder) {
            return Before::Absent;
        }
        if let Some(listing) = self.listing(dest, folder).await {
            return listing
                .find(name)
                .cloned()
                .map_or(Before::Absent, Before::Was);
        }
        let Some((above, own)) = folder_above(folder) else {
            return Before::Unknown;
        };
        match self.listing(dest, above).await {
            Some(listing) if listing.find(own).is_none() => Before::Absent,
            _ => Before::Unknown,
        }
    }

    async fn make(
        &mut self,
        dest: &Rc<dyn FileSystemRpc>,
        parent: &str,
        name: &str,
        permissions: Option<u32>,
        modified: Option<SystemTime>,
    ) -> Result<(), AppError> {
        let path = join_path(parent, name);
        let seen = if self.made.contains(parent) {
            None
        } else {
            self.listing(dest, parent)
                .await
                .and_then(|listing| listing.find(name))
                .map(|entry| entry.is_dir)
        };
        if let Some(is_dir) = seen {
            if is_dir || dest.list_dir(path.clone()).await.is_ok() {
                return Ok(());
            }
        }
        let while_filled = NewFolder::mode_while_filled(permissions);
        let created = dest
            .create_directory(parent.to_string(), name.to_string(), while_filled)
            .await;
        if created.is_ok() {
            self.made.insert(path.clone());
            self.unsettled
                .push(NewFolder::new(path, permissions, modified));
            return created;
        }
        let entries = dest.list_dir(parent.to_string()).await.unwrap_or_default();
        let Some(entry) = matching(&entries, name, dest.name_comparison()) else {
            return created;
        };
        if entry.is_dir || dest.list_dir(join_path(parent, &entry.name)).await.is_ok() {
            return Ok(());
        }
        created
    }
}

async fn settle(folders: Vec<NewFolder>, dest: &Rc<dyn FileSystemRpc>) -> Result<(), AppError> {
    if dest.is_local() {
        return tokio::task::spawn_blocking(move || on_this_disk::settle(&folders))
            .await
            .map_err(|e| AppError::Other(format!("folder task: {e}")));
    }
    for folder in folders.into_iter().rev() {
        if let Some(mode) = folder.mode_once_filled() {
            dest.set_permissions(folder.path, mode).await.ok();
        }
    }
    Ok(())
}

async fn folders_with_newcomers(
    src: &Rc<dyn FileSystemRpc>,
    items: &[TransferItem],
    cancellation_flag: &Arc<AtomicBool>,
) -> Result<std::collections::HashSet<String>, AppError> {
    let known: std::collections::HashSet<&str> =
        items.iter().map(|item| item.src_path.as_str()).collect();
    let mut kept = std::collections::HashSet::new();
    for item in items.iter().filter(|item| item.is_dir) {
        if cancellation_flag.load(Ordering::Relaxed) {
            return Err(AppError::Cancelled);
        }
        let all_known = match src.list_dir(item.src_path.clone()).await {
            Ok(entries) => entries
                .iter()
                .all(|entry| known.contains(join_path(&item.src_path, &entry.name).as_str())),
            Err(AppError::Cancelled) => return Err(AppError::Cancelled),
            Err(_) => false,
        };
        if !all_known {
            kept.extend(and_above(&item.relative_path).map(str::to_string));
        }
    }
    Ok(kept)
}

async fn remove_emptied_folders(folders: Vec<String>) -> Result<(), AppError> {
    tokio::task::spawn_blocking(move || {
        for folder in folders {
            match std::fs::remove_dir(&folder) {
                Err(e) if e.kind() != std::io::ErrorKind::DirectoryNotEmpty => {
                    return Err(AppError::Other(format!("{folder}: {e}")))
                }
                _ => {}
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| AppError::Other(format!("remove task: {e}")))?
}

async fn refuse_impossible(
    src: &Rc<dyn FileSystemRpc>,
    dest: &Rc<dyn FileSystemRpc>,
    items: &[TransferItem],
    dest_parent: &str,
) -> Result<(), AppError> {
    if let Some((folder, into)) = into_itself(src, dest, items, dest_parent).await {
        return Err(AppError::Other(format!(
            "{into} is inside {folder}: nothing can go into itself"
        )));
    }
    if mounted_twice(src, dest) {
        return Err(AppError::Other(format!(
            "{dest_parent} is in a file the other side has open separately: \
             moving or copying between two openings of one file would lose files"
        )));
    }
    Ok(())
}

pub async fn execute_transfer(
    src_provider: std::rc::Rc<dyn FileSystemRpc>,
    dest_provider: std::rc::Rc<dyn FileSystemRpc>,
    items: Vec<TransferItem>,
    mut skipped: Vec<String>,
    dest_parent: String,
    is_move: bool,
    progress_tx: std::sync::mpsc::Sender<CopyMessage>,
    error_tx: tokio::sync::mpsc::UnboundedSender<ErrorRequest>,
    cancellation_flag: Arc<AtomicBool>,
) -> Result<(), AppError> {
    refuse_impossible(&src_provider, &dest_provider, &items, &dest_parent).await?;
    let src_is_local = src_provider.is_local() && !items.is_empty();
    let dest_is_local = dest_provider.is_local();
    let same_filesystem = !src_is_local
        && !dest_is_local
        && src_provider.connection_id().is_some()
        && src_provider.connection_id() == dest_provider.connection_id();

    if src_is_local && dest_is_local {
        let (items, dest_parent) = (items.clone(), dest_parent.clone());
        let (progress, errors) = (progress_tx.clone(), error_tx.clone());
        let stop = cancellation_flag.clone();
        let carried = tokio::task::spawn_blocking(move || {
            on_this_disk::carry(&items, &dest_parent, is_move, progress, errors, stop)
        })
        .await
        .map_err(|e| AppError::Other(format!("Blocking task panicked: {}", e)))??;
        skipped.extend(carried);
    } else {
        let mut overall_copied_bytes = 0u64;
        let one_filesystem = one_filesystem(&src_provider, &dest_provider);
        let mut folders = DestFolders::default();
        let mut refused: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for item in items.iter() {
            if dest_is_local {
                let refusal = refusal(item);
                let inside_refused =
                    held_by(&item.relative_path).any(|above| refused.contains(above));
                if let (Some(why), false) = (&refusal, inside_refused) {
                    loop {
                        if cancellation_flag.load(Ordering::Relaxed) {
                            return Err(AppError::Cancelled);
                        }
                        match request_error_decision_async(&error_tx, &item.name, why.to_string())
                            .await
                        {
                            ErrorAction::Retry => continue,
                            ErrorAction::Skip => break,
                            ErrorAction::Abort => return Err(AppError::Cancelled),
                        }
                    }
                }
                if refusal.is_some() || inside_refused {
                    skipped.push(item.relative_path.clone());
                    if item.is_dir {
                        refused.insert(&item.relative_path);
                    } else {
                        let _ = progress_tx.send(CopyMessage::FileSkipped);
                    }
                    continue;
                }
            }
            let permissions = match item.permissions {
                Some(mode) if !src_is_local => Some(mode & !SETID_BITS),
                kept => kept,
            };
            let dest_path = join_path(&dest_parent, &item.relative_path);
            let (folder, name) = parent_and_name(&item.relative_path);
            let dest_folder = if folder.is_empty() {
                dest_parent.clone()
            } else {
                join_path(&dest_parent, folder)
            };
            let mut before = Before::Unknown;
            let mut looked = false;
            loop {
                if cancellation_flag.load(Ordering::Relaxed) {
                    return Err(AppError::Cancelled);
                }
                if same_entry(
                    one_filesystem,
                    &src_provider,
                    &item.src_path,
                    &dest_provider,
                    &dest_path,
                )
                .await
                {
                    skipped.push(item.relative_path.clone());
                    if !item.is_dir {
                        let _ = progress_tx.send(CopyMessage::FileSkipped);
                    }
                    break;
                }
                if !item.is_dir && !looked {
                    before = folders.before(&dest_provider, &dest_folder, name).await;
                    looked = true;
                }

                let mut written = false;
                let attempt: Result<(), AppError> = if item.is_dir {
                    folders
                        .make(
                            &dest_provider,
                            &dest_folder,
                            &item.name,
                            permissions,
                            item.modified,
                        )
                        .await
                } else {
                    let _ = progress_tx.send(CopyMessage::FileStart {
                        name: item.name.clone(),
                        size: item.size,
                    });

                    if same_filesystem
                        && src_provider
                            .copy_within(item.src_path.clone(), dest_path.clone())
                            .await
                    {
                        let _ = progress_tx.send(CopyMessage::Progress {
                            file_bytes: item.size,
                            total_bytes_copied: overall_copied_bytes + item.size,
                        });
                        overall_copied_bytes += item.size;
                        let _ = progress_tx.send(CopyMessage::FileDone);
                        break;
                    }

                    let report: Rc<dyn Fn(u64)> = {
                        let (progress_tx, base) = (progress_tx.clone(), overall_copied_bytes);
                        Rc::new(move |moved| {
                            let _ = progress_tx.send(CopyMessage::Progress {
                                file_bytes: moved,
                                total_bytes_copied: base + moved,
                            });
                        })
                    };
                    let poured = pour(
                        &src_provider,
                        &item.src_path,
                        &dest_provider,
                        &dest_path,
                        item.size,
                        permissions,
                        Some(report.as_ref()),
                        &cancellation_flag,
                    )
                    .await;
                    let carried = match poured {
                        Poured::NoStreams => {
                            carry_whole(
                                &src_provider,
                                item,
                                &dest_provider,
                                &dest_path,
                                permissions,
                                is_move,
                                report,
                                &cancellation_flag,
                            )
                            .await
                        }
                        Poured::Done(moved) if is_move && moved < item.size => {
                            Err((true, cut_short(moved, item.size)))
                        }
                        Poured::Done(moved) => Ok(moved),
                        Poured::Failed(why) => Err((true, why)),
                        Poured::Unread(why) => Err((false, why)),
                        Poured::Cancelled { opened } => Err((opened, AppError::Cancelled)),
                    };
                    match carried {
                        Ok(moved) => {
                            if dest_is_local {
                                on_this_disk::set_modified(Path::new(&dest_path), item.modified);
                            }
                            overall_copied_bytes += moved;
                            let _ = progress_tx.send(CopyMessage::FileDone);
                            Ok(())
                        }
                        Err((opened, why)) => {
                            written = opened;
                            Err(why)
                        }
                    }
                };

                let action = match attempt {
                    Ok(()) => break,
                    Err(AppError::Cancelled) => ErrorAction::Abort,
                    Err(why) => {
                        request_error_decision_async(&error_tx, &item.name, why.to_string()).await
                    }
                };
                if action == ErrorAction::Retry {
                    continue;
                }
                if written {
                    remove_if_changed(&dest_provider, &dest_folder, name, &dest_path, &before)
                        .await;
                }
                if action == ErrorAction::Abort {
                    return Err(AppError::Cancelled);
                }
                skipped.push(item.relative_path.clone());
                if !item.is_dir {
                    let _ = progress_tx.send(CopyMessage::FileSkipped);
                }
                break;
            }
        }
        settle(folders.unsettled, &dest_provider).await?;
    }

    if is_move {
        let left_out: std::collections::HashSet<&str> =
            skipped.iter().map(String::as_str).collect();
        let holding: std::collections::HashSet<&str> = skipped
            .iter()
            .flat_map(|path| and_above(path).skip(1))
            .collect();
        let newcomers = if src_is_local {
            std::collections::HashSet::new()
        } else {
            folders_with_newcomers(&src_provider, &items, &cancellation_flag).await?
        };
        let mut paths_to_delete = Vec::new();
        let mut local_folders = Vec::new();
        for item in items.iter().rev() {
            if cancellation_flag.load(Ordering::Relaxed) {
                return Err(AppError::Cancelled);
            }
            let rel = item.relative_path.as_str();
            if left_out.contains(rel)
                || (item.is_dir && (holding.contains(rel) || newcomers.contains(rel)))
            {
                continue;
            }
            if src_is_local && item.is_dir {
                local_folders.push(item.src_path.clone());
            } else {
                paths_to_delete.push(item.src_path.clone());
            }
        }

        if !paths_to_delete.is_empty() {
            src_provider
                .delete_entries(paths_to_delete)
                .await
                .map_err(AppError::from)?;
        }
        remove_emptied_folders(local_folders).await?;
    }

    Ok(())
}

pub type ProviderFactory = Box<dyn FnOnce() -> Rc<dyn FileSystemRpc> + Send>;

#[allow(clippy::too_many_arguments)]
pub async fn execute_transfer_offthread(
    src_factory: ProviderFactory,
    dest_factory: ProviderFactory,
    items: Vec<TransferItem>,
    skipped: Vec<String>,
    dest_parent: String,
    is_move: bool,
    progress_tx: std::sync::mpsc::Sender<CopyMessage>,
    error_tx: tokio::sync::mpsc::UnboundedSender<ErrorRequest>,
    cancellation_flag: Arc<AtomicBool>,
) -> Result<(), AppError> {
    let handle = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| AppError::Other(format!("transfer runtime: {e}")))?;
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let src_provider = src_factory();
            let dest_provider = dest_factory();
            execute_transfer(
                src_provider,
                dest_provider,
                items,
                skipped,
                dest_parent,
                is_move,
                progress_tx,
                error_tx,
                cancellation_flag,
            )
            .await
        })
    });
    handle
        .await
        .map_err(|e| AppError::Other(format!("transfer task: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::Write;

    fn item(src: &str, rel: &str, name: &str, is_dir: bool) -> TransferItem {
        TransferItem {
            src_path: src.to_string(),
            relative_path: rel.to_string(),
            name: name.to_string(),
            is_dir,
            size: 0,
            permissions: None,
            modified: None,
        }
    }

    struct Outcome {
        result: Result<(), AppError>,
        said: Vec<CopyMessage>,
    }

    impl Outcome {
        fn files_done(&self) -> usize {
            self.said
                .iter()
                .filter(|m| matches!(m, CopyMessage::FileDone))
                .count()
        }

        fn files_skipped(&self) -> usize {
            self.said
                .iter()
                .filter(|m| matches!(m, CopyMessage::FileSkipped))
                .count()
        }

        fn started(&self) -> Vec<String> {
            self.said
                .iter()
                .filter_map(|m| match m {
                    CopyMessage::FileStart { name, .. } => Some(name.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    fn file(name: &str, size: u64) -> TransferItem {
        TransferItem {
            src_path: format!("/from/{name}"),
            relative_path: name.to_string(),
            name: name.to_string(),
            is_dir: false,
            size,
            permissions: None,
            modified: None,
        }
    }

    fn folder(name: &str) -> TransferItem {
        TransferItem {
            src_path: format!("/from/{name}"),
            relative_path: name.to_string(),
            name: name.to_string(),
            is_dir: true,
            size: 0,
            permissions: None,
            modified: None,
        }
    }

    fn copying(
        from: Rc<dyn FileSystemRpc>,
        into: Rc<dyn FileSystemRpc>,
        items: Vec<TransferItem>,
        is_move: bool,
        answer: ErrorAction,
        cancellation_flag: Arc<AtomicBool>,
    ) -> Outcome {
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        let (error_tx, mut error_rx) = tokio::sync::mpsc::unbounded_channel::<ErrorRequest>();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        let result = local.block_on(&rt, async move {
            let answering = tokio::task::spawn_local(async move {
                while let Some(asked) = error_rx.recv().await {
                    let _ = asked.reply.send(answer);
                }
            });
            let outcome = execute_transfer(
                from,
                into,
                items,
                Vec::new(),
                "/to".to_string(),
                is_move,
                progress_tx,
                error_tx,
                cancellation_flag,
            )
            .await;
            answering.abort();
            outcome
        });
        Outcome {
            result,
            said: progress_rx.into_iter().collect(),
        }
    }

    #[derive(Default)]
    struct Told {
        files: RefCell<std::collections::HashMap<String, Vec<u8>>>,
        read_fails: RefCell<std::collections::HashMap<String, usize>>,
        write_fails: RefCell<std::collections::HashMap<String, usize>>,
        deleted: RefCell<Vec<String>>,
        delete_fails: Cell<bool>,
        made: RefCell<Vec<String>>,
    }

    impl Told {
        fn holding(files: &[(&str, &[u8])]) -> Rc<Self> {
            let told = Self::default();
            for (path, body) in files {
                told.files
                    .borrow_mut()
                    .insert((*path).to_string(), body.to_vec());
            }
            Rc::new(told)
        }

        fn empty() -> Rc<Self> {
            Rc::new(Self::default())
        }

        fn fail_reading(self: &Rc<Self>, path: &str, times: usize) {
            self.read_fails.borrow_mut().insert(path.to_string(), times);
        }

        fn fail_writing(self: &Rc<Self>, path: &str, times: usize) {
            self.write_fails
                .borrow_mut()
                .insert(path.to_string(), times);
        }

        fn owes(slot: &RefCell<std::collections::HashMap<String, usize>>, path: &str) -> bool {
            let mut owed = slot.borrow_mut();
            match owed.get_mut(path) {
                Some(0) | None => false,
                Some(left) => {
                    *left -= 1;
                    true
                }
            }
        }

        fn landed(&self, path: &str) -> Option<Vec<u8>> {
            self.files.borrow().get(path).cloned()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for Told {
        async fn read_file(
            &self,
            path: String,
            progress_callback: Option<Box<dyn Fn(u64) + 'static>>,
        ) -> Result<Vec<u8>, AppError> {
            if Self::owes(&self.read_fails, &path) {
                return Err(AppError::Other(format!("told to fail reading {path}")));
            }
            let body = self
                .files
                .borrow()
                .get(&path)
                .cloned()
                .ok_or_else(|| AppError::Other(format!("no such file {path}")))?;
            if let Some(cb) = progress_callback {
                cb(body.len() as u64);
            }
            Ok(body)
        }

        async fn write_file(
            &self,
            path: String,
            content: Vec<u8>,
            _permissions: Option<u32>,
            progress_callback: Option<Box<dyn Fn(u64) + 'static>>,
        ) -> Result<(), AppError> {
            if Self::owes(&self.write_fails, &path) {
                return Err(AppError::Other(format!("told to fail writing {path}")));
            }
            if let Some(cb) = progress_callback {
                cb(content.len() as u64);
            }
            self.files.borrow_mut().insert(path, content);
            Ok(())
        }

        async fn create_directory(
            &self,
            parent_path: String,
            dir_name: String,
            _permissions: Option<u32>,
        ) -> Result<(), AppError> {
            self.made
                .borrow_mut()
                .push(join_path(&parent_path, &dir_name));
            Ok(())
        }

        async fn list_dir(
            &self,
            path: String,
        ) -> Result<Vec<fm_core::rpc::RemoteFileEntry>, AppError> {
            let below = format!("{}/", path.trim_end_matches('/'));
            let mut found: Vec<fm_core::rpc::RemoteFileEntry> = Vec::new();
            for held in self.files.borrow().keys() {
                let Some(rest) = held.strip_prefix(&below) else {
                    continue;
                };
                let (name, is_dir) = match rest.split_once('/') {
                    Some((folder, _)) => (folder, true),
                    None => (rest, false),
                };
                if !found.iter().any(|entry| entry.name == name) {
                    found.push(fm_core::rpc::RemoteFileEntry {
                        name: name.to_string(),
                        is_dir,
                        ..Default::default()
                    });
                }
            }
            Ok(found)
        }

        async fn delete_entries(&self, paths: Vec<String>) -> Result<(), AppError> {
            if self.delete_fails.get() {
                return Err(AppError::Other("told to fail deleting".to_string()));
            }
            for path in paths {
                self.files.borrow_mut().remove(&path);
                self.deleted.borrow_mut().push(path);
            }
            Ok(())
        }
    }

    struct Remote {
        size: u64,
    }

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for Remote {
        async fn read_file(
            &self,
            _path: String,
            progress_callback: Option<Box<dyn Fn(u64) + 'static>>,
        ) -> Result<Vec<u8>, AppError> {
            let body = vec![0u8; self.size as usize];
            if let Some(cb) = progress_callback {
                cb(body.len() as u64);
            }
            Ok(body)
        }

        async fn write_file(
            &self,
            _path: String,
            content: Vec<u8>,
            _permissions: Option<u32>,
            progress_callback: Option<Box<dyn Fn(u64) + 'static>>,
        ) -> Result<(), AppError> {
            if let Some(cb) = progress_callback {
                cb(content.len() as u64);
            }
            Ok(())
        }
    }

    fn file_of(size: u64) -> TransferItem {
        TransferItem {
            src_path: "/remote/big.bin".to_string(),
            relative_path: "big.bin".to_string(),
            name: "big.bin".to_string(),
            is_dir: false,
            size,
            permissions: None,
            modified: None,
        }
    }

    struct Chunked {
        size: u64,
        chunks: u64,
    }

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for Chunked {
        async fn read_file(
            &self,
            _path: String,
            progress_callback: Option<Box<dyn Fn(u64) + 'static>>,
        ) -> Result<Vec<u8>, AppError> {
            let step = self.size / self.chunks;
            if let Some(cb) = progress_callback {
                for n in 1..=self.chunks {
                    std::thread::sleep(std::time::Duration::from_millis(PROGRESS_THROTTLE_MS + 20));
                    cb(step * n);
                }
            }
            Ok(vec![0u8; self.size as usize])
        }

        async fn write_file(
            &self,
            _path: String,
            content: Vec<u8>,
            _permissions: Option<u32>,
            progress_callback: Option<Box<dyn Fn(u64) + 'static>>,
        ) -> Result<(), AppError> {
            let step = content.len() as u64 / self.chunks;
            if let Some(cb) = progress_callback {
                for n in 1..=self.chunks {
                    std::thread::sleep(std::time::Duration::from_millis(PROGRESS_THROTTLE_MS + 20));
                    cb(step * n);
                }
            }
            Ok(())
        }
    }

    fn transfer_between(
        src: Rc<dyn FileSystemRpc>,
        dest: Rc<dyn FileSystemRpc>,
        size: u64,
    ) -> Vec<CopyMessage> {
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        let (error_tx, _error_rx) = tokio::sync::mpsc::unbounded_channel();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            execute_transfer(
                src,
                dest,
                vec![file_of(size)],
                Vec::new(),
                "/dest".to_string(),
                false,
                progress_tx,
                error_tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();
        });
        progress_rx.into_iter().collect()
    }

    #[test]
    fn a_file_that_is_read_then_written_never_goes_backwards() {
        let size = 1024 * 1024;
        let said = transfer_between(
            Rc::new(Chunked { size, chunks: 4 }),
            Rc::new(Chunked { size, chunks: 4 }),
            size,
        );

        let seen: Vec<u64> = said
            .iter()
            .filter_map(|m| match m {
                CopyMessage::Progress { file_bytes, .. } => Some(*file_bytes),
                _ => None,
            })
            .collect();

        assert!(seen.len() > 2, "a chunked transfer should report often");
        for pair in seen.windows(2) {
            assert!(
                pair[1] >= pair[0],
                "the bar jumped back from {} to {}: {seen:?}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(
            seen.last().copied(),
            Some(size),
            "the file ends at its full size"
        );
    }

    fn transfer_one(size: u64) -> Vec<CopyMessage> {
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        let (error_tx, _error_rx) = tokio::sync::mpsc::unbounded_channel();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            execute_transfer(
                Rc::new(Remote { size }),
                Rc::new(Remote { size }),
                vec![file_of(size)],
                Vec::new(),
                "/dest".to_string(),
                false,
                progress_tx,
                error_tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();
        });
        progress_rx.into_iter().collect()
    }

    #[test]
    fn a_filesystem_that_reports_only_at_the_end_moves_the_bar_only_at_the_halves() {
        let size = 8 * 1024 * 1024;
        let said = transfer_one(size);

        let seen: Vec<u64> = said
            .iter()
            .filter_map(|m| match m {
                CopyMessage::Progress { file_bytes, .. } => Some(*file_bytes),
                _ => None,
            })
            .collect();

        assert!(
            seen.iter().all(|b| *b == size / 2 || *b == size),
            "nothing finer than the two halves can be known here; got {seen:?}"
        );
        assert_eq!(seen.last().copied(), Some(size), "and it ends at full");
    }

    struct OnlyAView {
        real: std::path::PathBuf,
    }

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for OnlyAView {
        async fn on_disk(&self, _path: String) -> Option<String> {
            Some(self.real.to_string_lossy().to_string())
        }
    }

    struct Landing;

    struct LandedFile(std::fs::File);

    #[async_trait::async_trait(?Send)]
    impl fm_core::rpc::WriteStream for LandedFile {
        async fn put(&mut self, bytes: &[u8]) -> Result<(), AppError> {
            self.0.write_all(bytes).map_err(AppError::from)
        }
        async fn finish(self: Box<Self>) -> Result<(), AppError> {
            Ok(())
        }
    }

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for Landing {
        async fn open_write(
            &self,
            path: String,
            _permissions: Option<u32>,
            _size: Option<u64>,
        ) -> Result<Option<Box<dyn fm_core::rpc::WriteStream>>, AppError> {
            Ok(Some(Box::new(LandedFile(std::fs::File::create(path)?))))
        }
    }

    #[test]
    fn a_view_of_the_disk_is_copied_from_the_disk() {
        let here = std::env::temp_dir().join("ic-view-of-disk-probe");
        let _ = std::fs::create_dir_all(&here);
        let real = here.join("downloaded.bin");
        let size = 4 * 1024 * 1024usize;
        std::fs::write(&real, vec![3u8; size]).unwrap();
        let landing = here.join("landed");
        let _ = std::fs::create_dir_all(&landing);

        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        let (error_tx, _error_rx) = tokio::sync::mpsc::unbounded_channel();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            execute_transfer(
                Rc::new(OnlyAView { real: real.clone() }),
                Rc::new(Landing),
                vec![TransferItem {
                    src_path: "downloaded.bin".to_string(),
                    relative_path: "downloaded.bin".to_string(),
                    name: "downloaded.bin".to_string(),
                    is_dir: false,
                    size: size as u64,
                    permissions: None,
                    modified: None,
                }],
                Vec::new(),
                landing.to_string_lossy().to_string(),
                false,
                progress_tx,
                error_tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("the copy goes through");
        });

        let moved: Vec<u64> = progress_rx
            .into_iter()
            .filter_map(|m| match m {
                CopyMessage::Progress { file_bytes, .. } => Some(file_bytes),
                _ => None,
            })
            .collect();
        assert_eq!(
            moved.last().copied(),
            Some(size as u64),
            "all of it crossed: {moved:?}"
        );
        let _ = std::fs::remove_dir_all(&here);
    }

    #[test]
    fn a_retried_file_is_copied_on_the_second_attempt() {
        let from = Told::holding(&[("/from/a.txt", b"hello")]);
        let into = Told::empty();
        into.fail_writing("/to/a.txt", 1);

        let done = copying(
            from,
            into.clone(),
            vec![file("a.txt", 5)],
            false,
            ErrorAction::Retry,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert_eq!(into.landed("/to/a.txt").as_deref(), Some(&b"hello"[..]));
        assert_eq!(done.files_done(), 1);
    }

    #[test]
    fn a_skipped_file_is_left_out_and_the_others_still_cross() {
        let from = Told::holding(&[
            ("/from/first.txt", b"one"),
            ("/from/bad.txt", b"two"),
            ("/from/last.txt", b"three"),
        ]);
        let into = Told::empty();
        into.fail_writing("/to/bad.txt", 99);

        let done = copying(
            from,
            into.clone(),
            vec![
                file("first.txt", 3),
                file("bad.txt", 3),
                file("last.txt", 5),
            ],
            false,
            ErrorAction::Skip,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert!(into.landed("/to/first.txt").is_some());
        assert!(
            into.landed("/to/bad.txt").is_none(),
            "the bad one is left out"
        );
        assert!(into.landed("/to/last.txt").is_some(), "and the rest follow");
        assert_eq!(done.files_skipped(), 1);
        assert_eq!(done.files_done(), 2);
    }

    #[test]
    fn aborting_stops_before_the_rest() {
        let from = Told::holding(&[("/from/bad.txt", b"one"), ("/from/after.txt", b"two")]);
        let into = Told::empty();
        into.fail_writing("/to/bad.txt", 99);

        let done = copying(
            from,
            into.clone(),
            vec![file("bad.txt", 3), file("after.txt", 3)],
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert_eq!(done.result, Err(AppError::Cancelled));
        assert!(into.landed("/to/after.txt").is_none());
        assert_eq!(
            done.started(),
            vec!["bad.txt"],
            "the one after it is never begun"
        );
    }

    #[test]
    fn a_move_deletes_the_source_but_keeps_what_was_skipped() {
        let from = Told::holding(&[("/from/moved.txt", b"one"), ("/from/kept.txt", b"two")]);
        let into = Told::empty();
        into.fail_writing("/to/kept.txt", 99);

        let done = copying(
            from.clone(),
            into,
            vec![file("moved.txt", 3), file("kept.txt", 3)],
            true,
            ErrorAction::Skip,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        let gone = from.deleted.borrow().clone();
        assert!(gone.contains(&"/from/moved.txt".to_string()), "{gone:?}");
        assert!(
            !gone.contains(&"/from/kept.txt".to_string()),
            "a file that never arrived must not be deleted: {gone:?}"
        );
    }

    #[test]
    fn a_cancelled_copy_says_it_was_cancelled() {
        let from = Told::holding(&[("/from/a.txt", b"hello")]);
        let stop = Arc::new(AtomicBool::new(true));

        let done = copying(
            from,
            Told::empty(),
            vec![file("a.txt", 5)],
            false,
            ErrorAction::Abort,
            stop,
        );

        assert_eq!(done.result, Err(AppError::Cancelled));
        assert_eq!(done.files_done(), 0);
    }

    #[test]
    fn a_folder_is_made_before_what_it_holds() {
        let from = Told::holding(&[("/from/docs/inner.txt", b"x")]);
        let into = Told::empty();

        let mut inner = file("docs/inner.txt", 1);
        inner.src_path = "/from/docs/inner.txt".to_string();
        let done = copying(
            from,
            into.clone(),
            vec![folder("docs"), inner],
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert_eq!(into.made.borrow().clone(), vec!["/to/docs".to_string()]);
        assert!(into.landed("/to/docs/inner.txt").is_some());
    }

    #[test]
    fn a_source_that_will_not_be_read_can_be_skipped() {
        let from = Told::holding(&[("/from/a.txt", b"one"), ("/from/b.txt", b"two")]);
        from.fail_reading("/from/a.txt", 99);
        let into = Told::empty();

        let done = copying(
            from,
            into.clone(),
            vec![file("a.txt", 3), file("b.txt", 3)],
            false,
            ErrorAction::Skip,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert!(into.landed("/to/a.txt").is_none());
        assert!(into.landed("/to/b.txt").is_some());
    }

    #[test]
    fn copying_nothing_is_not_a_failure() {
        let done = copying(
            Told::empty(),
            Told::empty(),
            Vec::new(),
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );
        assert!(done.result.is_ok());
        assert_eq!(done.files_done(), 0);
    }

    #[test]
    fn a_stream_with_nowhere_to_stream_to_still_copies() {
        struct Streams(Rc<Told>);

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Streams {
            async fn read_file(
                &self,
                path: String,
                progress: Option<Box<dyn Fn(u64) + 'static>>,
            ) -> Result<Vec<u8>, AppError> {
                self.0.read_file(path, progress).await
            }
            async fn open_read(
                &self,
                path: String,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::ReadStream>>, AppError> {
                struct Held(Vec<u8>, usize);
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::ReadStream for Held {
                    async fn fill(&mut self, into: &mut [u8]) -> Result<usize, AppError> {
                        let giving = (self.0.len() - self.1).min(into.len());
                        into[..giving].copy_from_slice(&self.0[self.1..self.1 + giving]);
                        self.1 += giving;
                        Ok(giving)
                    }
                }
                Ok(self.0.landed(&path).map(|body| {
                    let boxed: Box<dyn fm_core::rpc::ReadStream> = Box::new(Held(body, 0));
                    boxed
                }))
            }
        }

        let held = Told::holding(&[("/from/a.txt", b"hello")]);
        let into = Told::empty();
        let done = copying(
            Rc::new(Streams(held)),
            into.clone(),
            vec![file("a.txt", 5)],
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert_eq!(
            into.landed("/to/a.txt").as_deref(),
            Some(&b"hello"[..]),
            "the whole-file path carried it instead"
        );
    }

    #[test]
    fn a_stream_that_breaks_part_way_fails_the_copy() {
        struct Breaks;

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Breaks {
            async fn open_read(
                &self,
                _path: String,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::ReadStream>>, AppError> {
                struct Stopping(usize);
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::ReadStream for Stopping {
                    async fn fill(&mut self, into: &mut [u8]) -> Result<usize, AppError> {
                        self.0 += 1;
                        if self.0 > 1 {
                            return Err(AppError::Other("the connection went".to_string()));
                        }
                        into[..4].copy_from_slice(b"part");
                        Ok(4)
                    }
                }
                Ok(Some(Box::new(Stopping(0))))
            }
        }

        struct Takes;
        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Takes {
            async fn open_write(
                &self,
                _path: String,
                _permissions: Option<u32>,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::WriteStream>>, AppError> {
                struct Sink;
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::WriteStream for Sink {
                    async fn put(&mut self, _bytes: &[u8]) -> Result<(), AppError> {
                        Ok(())
                    }
                    async fn finish(self: Box<Self>) -> Result<(), AppError> {
                        Ok(())
                    }
                }
                Ok(Some(Box::new(Sink)))
            }
        }

        let done = copying(
            Rc::new(Breaks),
            Rc::new(Takes),
            vec![file("a.txt", 1000)],
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert_eq!(
            done.result,
            Err(AppError::Cancelled),
            "a broken transfer must not be reported as done"
        );
        assert_eq!(done.files_done(), 0);
    }

    #[test]
    fn a_server_that_can_copy_its_own_file_is_asked_first() {
        struct Itself {
            asked: RefCell<Vec<(String, String)>>,
            read_asked: Cell<bool>,
        }

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Itself {
            fn connection_id(&self) -> Option<String> {
                Some("one-and-the-same".to_string())
            }
            async fn copy_within(&self, from: String, to: String) -> bool {
                self.asked.borrow_mut().push((from, to));
                true
            }
            async fn read_file(
                &self,
                _path: String,
                _progress: Option<Box<dyn Fn(u64) + 'static>>,
            ) -> Result<Vec<u8>, AppError> {
                self.read_asked.set(true);
                Ok(Vec::new())
            }
        }

        let server = Rc::new(Itself {
            asked: RefCell::new(Vec::new()),
            read_asked: Cell::new(false),
        });
        let done = copying(
            server.clone(),
            server.clone(),
            vec![file("a.txt", 9)],
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert_eq!(
            server.asked.borrow().clone(),
            vec![("/from/a.txt".to_string(), "/to/a.txt".to_string())]
        );
        assert!(
            !server.read_asked.get(),
            "the bytes must not cross when the server copied it itself"
        );
        assert_eq!(done.files_done(), 1);
    }

    #[test]
    fn two_different_servers_are_not_asked_to_copy_within() {
        struct Named {
            id: &'static str,
            asked: Cell<bool>,
            files: Rc<Told>,
        }

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Named {
            fn connection_id(&self) -> Option<String> {
                Some(self.id.to_string())
            }
            async fn copy_within(&self, _from: String, _to: String) -> bool {
                self.asked.set(true);
                false
            }
            async fn read_file(
                &self,
                path: String,
                progress: Option<Box<dyn Fn(u64) + 'static>>,
            ) -> Result<Vec<u8>, AppError> {
                self.files.read_file(path, progress).await
            }
            async fn write_file(
                &self,
                path: String,
                content: Vec<u8>,
                permissions: Option<u32>,
                progress: Option<Box<dyn Fn(u64) + 'static>>,
            ) -> Result<(), AppError> {
                self.files
                    .write_file(path, content, permissions, progress)
                    .await
            }
        }

        let from = Rc::new(Named {
            id: "one",
            asked: Cell::new(false),
            files: Told::holding(&[("/from/a.txt", b"hello")]),
        });
        let landing = Told::empty();
        let into = Rc::new(Named {
            id: "another",
            asked: Cell::new(false),
            files: landing.clone(),
        });

        let done = copying(
            from.clone(),
            into,
            vec![file("a.txt", 5)],
            false,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert!(
            !from.asked.get(),
            "a copy between two servers is not one server's own"
        );
        assert_eq!(landing.landed("/to/a.txt").as_deref(), Some(&b"hello"[..]));
    }

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn named(name: &str) -> Self {
            let at = std::env::temp_dir().join(format!("ic-scan-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&at);
            std::fs::create_dir_all(&at).expect("a folder to walk");
            Self(at)
        }

        fn file(&self, path: &str, body: &[u8]) -> &Self {
            let at = self.0.join(path);
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(at, body).unwrap();
            self
        }

        fn folder(&self, path: &str) -> &Self {
            std::fs::create_dir_all(self.0.join(path)).unwrap();
            self
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct OnThisDisk;

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for OnThisDisk {
        fn is_local(&self) -> bool {
            true
        }
    }

    fn scanning(at: &Scratch, chosen: &[(&str, bool)]) -> Result<Vec<TransferItem>, AppError> {
        let picked = chosen
            .iter()
            .map(|(name, is_dir)| RemoteFileEntry {
                name: name.to_string(),
                is_dir: *is_dir,
                ..Default::default()
            })
            .collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            scan_items(
                Rc::new(OnThisDisk),
                picked,
                at.0.to_string_lossy().to_string(),
                |_, _, _| {},
                Arc::new(AtomicBool::new(false)),
            )
            .await
        })
    }

    #[test]
    fn a_walk_finds_the_whole_tree() {
        let at = Scratch::named("tree");
        at.file("docs/one.txt", b"first")
            .file("docs/inner/two.txt", b"second")
            .folder("docs/empty");

        let found = scanning(&at, &[("docs", true)]).expect("the walk goes through");

        let named: Vec<&str> = found.iter().map(|i| i.relative_path.as_str()).collect();
        assert!(named.contains(&"docs"), "{named:?}");
        assert!(named.contains(&"docs/one.txt"), "{named:?}");
        assert!(named.contains(&"docs/inner/two.txt"), "{named:?}");
        assert!(
            named.contains(&"docs/empty"),
            "an empty folder is still carried: {named:?}"
        );

        let one = found
            .iter()
            .find(|i| i.relative_path == "docs/one.txt")
            .unwrap();
        assert_eq!(one.size, 5);
        assert!(!one.is_dir);
        assert!(
            found
                .iter()
                .find(|i| i.relative_path == "docs")
                .unwrap()
                .is_dir
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_folder_that_cannot_be_read_is_not_an_empty_one() {
        use std::os::unix::fs::PermissionsExt;

        if nix_is_root() {
            eprintln!("run as root: permissions do not refuse anything");
            return;
        }
        let at = Scratch::named("refused");
        at.file("docs/readable.txt", b"x").folder("docs/shut");
        let shut = at.0.join("docs/shut");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();

        let outcome = scanning(&at, &[("docs", true)]);

        let _ = std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755));
        assert!(
            outcome.is_err(),
            "a refused folder must not read as an empty one: {:?}",
            outcome.map(|found| found.len())
        );
    }

    #[cfg(unix)]
    fn nix_is_root() -> bool {
        std::fs::metadata("/proc/self")
            .map(|_| unsafe { libc_getuid() } == 0)
            .unwrap_or(false)
    }

    #[cfg(unix)]
    unsafe fn libc_getuid() -> u32 {
        extern "C" {
            fn getuid() -> u32;
        }
        getuid()
    }

    #[test]
    #[cfg(unix)]
    fn a_tree_copied_on_this_disk_arrives_whole() {
        use std::os::unix::fs::PermissionsExt;

        let from = Scratch::named("local-from");
        let into = Scratch::named("local-into");
        from.file("docs/one.txt", b"first")
            .file("docs/inner/two.txt", b"second")
            .folder("docs/empty");
        std::fs::set_permissions(
            from.0.join("docs/one.txt"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let found = scanning(&from, &[("docs", true)]).expect("the walk goes through");
        let done = {
            let (progress_tx, progress_rx) = std::sync::mpsc::channel();
            let (error_tx, _error_rx) = tokio::sync::mpsc::unbounded_channel();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let local = tokio::task::LocalSet::new();
            let result = local.block_on(&rt, async {
                execute_transfer(
                    Rc::new(OnThisDisk),
                    Rc::new(OnThisDisk),
                    found,
                    Vec::new(),
                    into.0.to_string_lossy().to_string(),
                    false,
                    progress_tx,
                    error_tx,
                    Arc::new(AtomicBool::new(false)),
                )
                .await
            });
            Outcome {
                result,
                said: progress_rx.into_iter().collect(),
            }
        };

        assert!(done.result.is_ok(), "{:?}", done.result);
        assert_eq!(
            std::fs::read(into.0.join("docs/one.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(into.0.join("docs/inner/two.txt")).unwrap(),
            b"second"
        );
        assert!(
            into.0.join("docs/empty").is_dir(),
            "an empty folder is carried over too"
        );
        assert_eq!(
            std::fs::metadata(into.0.join("docs/one.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the mode comes with the file"
        );
        assert_eq!(done.files_done(), 2);
    }

    #[test]
    fn cancelling_before_the_delete_takes_nothing() {
        struct StopsOnDelete {
            held: Rc<Told>,
            stop: Arc<AtomicBool>,
        }

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for StopsOnDelete {
            async fn read_file(
                &self,
                path: String,
                progress: Option<Box<dyn Fn(u64) + 'static>>,
            ) -> Result<Vec<u8>, AppError> {
                let body = self.held.read_file(path, progress).await;
                self.stop.store(true, Ordering::Relaxed);
                body
            }
            async fn delete_entries(&self, paths: Vec<String>) -> Result<(), AppError> {
                self.held.delete_entries(paths).await
            }
        }

        let held = Told::holding(&[("/from/a.txt", b"one")]);
        let stop = Arc::new(AtomicBool::new(false));
        let from = Rc::new(StopsOnDelete {
            held: held.clone(),
            stop: stop.clone(),
        });

        let done = copying(
            from,
            Told::empty(),
            vec![file("a.txt", 3)],
            true,
            ErrorAction::Abort,
            stop,
        );

        assert_eq!(done.result, Err(AppError::Cancelled));
        assert!(
            held.deleted.borrow().is_empty(),
            "a cancelled move deletes nothing: {:?}",
            held.deleted.borrow()
        );
    }

    #[test]
    fn a_move_deletes_what_is_inside_before_the_folder() {
        let from = Told::holding(&[
            ("/from/docs/inner/deep.txt", b"x"),
            ("/from/docs/one.txt", b"y"),
        ]);
        let into = Told::empty();

        let mut deep = file("docs/inner/deep.txt", 1);
        deep.src_path = "/from/docs/inner/deep.txt".to_string();
        let mut one = file("docs/one.txt", 1);
        one.src_path = "/from/docs/one.txt".to_string();

        let done = copying(
            from.clone(),
            into,
            vec![folder("docs"), folder("docs/inner"), deep, one],
            true,
            ErrorAction::Abort,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        let order = from.deleted.borrow().clone();
        let place = |what: &str| order.iter().position(|p| p == what).unwrap_or(usize::MAX);
        assert!(
            place("/from/docs/inner/deep.txt") < place("/from/docs/inner"),
            "a file goes before the folder holding it: {order:?}"
        );
        assert!(
            place("/from/docs/inner") < place("/from/docs"),
            "and an inner folder before its parent: {order:?}"
        );
    }

    #[test]
    fn a_folder_holding_something_skipped_is_kept() {
        let from = Told::holding(&[("/from/docs/kept.txt", b"x"), ("/from/other.txt", b"y")]);
        let into = Told::empty();
        into.fail_writing("/to/docs/kept.txt", 99);

        let mut kept = file("docs/kept.txt", 1);
        kept.src_path = "/from/docs/kept.txt".to_string();

        let done = copying(
            from.clone(),
            into,
            vec![folder("docs"), kept, file("other.txt", 1)],
            true,
            ErrorAction::Skip,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        let gone = from.deleted.borrow().clone();
        assert!(
            !gone.contains(&"/from/docs".to_string()),
            "the folder still holds a file that never arrived: {gone:?}"
        );
        assert!(
            gone.contains(&"/from/other.txt".to_string()),
            "what did arrive is still moved: {gone:?}"
        );
    }

    #[test]
    fn a_folder_is_not_mistaken_for_one_whose_name_starts_the_same() {
        let from = Told::holding(&[("/from/docs/bad.txt", b"x"), ("/from/doc/fine.txt", b"y")]);
        let into = Told::empty();
        into.fail_writing("/to/docs/bad.txt", 99);

        let mut bad = file("docs/bad.txt", 1);
        bad.src_path = "/from/docs/bad.txt".to_string();
        let mut fine = file("doc/fine.txt", 1);
        fine.src_path = "/from/doc/fine.txt".to_string();

        let done = copying(
            from.clone(),
            into,
            vec![folder("doc"), folder("docs"), fine, bad],
            true,
            ErrorAction::Skip,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(done.result.is_ok(), "{:?}", done.result);
        let gone = from.deleted.borrow().clone();
        assert!(
            gone.contains(&"/from/doc".to_string()),
            "`doc` holds nothing that was skipped and goes: {gone:?}"
        );
        assert!(
            !gone.contains(&"/from/docs".to_string()),
            "`docs` holds the skipped file and stays: {gone:?}"
        );
    }

    #[test]
    fn a_write_that_fails_on_the_flush_is_not_a_copy() {
        struct Reads;

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Reads {
            async fn open_read(
                &self,
                _path: String,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::ReadStream>>, AppError> {
                struct Once(bool);
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::ReadStream for Once {
                    async fn fill(&mut self, into: &mut [u8]) -> Result<usize, AppError> {
                        if self.0 {
                            return Ok(0);
                        }
                        self.0 = true;
                        into[..5].copy_from_slice(b"hello");
                        Ok(5)
                    }
                }
                Ok(Some(Box::new(Once(false))))
            }
        }

        struct FailsAtTheEnd {
            removed: Rc<RefCell<Vec<String>>>,
            opened: Cell<bool>,
        }

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for FailsAtTheEnd {
            async fn open_write(
                &self,
                _path: String,
                _permissions: Option<u32>,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::WriteStream>>, AppError> {
                self.opened.set(true);
                struct Sink;
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::WriteStream for Sink {
                    async fn put(&mut self, _bytes: &[u8]) -> Result<(), AppError> {
                        Ok(())
                    }
                    async fn finish(self: Box<Self>) -> Result<(), AppError> {
                        Err(AppError::Other("the disk filled up".to_string()))
                    }
                }
                Ok(Some(Box::new(Sink)))
            }
            async fn list_dir(
                &self,
                _path: String,
            ) -> Result<Vec<fm_core::rpc::RemoteFileEntry>, AppError> {
                let landed = self.opened.get().then(|| fm_core::rpc::RemoteFileEntry {
                    name: "a.txt".to_string(),
                    ..Default::default()
                });
                Ok(landed.into_iter().collect())
            }
            async fn delete_entries(&self, paths: Vec<String>) -> Result<(), AppError> {
                self.removed.borrow_mut().extend(paths);
                Ok(())
            }
        }

        let removed = Rc::new(RefCell::new(Vec::new()));
        let done = copying(
            Rc::new(Reads),
            Rc::new(FailsAtTheEnd {
                removed: removed.clone(),
                opened: Cell::new(false),
            }),
            vec![file("a.txt", 5)],
            false,
            ErrorAction::Skip,
            Arc::new(AtomicBool::new(false)),
        );

        assert!(
            done.result.is_ok(),
            "skipping it carries on: {:?}",
            done.result
        );
        assert_eq!(done.files_done(), 0, "nothing was copied");
        assert_eq!(done.files_skipped(), 1);
        assert_eq!(
            removed.borrow().clone(),
            vec!["/to/a.txt".to_string()],
            "what the failed write left is taken away"
        );
    }

    #[test]
    fn stopping_part_way_through_a_file_cancels_it() {
        struct StopsHalfway {
            stop: Arc<AtomicBool>,
        }

        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for StopsHalfway {
            async fn open_read(
                &self,
                _path: String,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::ReadStream>>, AppError> {
                struct Feeding {
                    stop: Arc<AtomicBool>,
                    given: usize,
                }
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::ReadStream for Feeding {
                    async fn fill(&mut self, into: &mut [u8]) -> Result<usize, AppError> {
                        self.given += 1;
                        if self.given > 1 {
                            self.stop.store(true, Ordering::Relaxed);
                        }
                        into[..10].fill(b'x');
                        Ok(10)
                    }
                }
                Ok(Some(Box::new(Feeding {
                    stop: self.stop.clone(),
                    given: 0,
                })))
            }
        }

        struct Takes;
        #[async_trait::async_trait(?Send)]
        impl FileSystemRpc for Takes {
            async fn open_write(
                &self,
                _path: String,
                _permissions: Option<u32>,
                _size: Option<u64>,
            ) -> Result<Option<Box<dyn fm_core::rpc::WriteStream>>, AppError> {
                struct Sink;
                #[async_trait::async_trait(?Send)]
                impl fm_core::rpc::WriteStream for Sink {
                    async fn put(&mut self, _bytes: &[u8]) -> Result<(), AppError> {
                        Ok(())
                    }
                    async fn finish(self: Box<Self>) -> Result<(), AppError> {
                        Ok(())
                    }
                }
                Ok(Some(Box::new(Sink)))
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let done = copying(
            Rc::new(StopsHalfway { stop: stop.clone() }),
            Rc::new(Takes),
            vec![file("big.bin", 10_000)],
            false,
            ErrorAction::Abort,
            stop,
        );

        assert_eq!(done.result, Err(AppError::Cancelled));
        assert_eq!(done.files_done(), 0, "a stopped file is not a copied one");
    }

    #[test]
    fn paths_are_joined_with_exactly_one_slash() {
        assert_eq!(join_path("/docs", "one.txt"), "/docs/one.txt");
        assert_eq!(join_path("/docs/", "one.txt"), "/docs/one.txt");
        assert_eq!(join_path("", "one.txt"), "one.txt");
        assert_eq!(join_path("/", "one.txt"), "/one.txt");
    }

    #[test]
    fn sizes_are_spelled_at_the_boundaries() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    #[cfg(unix)]
    fn a_files_mode_is_read_back() {
        use std::os::unix::fs::PermissionsExt;

        let at = Scratch::named("mode");
        at.file("one.txt", b"x");
        let path = at.0.join("one.txt");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        let told = mode_of(&std::fs::metadata(&path).unwrap()).expect("unix says the mode");
        assert_eq!(told & 0o777, 0o640);
    }

    #[test]
    fn the_first_report_is_never_held_back() {
        let mut throttle = ThrottleTimer::new();
        assert!(throttle.ready(), "the first report must go out at once");
        assert!(
            !throttle.ready(),
            "the one straight after it is still too early"
        );
    }

    #[test]
    fn the_buffer_fits_the_file_and_stops_at_the_measured_best() {
        assert_eq!(buffer_for(100), 100, "a tiny file gets a tiny buffer");
        assert_eq!(buffer_for(1), 1);
        assert_eq!(buffer_for(COPY_BUFFER_MAX as u64), COPY_BUFFER_MAX);
        assert_eq!(
            buffer_for(4 * 1024 * 1024 * 1024),
            COPY_BUFFER_MAX,
            "a four gigabyte file is carried in the same buffer as a one megabyte one"
        );
        assert!(
            COPY_BUFFER_MAX >= 64 * 1024,
            "below 64KB the measured throughput falls off a cliff"
        );
        assert_eq!(
            buffer_for(0),
            COPY_BUFFER_MAX,
            "an unknown length is given the full buffer rather than none"
        );
    }

    fn renames(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn retargeting_a_file_never_touches_what_it_reads() {
        let mut items = [item("/docs/notes.txt", "notes.txt", "notes.txt", false)];
        retarget_top_level(&mut items, &renames(&[("notes.txt", "notes (1).txt")]));
        assert_eq!(items[0].src_path, "/docs/notes.txt");
        assert_eq!(items[0].relative_path, "notes (1).txt");
        assert_eq!(items[0].name, "notes (1).txt");
    }

    #[test]
    fn a_folder_is_renamed_and_its_children_follow_without_being_renamed() {
        let mut items = [
            item("/docs/proj", "proj", "proj", true),
            item("/docs/proj/a.txt", "proj/a.txt", "a.txt", false),
            item("/docs/proj/sub", "proj/sub", "sub", true),
            item("/docs/proj/sub/b.txt", "proj/sub/b.txt", "b.txt", false),
        ];
        retarget_top_level(&mut items, &renames(&[("proj", "proj (1)")]));
        assert_eq!(items[0].relative_path, "proj (1)");
        assert_eq!(items[0].name, "proj (1)");
        assert_eq!(items[1].relative_path, "proj (1)/a.txt");
        assert_eq!(items[1].name, "a.txt");
        assert_eq!(items[2].relative_path, "proj (1)/sub");
        assert_eq!(items[2].name, "sub");
        assert_eq!(items[3].relative_path, "proj (1)/sub/b.txt");
        assert_eq!(items[3].name, "b.txt");
        for it in &items {
            assert!(it.src_path == "/docs/proj" || it.src_path.starts_with("/docs/proj/"));
        }
    }

    #[test]
    fn an_item_outside_the_map_is_left_alone() {
        let mut items = [item("/docs/other.txt", "other.txt", "other.txt", false)];
        retarget_top_level(&mut items, &renames(&[("notes.txt", "notes (1).txt")]));
        assert_eq!(items[0].relative_path, "other.txt");
        assert_eq!(items[0].name, "other.txt");
    }

    #[test]
    fn only_the_first_segment_is_matched() {
        let mut items = [item("/docs/a/notes.txt", "a/notes.txt", "notes.txt", false)];
        retarget_top_level(&mut items, &renames(&[("notes.txt", "notes (1).txt")]));
        assert_eq!(
            items[0].relative_path, "a/notes.txt",
            "a nested namesake must not be hit"
        );
        assert_eq!(items[0].name, "notes.txt");
    }

    #[test]
    fn an_empty_map_changes_nothing() {
        let mut items = [item("/docs/notes.txt", "notes.txt", "notes.txt", false)];
        retarget_top_level(&mut items, &std::collections::HashMap::new());
        assert_eq!(items[0].relative_path, "notes.txt");
        assert_eq!(items[0].name, "notes.txt");
    }
}
