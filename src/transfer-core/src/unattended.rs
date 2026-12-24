use crate::*;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

const POLL: std::time::Duration = std::time::Duration::from_millis(PROGRESS_THROTTLE_MS);
const LISTED: usize = 10;
const ALREADY_THERE: &str = "it is already there";
const NOT_FOUND: &str = "not found";
const SAME_NAME: &str = "something else chosen has the same name";

pub struct Request {
    pub paths: Vec<String>,
    pub dest_parent: String,
    pub is_move: bool,
    pub on_error: ErrorAction,
    pub cancellation_flag: Arc<AtomicBool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub file: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: usize,
    pub total_files: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
    pub path: String,
    pub why: String,
}

impl std::fmt::Display for LeftOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.why)
    }
}

fn left_out(path: &str, why: impl ToString) -> LeftOut {
    LeftOut {
        path: path.to_string(),
        why: why.to_string(),
    }
}

pub fn listed<T: ToString>(all: &[T]) -> String {
    let mut lines: Vec<String> = all.iter().take(LISTED).map(ToString::to_string).collect();
    if all.len() > LISTED {
        lines.push(format!("\u{2026} and {} more", all.len() - LISTED));
    }
    lines.join("\n")
}

fn split(path: &str) -> (&str, &str) {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => ("", path),
    }
}

async fn gather(
    src: &Rc<dyn FileSystemRpc>,
    paths: &[String],
    by: Comparison,
    cancellation_flag: &Arc<AtomicBool>,
    left: &mut Vec<LeftOut>,
) -> Result<Vec<TransferItem>, AppError> {
    let mut taken: HashMap<String, (&str, &str)> = HashMap::new();
    let mut folders: Vec<(&str, Vec<&str>)> = Vec::new();
    for path in paths {
        let (folder, name) = split(path);
        match taken.entry(folded(name, by).into_owned()) {
            Entry::Occupied(held) if *held.get() == (folder, name) => continue,
            Entry::Occupied(_) => {
                left.push(left_out(path, SAME_NAME));
                continue;
            }
            Entry::Vacant(free) => free.insert((folder, name)),
        };
        match folders.iter_mut().find(|(at, _)| *at == folder) {
            Some((_, names)) => names.push(name),
            None => folders.push((folder, vec![name])),
        }
    }

    let mut items = Vec::new();
    for (folder, names) in folders {
        let entries = src.list_dir(folder.to_string()).await?;
        let there: HashMap<&str, _> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry))
            .collect();
        let mut files = Vec::new();
        let mut batches = Vec::new();
        for name in names {
            let Some(&entry) = there.get(name) else {
                left.push(left_out(&join_path(folder, name), NOT_FOUND));
                continue;
            };
            if entry.is_dir {
                batches.push(vec![entry.clone()]);
            } else {
                files.push(entry.clone());
            }
        }
        if !files.is_empty() {
            batches.insert(0, files);
        }
        for batch in batches {
            let first = join_path(folder, &batch[0].name);
            let scanned = scan_items(
                src.clone(),
                batch,
                folder.to_string(),
                |_, _, _| {},
                cancellation_flag.clone(),
            )
            .await;
            match scanned {
                Ok(found) => items.extend(found),
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(why) => left.push(left_out(&first, why)),
            }
        }
    }
    Ok(items)
}

fn landing_together(items: &[TransferItem], by: Comparison) -> Vec<Clash> {
    let mut landed: HashSet<String> = HashSet::new();
    let mut twice = Vec::new();
    for item in items {
        if !landed.insert(folded(&item.relative_path, by).into_owned()) {
            twice.push(Clash {
                relative_path: item.relative_path.clone(),
                kind: ClashKind::ReplacesFile { size: item.size },
            });
        }
    }
    twice
}

pub struct Prepared {
    items: Vec<TransferItem>,
    refused: Vec<String>,
    left: Vec<LeftOut>,
    pub replaces: Vec<String>,
    pub unchecked: Option<String>,
}

