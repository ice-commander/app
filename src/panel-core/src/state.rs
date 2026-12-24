use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::AppError;
use fm_core::listing::Freshness;
use fm_core::rpc::FileSystemRpc;

use crate::nav::{NavPath, PathLevel};

use crate::PathSegment;

pub struct History {
    pub snapshots: Vec<NavPath>,
    pub index: usize,
}

impl History {
    pub fn new() -> Self {
        Self {
            snapshots: Vec::new(),
            index: 0,
        }
    }

    pub fn record(&mut self, nav: NavPath) {
        if let Some(cur) = self.snapshots.get(self.index) {
            if cur.absolute_path() == nav.absolute_path() {
                self.snapshots[self.index] = nav;
                return;
            }
        }
        if !self.snapshots.is_empty() {
            self.snapshots.truncate(self.index + 1);
        }
        self.snapshots.push(nav);
        self.index = self.snapshots.len() - 1;
    }

    pub fn back(&mut self) -> Option<NavPath> {
        if self.can_back() {
            self.index -= 1;
            Some(self.snapshots[self.index].clone())
        } else {
            None
        }
    }

    pub fn forward(&mut self) -> Option<NavPath> {
        if self.can_forward() {
            self.index += 1;
            Some(self.snapshots[self.index].clone())
        } else {
            None
        }
    }

    pub fn can_back(&self) -> bool {
        !self.snapshots.is_empty() && self.index > 0
    }

    pub fn can_forward(&self) -> bool {
        self.index + 1 < self.snapshots.len()
    }

    pub fn clear(&mut self) {
        self.snapshots.clear();
        self.index = 0;
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

pub struct RouterState {
    pub local_provider: Rc<dyn FileSystemRpc>,
    pub base_provider: Rc<dyn FileSystemRpc>,
    pub history: Rc<RefCell<History>>,
    pub last_selected: Rc<RefCell<std::collections::HashMap<String, String>>>,
    pub showing_selector: Rc<Cell<bool>>,
    moves: Cell<u64>,
    pub path: Rc<RefCell<crate::nav::NavPath>>,
    pub on_changed: Rc<RefCell<Option<Box<dyn Fn()>>>>,
}

impl RouterState {
    pub fn new(
        base_provider: Rc<dyn FileSystemRpc>,
        local_provider: Rc<dyn FileSystemRpc>,
        _mount_point: String,
    ) -> Self {
        let root_fs = base_provider.clone();
        Self {
            local_provider,
            base_provider,
            history: Rc::new(RefCell::new(History::new())),
            last_selected: Rc::new(RefCell::new(std::collections::HashMap::new())),
            showing_selector: Rc::new(Cell::new(false)),
            moves: Cell::new(0),
            path: Rc::new(RefCell::new(crate::nav::NavPath::new(
                crate::nav::PathLevel::new(
                    root_fs.display_name().unwrap_or_default(),
                    "/",
                    root_fs,
                ),
            ))),
            on_changed: Rc::new(RefCell::new(None)),
        }
    }

    pub fn set_on_changed(&self, f: impl Fn() + 'static) {
        *self.on_changed.borrow_mut() = Some(Box::new(f));
    }

    fn notify_changed(&self) {
        if let Some(cb) = self.on_changed.borrow().as_ref() {
            cb();
        }
    }

    fn begin_move(&self) -> u64 {
        self.moves.set(self.moves.get() + 1);
        self.moves.get()
    }

    fn still_wanted(&self, this_move: u64) -> Result<(), AppError> {
        if self.moves.get() == this_move {
            Ok(())
        } else {
            Err(AppError::Cancelled)
        }
    }

    pub fn give_up_moves(&self) {
        self.begin_move();
    }

    pub async fn list_active(&self) -> Result<(), AppError> {
        let here = self.path.borrow().active().clone();
        // The one memory holds it; the level is a window onto that.
        let listed = fm_core::listing::list(&here.fs, &here.relative_path, Freshness::Fresh).await;
        if !self.path.borrow().active().is_the_same_place(&here) {
            return Err(AppError::Cancelled);
        }
        listed?;
        self.notify_changed();
        Ok(())
    }

    async fn reach(&self, to: &NavPath, freshness: Freshness) -> Result<(), AppError> {
        let this_move = self.begin_move();
        let at = to.active();
        let listed = fm_core::listing::list(&at.fs, &at.relative_path, freshness).await;
        self.still_wanted(this_move)?;
        listed.map(|_| ())
    }

    fn settle_in(&self, to: NavPath) {
        *self.path.borrow_mut() = to;
        self.record_history_snapshot();
        self.notify_changed();
    }

    /// Where the panel stands once a move has failed: the move never happened. Without this the
    /// state walks on while the screen still shows the folder left behind, and the next step is
    /// taken from a place the user never saw.
    async fn move_to(&self, to: NavPath, freshness: Freshness) -> Result<(), AppError> {
        self.reach(&to, freshness).await?;
        self.settle_in(to);
        Ok(())
    }

    /// Reads this folder again, and stops trusting what is remembered about
    /// anything inside it.
    ///
    /// A refresh follows every write the application makes — a copy into this
    /// folder, a delete, a rename — and a tree copied in changes what is below
    /// it as much as the folder itself. It is also what the user asks for with
    /// F5, and there it means the same thing: believe nothing you kept.
    pub async fn refresh(&self) -> Result<(), AppError> {
        let (fs, rel) = {
            let path = self.path.borrow();
            let a = path.active();
            (a.fs.clone(), a.relative_path.clone())
        };
        fm_core::listing::forget_within(fs.as_ref(), &rel);
        self.list_active().await
    }

    pub async fn navigate_typed(&self, input: String) -> Result<bool, AppError> {
        if input.trim().is_empty() {
            return Ok(true);
        }
        let this_move = self.begin_move();
        let segs = Self::normalize_typed_segments(crate::parse_path_to_segments(input.trim()));

        let f0 = self.path.borrow().levels()[0].fs.clone();
        let walk_base = if f0.is_root_fs() {
            self.local_provider.clone()
        } else {
            f0.clone()
        };

        let leaving = self.path.borrow().absolute_path();
        if let Some(name) = self.active_selected() {
            self.save_last_selected(leaving, name);
        }

        // Deepest first, and build_levels reads no directory to decide where a filesystem
        // begins, so stopping at the first one that lists is the longest usable prefix. A
        // folder in the middle of the path may be closed while its child is open — Android
        // forbids /storage and allows /storage/emulated/0 — and a walk inwards never arrived.
        let mut valid = 0usize;
        for i in (0..segs.len()).rev() {
            let levels = crate::nav::build_levels(&segs[..=i], walk_base.clone());
            let (fs, rel) = {
                let last = levels
                    .last()
                    .expect("build_levels always yields the root level");
                (last.fs.clone(), last.relative_path.clone())
            };
            // Only asking whether this much of the path exists. A folder read
            // a moment ago on the way in is the same folder now, and on a
            // server inside an archive each of these used to be the whole
            // container over the network again.
            let listed = fm_core::listing::list(&fs, &rel, Freshness::Remembered).await;
            self.still_wanted(this_move)?;
            if listed.is_ok() {
                valid = i + 1;
                break;
            }
        }

        let commit_base = if valid == 0 { f0 } else { walk_base };
        let final_levels = crate::nav::build_levels(&segs[..valid], commit_base.clone());
        self.showing_selector.set(false);
        // The walk above ended on this very folder; showing it does not need
        // to ask again.
        self.move_to(
            NavPath::from_levels(final_levels, commit_base),
            Freshness::Remembered,
        )
        .await?;

        Ok(valid == segs.len())
    }

    fn normalize_typed_segments(segs: Vec<crate::PathSegment>) -> Vec<crate::PathSegment> {
        let mut out: Vec<crate::PathSegment> = Vec::with_capacity(segs.len());
        for s in segs {
            match s.name.as_str() {
                "." => {}
                ".." => {
                    out.pop();
                }
                _ => {
                    #[cfg(target_os = "windows")]
                    let s = {
                        let mut s = s;
                        if out.is_empty()
                            && s.name.len() == 2
                            && s.name.ends_with(':')
                            && s.name
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_alphabetic())
                        {
                            s.name = s.name.to_uppercase();
                        }
                        s
                    };
                    out.push(s);
                }
            }
        }
        out
    }

    pub async fn go_up(&self) -> Result<(), AppError> {
        let mut to = self.path.borrow().clone();
        if !to.pop() {
            return Ok(());
        }
        self.move_to(to, Freshness::Remembered).await
    }

    pub async fn go_to_level(&self, idx: usize) -> Result<(), AppError> {
        let mut to = self.path.borrow().clone();
        to.truncate_to(idx);
        self.move_to(to, Freshness::Remembered).await
    }

    pub async fn enter(&self, name: &str) -> Result<(), AppError> {
        let parent_abs = self.path.borrow().absolute_path();
        self.save_last_selected(parent_abs, name.to_string());
        self.set_selected(Some(name.to_string()));
        let mut to = self.path.borrow().clone();
        let (parent_fs, parent_rel) = {
            let a = to.active();
            (a.fs.clone(), a.relative_path.clone())
        };
        let child_rel = {
            let mut parts = fm_core::path::split_joined(&parent_rel);
            parts.push(name);
            fm_core::path::join_segment_names(&parts)
        };
        if let Some(plugin) = fm_core::plugin_fs::filesystem_for(name) {
            let provider = Rc::new(fm_core::plugin_fs::PluginFsRpc::new(
                plugin, child_rel, parent_fs,
            ));
            to.push(PathLevel::new(name, "/", provider));
        } else {
            to.push(PathLevel::new(name, child_rel, parent_fs));
        }
        self.move_to(to, Freshness::Fresh).await
    }

    pub fn active_provider(&self) -> Rc<dyn FileSystemRpc> {
        self.path.borrow().active().fs.clone()
    }

    /// Where the panel stands, as its own filesystem spells it.
    pub fn active_relative_path(&self) -> String {
        self.path.borrow().active().relative_path.clone()
    }

    pub fn resolve_relative(&self, abs: &str) -> String {
        let path = self.path.borrow();
        let display = path.absolute_path();
        crate::resolve_in_mount(&display, &path.active().relative_path, abs)
    }

    pub fn provider_for(&self, abs: &str) -> crate::RoutingProvider {
        let here = crate::RoutingProvider::snapshot(self);
        if !crate::is_absolute(abs) || here.reaches(abs) {
            return here;
        }
        let root = self.path.borrow().levels()[0].fs.clone();
        let base = if root.is_root_fs() {
            self.local_provider.clone()
        } else {
            root
        };
        let mut above = Self::normalize_typed_segments(crate::parse_path_to_segments(abs));
        above.pop();
        let nav =
            crate::nav::NavPath::from_levels(crate::nav::build_levels(&above, base.clone()), base);
        crate::RoutingProvider::from_parts(
            nav.active().fs.clone(),
            nav.absolute_path(),
            nav.active().relative_path.clone(),
        )
    }

    pub fn breadcrumb_segments(&self) -> Vec<PathSegment> {
        let path = self.path.borrow();
        let mut acc: Vec<&str> = Vec::new();
        path.levels()[1..]
            .iter()
            .map(|l| {
                acc.push(l.name.as_str());
                PathSegment {
                    name: l.name.clone(),
                    path: fm_core::path::join_segment_names(&acc),
                }
            })
            .collect()
    }

    pub fn stand_in(&self, path: &str, base: Rc<dyn FileSystemRpc>) {
        self.give_up_moves();
        let levels = crate::nav::build_levels(&crate::parse_path_to_segments(path), base.clone());
        *self.path.borrow_mut() = NavPath::from_levels(levels, base);
    }

    pub fn reset_to_base(&self) {
        self.stand_in("/", self.base_provider.clone());
    }

    pub fn set_active_provider(&self, provider: Rc<dyn FileSystemRpc>, _mount_point: String) {
        self.stand_in("/", provider);
    }

    pub fn record_history_snapshot(&self) {
        let nav = self.path.borrow().clone();
        self.history.borrow_mut().record(nav);
    }

    pub async fn go_back(&self) -> Result<(), AppError> {
        self.step_through_history(History::back).await
    }

    pub async fn go_forward(&self) -> Result<(), AppError> {
        self.step_through_history(History::forward).await
    }

    async fn step_through_history(
        &self,
        step: fn(&mut History) -> Option<NavPath>,
    ) -> Result<(), AppError> {
        let (to, index) = {
            let mut history = self.history.borrow_mut();
            let standing = history.index;
            let to = step(&mut history);
            (to, std::mem::replace(&mut history.index, standing))
        };
        let Some(to) = to else {
            return Ok(());
        };
        self.reach(&to, Freshness::Remembered).await?;
        self.history.borrow_mut().index = index;
        self.settle_in(to);
        Ok(())
    }

    pub fn can_go_back(&self) -> bool {
        self.history.borrow().can_back()
    }

    pub fn can_go_forward(&self) -> bool {
        self.history.borrow().can_forward()
    }

    pub fn clear_history_state(&self) {
        self.history.borrow_mut().clear();
    }

    pub fn set_selected(&self, name: Option<String>) {
        self.path.borrow_mut().active_mut().selected = name;
    }

    pub fn active_selected(&self) -> Option<String> {
        self.path.borrow().active().selected.clone()
    }

    pub fn save_last_selected(&self, path: String, name: String) {
        self.last_selected.borrow_mut().insert(path, name);
    }

    pub fn get_last_selected(&self, path: &str) -> Option<String> {
        self.last_selected.borrow().get(path).cloned()
    }
}