impl Prepared {
    pub fn left_out(&self) -> &[LeftOut] {
        &self.left
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

pub async fn prepare(
    src: &Rc<dyn FileSystemRpc>,
    dest: &Rc<dyn FileSystemRpc>,
    request: &Request,
) -> Result<Prepared, AppError> {
    let mut left = Vec::new();
    let flag = &request.cancellation_flag;
    let by = dest.name_comparison();
    let mut items = gather(src, &request.paths, by, flag, &mut left).await?;
    let source_of: HashMap<String, String> = items
        .iter()
        .map(|item| (item.relative_path.clone(), item.src_path.clone()))
        .collect();
    let named = |relative: &str| {
        source_of
            .get(relative)
            .cloned()
            .unwrap_or_else(|| relative.to_string())
    };

    refuse_impossible(src, dest, &items, &request.dest_parent).await?;

    let twice = landing_together(&items, by);
    left.extend(
        twice
            .iter()
            .map(|clash| left_out(&named(&clash.relative_path), SAME_NAME)),
    );
    skip_clashes(&mut items, &twice);

    let before: Vec<String> = items
        .iter()
        .filter(|item| top_level_of(&item.relative_path) == item.relative_path)
        .map(|item| item.relative_path.clone())
        .collect();
    leave_out_items_onto_themselves(src, dest, &request.dest_parent, &mut items);
    let kept: HashSet<&str> = items
        .iter()
        .map(|item| item.relative_path.as_str())
        .collect();
    left.extend(
        before
            .iter()
            .filter(|top| !kept.contains(top.as_str()))
            .map(|top| left_out(&named(top), ALREADY_THERE)),
    );

    let refused = refused_names(dest, &items);
    for relative in &refused {
        let why = items
            .iter()
            .find(|item| &item.relative_path == relative)
            .and_then(refusal)
            .map_or_else(|| "refused".to_string(), |why| why.to_string());
        left.push(left_out(&named(relative), why));
    }
    skip_refused(&mut items, &refused);

    let checked = find_clashes(dest.clone(), &items, &request.dest_parent, flag).await;
    let (clashes, unchecked) = match checked {
        Ok(clashes) => (clashes, None),
        Err(Unchecked::Unreadable { folder, .. }) => (Vec::new(), Some(folder)),
        Err(Unchecked::Failed(why)) => return Err(why),
    };
    let (replacing, mismatched): (Vec<Clash>, Vec<Clash>) = clashes
        .into_iter()
        .partition(|clash| matches!(clash.kind, ClashKind::ReplacesFile { .. }));
    for clash in &mismatched {
        let why = match clash.kind {
            ClashKind::FileOverFolder => "a folder of that name is there",
            _ => "a file of that name is there",
        };
        left.push(left_out(&named(&clash.relative_path), why));
    }
    skip_clashes(&mut items, &mismatched);

    Ok(Prepared {
        items,
        refused,
        left,
        replaces: replacing
            .into_iter()
            .map(|clash| clash.relative_path)
            .collect(),
        unchecked,
    })
}

pub async fn carry_out(
    src: Rc<dyn FileSystemRpc>,
    dest: Rc<dyn FileSystemRpc>,
    request: Request,
    report: impl Fn(&Standing),
) -> Result<Vec<LeftOut>, AppError> {
    let prepared = prepare(&src, &dest, &request).await?;
    carry_out_prepared(src, dest, prepared, request, report).await
}

pub async fn duplicate(
    fs: Rc<dyn FileSystemRpc>,
    path: &str,
    copy_path: &str,
) -> Result<(), AppError> {
    let ((folder, name), (_, copy)) = (split(path), split(copy_path));
    let entries = fs.list_dir(folder.to_string()).await?;
    let by = fs.name_comparison();
    if matching(&entries, copy, by).is_some() {
        return Err(AppError::Other(format!("{copy}: {ALREADY_THERE}")));
    }
    let Some(entry) = matching(&entries, name, by) else {
        return Err(AppError::Other(format!("{name}: {NOT_FOUND}")));
    };
    let cancellation_flag = Arc::new(AtomicBool::new(false));
    let mut items = scan_items(
        fs.clone(),
        vec![entry.clone()],
        folder.to_string(),
        |_, _, _| {},
        cancellation_flag.clone(),
    )
    .await?;
    let renames = HashMap::from([(entry.name.clone(), copy.to_string())]);
    retarget_top_level(&mut items, &renames);
    let prepared = Prepared {
        items,
        refused: Vec::new(),
        left: Vec::new(),
        replaces: Vec::new(),
        unchecked: None,
    };
    let request = Request {
        paths: Vec::new(),
        dest_parent: folder.to_string(),
        is_move: false,
        on_error: ErrorAction::Abort,
        cancellation_flag,
    };
    let left = carry_out_prepared(fs.clone(), fs, prepared, request, |_| {}).await?;
    left.first()
        .map_or(Ok(()), |left| Err(AppError::Other(left.to_string())))
}

pub async fn carry_out_prepared(
    src: Rc<dyn FileSystemRpc>,
    dest: Rc<dyn FileSystemRpc>,
    prepared: Prepared,
    request: Request,
    report: impl Fn(&Standing),
) -> Result<Vec<LeftOut>, AppError> {
    let Prepared {
        mut items,
        refused,
        mut left,
        ..
    } = prepared;
    let Request {
        dest_parent,
        is_move,
        on_error,
        cancellation_flag,
        ..
    } = request;
    if cancellation_flag.load(Ordering::Relaxed) {
        return Err(AppError::Cancelled);
    }

    if is_move && src.is_local() && dest.is_local() {
        let (at, skipped) = (dest_parent.clone(), refused.clone());
        items = tokio::task::spawn_blocking(move || {
            move_by_rename(&mut items, &at, &skipped);
            items
        })
        .await
        .map_err(|e| AppError::Other(format!("rename task: {e}")))?;
    }
    if items.is_empty() {
        return Ok(left);
    }

    let files = items.iter().filter(|item| !item.is_dir);
    let mut standing = Standing {
        total_bytes: files.clone().map(|item| item.size).sum(),
        total_files: files.count(),
        ..Standing::default()
    };
    report(&standing);

    let (progress_tx, progress_rx) = std::sync::mpsc::channel();
    let (error_tx, mut error_rx) = tokio::sync::mpsc::unbounded_channel::<ErrorRequest>();
    let mut work = std::pin::pin!(execute_transfer(
        src,
        dest,
        items,
        refused,
        dest_parent,
        is_move,
        progress_tx,
        error_tx,
        cancellation_flag.clone(),
    ));
    let mut stopped = false;
    let result = loop {
        let done = tokio::select! {
            done = &mut work => Some(done),
            Some(asked) = error_rx.recv() => {
                left.push(left_out(&asked.file, &asked.message));
                stopped |= on_error == ErrorAction::Abort;
                let _ = asked.reply.send(on_error);
                None
            }
            () = tokio::time::sleep(POLL) => None,
        };
        let before = standing.clone();
        for said in progress_rx.try_iter() {
            match said {
                CopyMessage::FileStart { name, .. } => standing.file = name,
                CopyMessage::Progress {
                    total_bytes_copied, ..
                } => standing.done_bytes = total_bytes_copied,
                CopyMessage::FileDone | CopyMessage::FileSkipped => standing.done_files += 1,
            }
        }
        if standing != before {
            report(&standing);
        }
        if let Some(done) = done {
            break done;
        }
    };
    match result {
        Err(AppError::Cancelled) if stopped && !cancellation_flag.load(Ordering::Relaxed) => {
            Ok(left)
        }
        Err(why) => Err(why),
        Ok(()) => Ok(left),
    }
}
