use std::cell::{Cell, RefCell};
use std::rc::Rc;

use client_config::AppConfig;
use common::AppError;
use fm_core::rpc::{ContentWait, FileSystemRpc, RemoteFileEntry};
use gtk::glib;
use gtk_fm_ui::{
    BreadcrumbSegment, FileEntry, FmPanelInput, FmPanelModel, FmPanelOutput, SourceInfo,
};
use panel_core::RouterState;
use relm4::prelude::*;
use relm4::Controller;

fn join_display(dir: &str, name: &str) -> String {
    let mut parts = fm_core::path::split_joined(dir);
    parts.push(name);
    fm_core::path::join_segment_names(&parts)
}

pub use panel_core::RoutingProvider;

fn push_listing(state: &Rc<RouterState>, sender: &relm4::Sender<FmPanelInput>) {
    let (
        path,
        entries,
        root_fs,
        root_rel,
        extra_columns,
        columns_replace_defaults,
        nav_read_only,
        wants_filter,
        can_change_permissions,
        on_local_disk,
    ) = {
        let nav = state.path.borrow();
        let root = &nav.levels()[0];
        let shown = nav.active().shown_as();
        (
            nav.absolute_path(),
            (*nav.active().entries()).clone(),
            root.fs.clone(),
            root.relative_path.clone(),
            shown.columns,
            shown.columns_replace_defaults,
            shown.read_only,
            shown.wants_quick_filter,
            nav.active().fs.supports_permissions(),
            nav.active().fs.is_local(),
        )
    };
    let breadcrumb: Vec<BreadcrumbSegment> = {
        let nav = state.path.borrow();
        let mut acc: Vec<&str> = Vec::new();
        nav.levels()[1..]
            .iter()
            .map(|l| {
                acc.push(l.name.as_str());
                BreadcrumbSegment {
                    name: l.name.clone(),
                    path: fm_core::path::join_segment_names(&acc),
                    icon: l.fs.get_icon(&l.relative_path),
                    icon_svg: l.fs.get_icon_svg(&l.relative_path),
                }
            })
            .collect()
    };
    let is_local = root_fs.is_local();
    let source = SourceInfo {
        is_local,
        display_name: root_fs.display_name(),
        fs_label: Some(
            if is_local {
                "Local FileSystem"
            } else {
                "Remote FileSystem"
            }
            .to_string(),
        ),
        root_icon: root_fs.get_icon(&root_rel),
        root_icon_svg: root_fs.get_icon_svg(&root_rel),
        connection_id: root_fs.connection_id(),
        extra_columns,
        columns_replace_defaults,
        is_read_only: nav_read_only,
        wants_quick_filter: wants_filter,
        can_change_permissions,
        on_local_disk,
    };
    let select_name = {
        let nav = state.path.borrow();
        let abs = nav.absolute_path();
        nav.active()
            .selected
            .clone()
            .or_else(|| state.get_last_selected(&abs))
    };
    let _ = sender.send(FmPanelInput::Listing {
        path,
        entries,
        breadcrumb,
        source,
        select_name,
    });
    let _ = sender.send(FmPanelInput::SetHistory {
        can_back: state.can_go_back(),
        can_forward: state.can_go_forward(),
    });
}

pub struct PanelRouter {
    pub fm: Controller<FmPanelModel>,
    pub state: Rc<RouterState>,
    panel_id: String,
    config: AppConfig,
    resource_id: RefCell<String>,
    selection: RefCell<Vec<(String, bool)>>,
    loads: Cell<u64>,
    show_selector_fn: RefCell<Option<Box<dyn Fn(bool)>>>,
}

impl PanelRouter {
    pub fn new(
        fm: Controller<FmPanelModel>,
        base_provider: Rc<dyn FileSystemRpc>,
        local_provider: Rc<dyn FileSystemRpc>,
        mount_point: String,
        panel_id: impl Into<String>,
        config: AppConfig,
    ) -> Rc<Self> {
        Rc::new(Self {
            fm,
            state: Rc::new(RouterState::new(base_provider, local_provider, mount_point)),
            panel_id: panel_id.into(),
            config,
            resource_id: RefCell::new("local_fs".to_string()),
            selection: RefCell::new(Vec::new()),
            loads: Cell::new(0),
            show_selector_fn: RefCell::new(None),
        })
    }

    pub fn render(&self) {
        push_listing(&self.state, self.fm.sender());
    }

    async fn load<T>(
        &self,
        fut: impl std::future::Future<Output = Result<T, AppError>>,
    ) -> Result<T, AppError> {
        let this_load = self.loads.get() + 1;
        self.loads.set(this_load);
        let (loading, stop) = futures::future::abortable(async {
            match self.state.active_provider().content_wait() {
                ContentWait::Infinite => fut.await,
                ContentWait::Bounded(d) => {
                    let timer = glib::timeout_future(d);
                    futures::pin_mut!(fut);
                    match futures::future::select(fut, timer).await {
                        futures::future::Either::Left((r, _)) => r,
                        futures::future::Either::Right((_, _)) => Err(AppError::Other(format!(
                            "Timed out after {}s waiting for the directory listing.",
                            d.as_secs()
                        ))),
                    }
                }
            }
        });
        let _ = self.fm.sender().send(FmPanelInput::Loading(stop));
        let res = loading.await.unwrap_or_else(|_| {
            self.state.give_up_moves();
            Err(AppError::Cancelled)
        });
        match &res {
            Ok(_) => self.render(),
            Err(AppError::Cancelled) if self.loads.get() != this_load => {}
            Err(AppError::Cancelled) => self.show_where_it_stands(),
            Err(e) => {
                let _ = self.fm.sender().send(FmPanelInput::LoadFailed {
                    message: e.to_string(),
                });
            }
        }
        res
    }

    fn show_where_it_stands(&self) {
        let has_rows = self.state.path.borrow().active().has_rows_to_draw();
        if has_rows {
            self.render();
        } else {
            self.clear_history();
            self.switch_to_selector(true);
        }
    }

    pub async fn refresh(&self) -> Result<(), AppError> {
        self.load(self.state.refresh()).await
    }

    pub async fn enter(&self, name: &str) -> Result<(), AppError> {
        self.load(self.state.enter(name)).await
    }

    pub async fn go_up(&self) -> Result<(), AppError> {
        self.load(self.state.go_up()).await
    }

    pub async fn go_to_level(&self, idx: usize) -> Result<(), AppError> {
        self.load(self.state.go_to_level(idx)).await
    }

    pub async fn go_back(&self) -> Result<(), AppError> {
        self.load(self.state.go_back()).await
    }

    pub async fn go_forward(&self) -> Result<(), AppError> {
        self.load(self.state.go_forward()).await
    }

    pub async fn navigate_typed(&self, input: String) -> Result<bool, AppError> {
        self.load(self.state.navigate_typed(input)).await
    }

    pub fn reset_to_base(self: &Rc<Self>) {
        *self.resource_id.borrow_mut() = "local_fs".to_string();
        self.state.reset_to_base();
        self.relist_spawned();
    }

    pub fn set_active_provider(
        self: &Rc<Self>,
        provider: Rc<dyn FileSystemRpc>,
        resource_id: impl Into<String>,
    ) {
        *self.resource_id.borrow_mut() = resource_id.into();
        self.state.set_active_provider(provider, String::new());
        self.relist_spawned();
    }

    pub fn mount_provider(
        self: &Rc<Self>,
        provider: Rc<dyn FileSystemRpc>,
        resource_id: impl Into<String>,
        path: String,
    ) {
        *self.resource_id.borrow_mut() = resource_id.into();
        self.state.set_active_provider(provider, String::new());
        self.open_path(path);
    }

    pub fn open_local_path(self: &Rc<Self>, path: String) {
        *self.resource_id.borrow_mut() = "local_fs".to_string();
        self.state.reset_to_base();
        self.open_path(path);
    }

    fn relist_spawned(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let _ = this.load(this.state.list_active()).await;
        });
    }

    async fn finish_mutation(&self, result: Result<(), AppError>, fail_title: &str) {
        match result {
            Ok(()) => {
                // `refresh` stops trusting this folder and everything inside
                // it, then reads it again.
                let _ = self.refresh().await;
            }
            Err(e) => {
                let _ = self.fm.sender().send(FmPanelInput::OpFailed {
                    title: fail_title.to_string(),
                    message: e.to_string(),
                });
            }
        }
    }

    pub async fn mkdir(&self, parent: String, name: String) {
        let rel = self.state.resolve_relative(&parent);
        let r = self
            .state
            .active_provider()
            .create_directory(rel, name, None)
            .await;
        self.finish_mutation(r, "Create Directory Failed").await;
    }

    pub async fn delete(&self, paths: Vec<String>) {
        let rel: Vec<String> = paths
            .iter()
            .map(|p| self.state.resolve_relative(p))
            .collect();
        let r = self.state.active_provider().delete_entries(rel).await;
        self.finish_mutation(r, "Delete Failed").await;
    }

    pub async fn rename(&self, old_path: String, new_path: String) {
        let (o, n) = (
            self.state.resolve_relative(&old_path),
            self.state.resolve_relative(&new_path),
        );
        let r = self.state.active_provider().rename_entry(o, n).await;
        self.finish_mutation(r, "Rename Failed").await;
    }

    pub async fn chmod(&self, path: String, mode: u32) {
        let rel = self.state.resolve_relative(&path);
        let r = self
            .state
            .active_provider()
            .set_permissions(rel, mode)
            .await;
        self.finish_mutation(r, "Change Permissions Failed").await;
    }

    pub async fn duplicate(&self, src: String, dst: String) {
        let (s, d) = (
            self.state.resolve_relative(&src),
            self.state.resolve_relative(&dst),
        );
        let r = transfer_core::unattended::duplicate(self.state.active_provider(), &s, &d).await;
        self.finish_mutation(r, "Duplicate Failed").await;
    }

    pub async fn handle_output(&self, out: FmPanelOutput) -> Option<FmPanelOutput> {
        match out {
            FmPanelOutput::NavigateEnter(name) => {
                let _ = self.enter(&name).await;
                None
            }
            FmPanelOutput::NavigateUp => {
                let _ = self.go_up().await;
                None
            }
            FmPanelOutput::CellToggled {
                dir,
                name,
                column,
                ticked,
            } => {
                // Only the plugin knows what the cell reads as now, so list again.
                let provider = self.state.active_provider();
                let relative = self.state.resolve_relative(&dir);
                if provider.toggle_cell(&relative, &name, &column, ticked) {
                    let _ = self.refresh().await;
                }
                None
            }
            FmPanelOutput::NavigateLevel(idx) => {
                let _ = self.go_to_level(idx).await;
                None
            }
            FmPanelOutput::NavigateTyped(input) => {
                if let Ok(false) = self.navigate_typed(input).await {
                    let _ = self.fm.sender().send(FmPanelInput::AddressNotResolved);
                }
                None
            }
            FmPanelOutput::HistoryBack => {
                let _ = self.go_back().await;
                None
            }
            FmPanelOutput::HistoryForward => {
                let _ = self.go_forward().await;
                None
            }
            FmPanelOutput::Refresh => {
                let _ = self.refresh().await;
                None
            }
            FmPanelOutput::Mkdir { parent, name } => {
                self.mkdir(parent, name).await;
                None
            }
            FmPanelOutput::Delete { paths, .. } => {
                self.delete(paths).await;
                None
            }
            FmPanelOutput::Rename { old_path, new_path } => {
                self.rename(old_path, new_path).await;
                None
            }
            FmPanelOutput::Chmod { path, mode } => {
                self.chmod(path, mode).await;
                None
            }
            FmPanelOutput::Duplicate { src, dst } => {
                self.duplicate(src, dst).await;
                None
            }
            FmPanelOutput::StateChanged {
                selected, cursor, ..
            } => {
                *self.selection.borrow_mut() = selected;
                self.state.set_selected(cursor);
                None
            }
            FmPanelOutput::ViewModeChanged(_) | FmPanelOutput::SortChanged { .. } => None,
            other => Some(other),
        }
    }

    pub async fn goto(&self, path: String) {
        let _ = self.navigate_typed(path).await;
    }

    pub fn start_rename(&self) {
        let _ = self.fm.sender().send(FmPanelInput::StartRename);
    }

    pub fn request_create_dir(&self) {
        let _ = self.fm.sender().send(FmPanelInput::RequestCreateDir);
    }

    pub fn request_delete(&self) {
        let _ = self.fm.sender().send(FmPanelInput::RequestDelete);
    }

    pub fn show_filter_bar(&self) {
        let _ = self.fm.sender().send(FmPanelInput::ShowFilterBar);
    }

    pub fn re_render(&self) {
        let _ = self.fm.sender().send(FmPanelInput::ReRender);
    }

    pub fn set_view_mode(&self, mode: String) {
        let _ = self.fm.sender().send(FmPanelInput::SetViewMode(mode));
    }

    pub fn current_path_string(&self) -> String {
        self.state.path.borrow().absolute_path()
    }

    pub fn provider(&self) -> Rc<dyn FileSystemRpc> {
        Rc::new(RoutingProvider::snapshot(&self.state))
    }

    pub fn provider_for(&self, path: &str) -> Rc<dyn FileSystemRpc> {
        Rc::new(self.state.provider_for(path))
    }

    pub fn window(&self) -> Option<gtk::Window> {
        use gtk::prelude::{Cast, WidgetExt};
        self.fm
            .widget()
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok())
    }

    pub fn config(&self) -> AppConfig {
        self.config.clone()
    }

    pub fn show_hidden_config_key(&self) -> String {
        let shared = self
            .config
            .get::<bool>("ui.show_hidden_files_shared")
            .unwrap_or(true);
        if shared || self.panel_id == "default" {
            "ui.show_hidden_files".to_string()
        } else {
            format!("ui.show_hidden_files_{}", self.panel_id)
        }
    }

    fn icon_size_key(&self) -> String {
        if self.panel_id == "default" {
            "ui.fm_grid_icon_size".to_string()
        } else {
            format!("ui.fm_grid_icon_size_{}", self.panel_id)
        }
    }

    pub fn view_mode(&self) -> String {
        match self.config.get::<u32>(&self.icon_size_key()).unwrap_or(80) {
            30 => "list",
            40 => "small",
            _ => "large",
        }
        .to_string()
    }

    pub fn should_skip_entry(&self, name: &str) -> bool {
        let show_hidden = self
            .config
            .get::<bool>(&self.show_hidden_config_key())
            .unwrap_or(false);
        !show_hidden && cfg!(unix) && name.starts_with('.')
    }

    pub fn set_sort(&self, column: String, descending: bool) {
        let _ = self
            .fm
            .sender()
            .send(FmPanelInput::SetSort { column, descending });
    }

    pub fn current_resource_id(&self) -> String {
        self.resource_id.borrow().clone()
    }

    /// The key of the row this mount was opened from. Asked of the foot of the path:
    /// inside an archive on a server the active filesystem came from no row at all.
    pub fn mount_key(&self) -> Option<String> {
        self.state.path.borrow().levels()[0].fs.connection_id()
    }

    /// What the mount calls itself, for whoever must show it when no row claims it.
    pub fn mount_name(&self) -> Option<String> {
        self.state.path.borrow().levels()[0].fs.display_name()
    }

    /// The picture the mount brought, if it brought one.
    pub fn mount_icon_svg(&self) -> Option<String> {
        let nav = self.state.path.borrow();
        let root = &nav.levels()[0];
        root.fs.get_icon_svg(&root.relative_path)
    }

    pub fn core_selected_name(&self) -> Option<String> {
        let nav = self.state.path.borrow();
        let abs = nav.absolute_path();
        nav.active()
            .selected
            .clone()
            .or_else(|| self.state.get_last_selected(&abs))
    }

    pub fn set_clipboard_state(&self, count: usize, mine: bool, cut: bool) {
        let _ = self
            .fm
            .sender()
            .send(gtk_fm_ui::FmPanelInput::ClipboardState { count, mine, cut });
    }

    pub fn panel_id(&self) -> &str {
        &self.panel_id
    }

    pub fn current_entry_names(&self) -> Vec<String> {
        self.state
            .path
            .borrow()
            .active()
            .entries()
            .iter()
            .map(|e| e.name.clone())
            .collect()
    }

    pub fn chosen(&self) -> Vec<RemoteFileEntry> {
        let mut chosen = self.selected_rows();
        chosen.retain(|entry| entry.name != "..");
        chosen
    }

    fn selected_rows(&self) -> Vec<RemoteFileEntry> {
        let entries = self.state.path.borrow().active().entries();
        let listed: std::collections::HashMap<&str, &RemoteFileEntry> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry))
            .collect();
        self.selection
            .borrow()
            .iter()
            .map(|(name, is_dir)| match listed.get(name.as_str()) {
                Some(&entry) => RemoteFileEntry {
                    is_dir: *is_dir,
                    ..entry.clone()
                },
                None => RemoteFileEntry {
                    name: name.clone(),
                    is_dir: *is_dir,
                    ..Default::default()
                },
            })
            .collect()
    }

    pub fn selected_entries(&self) -> Vec<FileEntry> {
        use chrono::TimeZone;
        let dir = self.state.path.borrow().absolute_path();
        self.selected_rows()
            .into_iter()
            .map(|row| {
                let date = match chrono::Local.timestamp_opt(row.modified as i64, 0) {
                    chrono::LocalResult::Single(dt) if row.modified != 0 => {
                        dt.format("%Y-%m-%d %H:%M:%S").to_string()
                    }
                    _ => String::new(),
                };
                let full = join_display(&dir, &row.name);
                let entry = FileEntry::new(
                    &row.name,
                    &full,
                    row.is_dir,
                    row.size,
                    &date,
                    row.permissions,
                );
                entry.set_extra(row.extra);
                entry
            })
            .collect()
    }

    pub fn set_on_navigated(&self, f: impl Fn() + 'static) {
        self.state.set_on_changed(f);
    }

    pub fn refresh_spawned(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let _ = this.refresh().await;
        });
    }

    pub fn open_path(self: &Rc<Self>, path: String) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            this.goto(path).await;
        });
    }

    pub fn go_up_spawned(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let _ = this.go_up().await;
        });
    }

    pub fn cancel_editing(&self) {
        let _ = self.fm.sender().send(FmPanelInput::CancelEditing);
    }

    pub fn grab_focus(&self) {
        let _ = self.fm.sender().send(FmPanelInput::GrabFocus);
    }

    pub fn set_show_selector_fn(&self, f: impl Fn(bool) + 'static) {
        *self.show_selector_fn.borrow_mut() = Some(Box::new(f));
    }

    pub fn switch_to_selector(&self, show: bool) {
        self.state.showing_selector.set(show);
        if let Some(f) = self.show_selector_fn.borrow().as_ref() {
            f(show);
        }
    }

    pub fn is_showing_selector(&self) -> bool {
        self.state.showing_selector.get()
    }

    pub fn sync_selector_state(&self, is_selector: bool) {
        self.state.showing_selector.set(is_selector);
    }

    pub fn can_go_back(&self) -> bool {
        self.state.can_go_back()
    }

    pub fn can_go_forward(&self) -> bool {
        self.state.can_go_forward()
    }

    pub fn clear_history(&self) {
        self.state.clear_history_state();
        self.render();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use panel_core::nav::PathLevel;

    struct Dummy;
    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for Dummy {}

    fn rp(display_prefix: &str, rel_prefix: &str) -> RoutingProvider {
        RoutingProvider::from_parts(
            Rc::new(Dummy),
            display_prefix.to_string(),
            rel_prefix.to_string(),
        )
    }

    #[test]
    fn resolve_strips_archive_display_prefix_to_archive_relative() {
        let r = rp("/linux.txt.zip", "/");
        assert_eq!(r.resolve("/linux.txt.zip/readme.txt"), "/readme.txt");
        assert_eq!(r.resolve("/linux.txt.zip/sub/a.txt"), "/sub/a.txt");
        assert_eq!(r.resolve("/linux.txt.zip"), "/");
    }

    #[test]
    fn resolve_from_a_subdir_inside_the_archive() {
        let r = rp("/linux.txt.zip/sub", "/sub");
        assert_eq!(r.resolve("/linux.txt.zip/sub/a.txt"), "/sub/a.txt");
        assert_eq!(
            r.resolve("/linux.txt.zip/sub/deep/b.txt"),
            "/sub/deep/b.txt"
        );
    }

    #[test]
    fn resolve_is_identity_on_a_plain_local_dir() {
        let r = rp("/home/me/docs", "/home/me/docs");
        assert_eq!(
            r.resolve("/home/me/docs/file.txt"),
            "/home/me/docs/file.txt"
        );
        let root = rp("/", "/");
        assert_eq!(root.resolve("/etc/hosts"), "/etc/hosts");
    }

    fn segments(names: &[&str]) -> Vec<panel_core::PathSegment> {
        names
            .iter()
            .map(|n| panel_core::PathSegment {
                name: (*n).to_string(),
                path: String::new(),
            })
            .collect()
    }

    // resolve() only works while nav.absolute_path() and build_path_string agree on the prefix.
    fn panel_round_trip(dir_names: &[&str], file: &str) -> (String, String) {
        let base: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let levels = panel_core::nav::build_levels(&segments(dir_names), base.clone());
        let nav = panel_core::nav::NavPath::from_levels(levels, base.clone());

        let display_prefix = nav.absolute_path();
        let rel_prefix = nav.active().relative_path.clone();

        let mut parts: Vec<String> = display_prefix
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        parts.push(file.to_string());
        let entry_path = gtk_fm_ui::utils::build_path_string(&parts);

        let r = RoutingProvider::from_parts(base, display_prefix, rel_prefix);
        let mut expected = dir_names.to_vec();
        expected.push(file);
        (
            r.resolve(&entry_path),
            panel_core::build_segments_to_path(&segments(&expected)),
        )
    }

    #[test]
    fn a_panel_display_path_round_trips_to_the_level_relative_path() {
        let (got, want) = panel_round_trip(&["home", "me", "docs"], "file.txt");
        assert_eq!(got, want);
    }

    #[test]
    fn a_drive_rooted_panel_path_round_trips_without_doubling() {
        let (got, want) = panel_round_trip(&["C:", "msys64", "home"], "file.txt");
        assert_eq!(got, want);
    }

    // The F3 path: PanelRouter::selected_entries builds the entry path with join_display.
    fn selection_round_trip(dir_names: &[&str], file: &str) -> (String, String) {
        let base: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let levels = panel_core::nav::build_levels(&segments(dir_names), base.clone());
        let nav = panel_core::nav::NavPath::from_levels(levels, base.clone());

        let dir = nav.absolute_path();
        let rel_prefix = nav.active().relative_path.clone();
        let entry_path = join_display(&dir, file);

        let r = RoutingProvider::from_parts(base, dir, rel_prefix);
        let mut expected = dir_names.to_vec();
        expected.push(file);
        (
            r.resolve(&entry_path),
            panel_core::build_segments_to_path(&segments(&expected)),
        )
    }

    #[test]
    fn a_selected_entry_resolves_to_the_level_relative_path() {
        let (got, want) = selection_round_trip(&["home", "me", "docs"], "file.txt");
        assert_eq!(got, want);
    }

    #[test]
    fn a_drive_rooted_selection_resolves_to_a_path_the_local_fs_accepts() {
        let (got, want) = selection_round_trip(&["C:", "msys64", "home"], "file.txt");
        assert_eq!(got, want);
    }

    #[test]
    fn resolve_collapses_duplicated_and_trailing_slashes() {
        let r = rp("/linux.txt.zip", "/");
        assert_eq!(r.resolve("/linux.txt.zip//sub///a.txt"), "/sub/a.txt");
        assert_eq!(r.resolve("/linux.txt.zip/sub/"), "/sub");
        assert_eq!(r.resolve("/linux.txt.zip/"), "/");

        let deep = rp("/linux.txt.zip/sub", "/sub");
        assert_eq!(
            deep.resolve("/linux.txt.zip/sub//deep//b.txt"),
            "/sub/deep/b.txt"
        );
    }

    #[test]
    fn resolve_of_the_mount_point_itself_is_the_level_root() {
        let r = rp("/docs/a.zip/sub", "/sub");
        assert_eq!(r.resolve("/docs/a.zip/sub"), "/sub");
        assert_eq!(r.resolve("/docs/a.zip/sub/"), "/sub");
    }

    #[test]
    fn resolve_of_an_empty_path_is_the_level_root() {
        assert_eq!(rp("/a.zip", "/").resolve(""), "/");
        assert_eq!(rp("/a.zip/sub", "/sub").resolve(""), "/sub");
    }

    #[test]
    fn resolve_of_the_display_root_from_a_deeper_level_is_that_level() {
        let r = rp("/a.zip/sub", "/sub");
        assert_eq!(r.resolve("/"), "/sub");
    }

    #[test]
    fn resolve_keeps_dot_dot_segments_verbatim() {
        let r = rp("/a.zip/sub", "/sub");
        assert_eq!(r.resolve("/a.zip/sub/../other/x"), "/sub/../other/x");
        assert_eq!(r.resolve("/a.zip/sub/."), "/sub/.");
    }

    #[test]
    fn resolve_keeps_a_backslash_inside_one_component() {
        let r = rp("/a.zip", "/");
        assert_eq!(r.resolve("/a.zip/dir\\file.txt"), "/dir\\file.txt");
        assert_eq!(r.resolve("/a.zip/C:\\win\\file"), "/C:\\win\\file");
    }

    #[test]
    fn resolve_of_a_level_zero_path_is_left_untouched() {
        let r = rp("/docs/a.zip", "/");
        assert_eq!(r.resolve("/docs/readme.txt"), "/docs/readme.txt");
        assert_eq!(r.resolve("/docs/a.zip/readme.txt"), "/readme.txt");
    }

    #[test]
    fn resolve_inside_nested_archives_strips_the_whole_display_prefix() {
        let r = rp("/docs/outer.zip/inner.tar.gz/deep", "/deep");
        assert_eq!(
            r.resolve("/docs/outer.zip/inner.tar.gz/deep/f.txt"),
            "/deep/f.txt"
        );
        assert_eq!(
            r.resolve("/docs/outer.zip/inner.tar.gz/deep/d/f.txt"),
            "/deep/d/f.txt"
        );

        let at_mount = rp("/docs/outer.zip/inner.tar.gz", "/");
        assert_eq!(
            at_mount.resolve("/docs/outer.zip/inner.tar.gz/f.txt"),
            "/f.txt"
        );
    }

    #[test]
    fn resolve_preserves_unicode_and_spaces_in_names() {
        let r = rp("/архив.zip", "/");
        assert_eq!(
            r.resolve("/архив.zip/документы/файл 1.txt"),
            "/документы/файл 1.txt"
        );
        assert_eq!(r.resolve("/архив.zip/🙂 dir/🙂.bin"), "/🙂 dir/🙂.bin");
    }

    #[test]
    fn resolve_preserves_order_of_a_very_deep_path() {
        let deep: String = (0..100).map(|i| format!("/d{}", i)).collect();
        let r = rp("/mnt/big.zip", "/");
        assert_eq!(
            r.resolve(&format!("/mnt/big.zip{}/f.txt", deep)),
            format!("{}/f.txt", deep)
        );
    }

    #[test]
    fn resolve_with_an_empty_relative_prefix_yields_the_display_tail() {
        let r = RoutingProvider::from_parts(Rc::new(Dummy), "/a.zip".to_string(), String::new());
        assert_eq!(r.rel_prefix(), "");
        assert_eq!(r.resolve("/a.zip/sub/x.txt"), "/sub/x.txt");
        assert_eq!(r.resolve("/a.zip"), "/");
    }

    #[test]
    fn resolve_tolerates_a_display_prefix_with_a_trailing_slash() {
        let r = rp("/a.zip/", "/");
        assert_eq!(r.resolve("/a.zip/sub/x.txt"), "/sub/x.txt");
    }

    struct Recorder {
        calls: RefCell<Vec<String>>,
    }

    impl Recorder {
        fn new() -> Rc<Self> {
            Rc::new(Self {
                calls: RefCell::new(Vec::new()),
            })
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl FileSystemRpc for Recorder {
        async fn list_dir(
            &self,
            path: String,
        ) -> Result<Vec<fm_core::rpc::RemoteFileEntry>, AppError> {
            self.calls.borrow_mut().push(format!("list_dir {}", path));
            Ok(Vec::new())
        }
        async fn create_directory(
            &self,
            parent_path: String,
            dir_name: String,
            _permissions: Option<u32>,
        ) -> Result<(), AppError> {
            self.calls
                .borrow_mut()
                .push(format!("mkdir {} | {}", parent_path, dir_name));
            Ok(())
        }
        async fn delete_entries(&self, paths: Vec<String>) -> Result<(), AppError> {
            self.calls
                .borrow_mut()
                .push(format!("delete {}", paths.join(" ")));
            Ok(())
        }
        async fn rename_entry(&self, path: String, new_path: String) -> Result<(), AppError> {
            self.calls
                .borrow_mut()
                .push(format!("rename {} -> {}", path, new_path));
            Ok(())
        }
        fn request_file_download(&self, file_path: String, _transfer_id: uuid::Uuid) {
            self.calls
                .borrow_mut()
                .push(format!("download {}", file_path));
        }
        async fn read_at(
            &self,
            path: String,
            offset: u64,
            len: usize,
        ) -> Result<Vec<u8>, AppError> {
            self.calls
                .borrow_mut()
                .push(format!("read_at {} @{} +{}", path, offset, len));
            Ok(Vec::new())
        }
        async fn write_at(&self, path: String, offset: u64, data: Vec<u8>) -> Result<(), AppError> {
            self.calls
                .borrow_mut()
                .push(format!("write_at {} @{} +{}", path, offset, data.len()));
            Ok(())
        }
        async fn set_file_length(&self, path: String, len: u64) -> Result<(), AppError> {
            self.calls
                .borrow_mut()
                .push(format!("set_len {} = {}", path, len));
            Ok(())
        }
        fn supports_offset_io(&self) -> bool {
            true
        }
        fn plugin_scope(&self) -> Option<String> {
            Some(".zip".to_string())
        }

        fn toggle_cell(&self, dir: &str, name: &str, column: &str, ticked: bool) -> bool {
            self.calls
                .borrow_mut()
                .push(format!("toggle_cell {dir} {name} {column} {ticked}"));
            true
        }

        fn extra_columns(&self) -> Vec<fm_core::rpc::ColumnSpec> {
            vec![fm_core::rpc::ColumnSpec {
                key: "status".to_string(),
                title: "Status".to_string(),
                width: Some(120),
                kind: fm_core::rpc::ColumnKind::Text,
            }]
        }
        fn is_local(&self) -> bool {
            true
        }
        fn is_read_only(&self) -> bool {
            true
        }
        fn is_root_fs(&self) -> bool {
            true
        }
        fn connection_id(&self) -> Option<String> {
            Some("conn-7".to_string())
        }
        fn display_name(&self) -> Option<String> {
            Some("recorder".to_string())
        }
        fn get_icon(&self, path: &str) -> String {
            format!("icon:{}", path)
        }
    }

    fn recording(display_prefix: &str, rel_prefix: &str) -> (Rc<Recorder>, RoutingProvider) {
        let rec = Recorder::new();
        let rp = RoutingProvider::from_parts(
            rec.clone(),
            display_prefix.to_string(),
            rel_prefix.to_string(),
        );
        (rec, rp)
    }

    #[test]
    fn list_dir_reaches_the_inner_provider_with_a_level_relative_path() {
        let (rec, r) = recording("/docs/a.zip/sub", "/sub");
        let res = futures::executor::block_on(r.list_dir("/docs/a.zip/sub/inner".to_string()));
        assert!(res.is_ok());
        assert_eq!(rec.calls(), vec!["list_dir /sub/inner".to_string()]);
    }

    #[test]
    fn delete_entries_resolves_every_path_of_the_batch() {
        let (rec, r) = recording("/a.zip/sub", "/sub");
        let _ = futures::executor::block_on(r.delete_entries(vec![
            "/a.zip/sub/a.txt".to_string(),
            "/a.zip/sub//b.txt".to_string(),
        ]));
        assert_eq!(
            rec.calls(),
            vec!["delete /sub/a.txt /sub/b.txt".to_string()]
        );
    }

    #[test]
    fn rename_entry_resolves_both_sides() {
        let (rec, r) = recording("/a.zip/sub", "/sub");
        let _ = futures::executor::block_on(r.rename_entry(
            "/a.zip/sub/old.txt".to_string(),
            "/a.zip/sub/new.txt".to_string(),
        ));
        assert_eq!(
            rec.calls(),
            vec!["rename /sub/old.txt -> /sub/new.txt".to_string()]
        );
    }

    #[test]
    fn create_directory_resolves_the_parent_but_not_the_new_name() {
        let (rec, r) = recording("/a.zip/sub", "/sub");
        let _ = futures::executor::block_on(r.create_directory(
            "/a.zip/sub".to_string(),
            "new/name".to_string(),
            None,
        ));
        assert_eq!(rec.calls(), vec!["mkdir /sub | new/name".to_string()]);
    }

    #[test]
    fn request_file_download_resolves_the_display_path() {
        let (rec, r) = recording("/a.zip/sub", "/sub");
        r.request_file_download("/a.zip/sub/f.bin".to_string(), uuid::Uuid::nil());
        assert_eq!(rec.calls(), vec!["download /sub/f.bin".to_string()]);
    }

    #[test]
    fn capability_queries_are_delegated_to_the_inner_provider() {
        let (_rec, r) = recording("/a.zip", "/");
        assert!(r.is_local());
        assert!(r.is_read_only());
        assert!(r.is_root_fs());
        assert_eq!(r.connection_id().as_deref(), Some("conn-7"));
        assert_eq!(r.display_name().as_deref(), Some("recorder"));
        assert!(r.get_icon("/a.zip/x.txt").starts_with("icon:"));
    }

    #[test]
    fn inner_returns_the_wrapped_provider_itself() {
        let inner: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let r = RoutingProvider::from_parts(inner.clone(), "/a.zip".to_string(), "/".to_string());
        assert!(Rc::ptr_eq(&r.inner(), &inner));
        assert_eq!(r.display_prefix(), "/a.zip");
        assert_eq!(r.rel_prefix(), "/");
    }

    fn state_with(levels: Vec<PathLevel>) -> Rc<RouterState> {
        let base: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let state = Rc::new(RouterState::new(base.clone(), base, "/".to_string()));
        for l in levels {
            state.path.borrow_mut().push(l);
        }
        state
    }

    #[test]
    fn snapshot_of_an_untouched_panel_is_rooted() {
        let state = state_with(Vec::new());
        let snap = RoutingProvider::snapshot(&state);
        assert_eq!(snap.display_prefix(), "/");
        assert_eq!(snap.rel_prefix(), "/");
        assert_eq!(snap.resolve("/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn snapshot_takes_the_active_level_provider_and_prefixes() {
        let local: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let archive: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let state = state_with(vec![
            PathLevel::new("docs", "/docs", local.clone()),
            PathLevel::new("a.zip", "/", archive.clone()),
            PathLevel::new("sub", "/sub", archive.clone()),
        ]);
        let snap = RoutingProvider::snapshot(&state);
        assert_eq!(snap.display_prefix(), "/docs/a.zip/sub");
        assert_eq!(snap.rel_prefix(), "/sub");
        assert!(Rc::ptr_eq(&snap.inner(), &archive));
        assert_eq!(snap.resolve("/docs/a.zip/sub/f.txt"), "/sub/f.txt");
    }

    #[test]
    fn snapshot_is_frozen_against_later_navigation() {
        let archive: Rc<dyn FileSystemRpc> = Rc::new(Dummy);
        let state = state_with(vec![PathLevel::new("a.zip", "/", archive.clone())]);
        let snap = RoutingProvider::snapshot(&state);

        state
            .path
            .borrow_mut()
            .push(PathLevel::new("sub", "/sub", archive.clone()));
        state
            .path
            .borrow_mut()
            .push(PathLevel::new("deeper", "/sub/deeper", archive));

        assert_eq!(snap.display_prefix(), "/a.zip");
        assert_eq!(snap.rel_prefix(), "/");
        assert_eq!(snap.resolve("/a.zip/f.txt"), "/f.txt");
    }

    #[test]
    fn join_display_from_the_root_directory_does_not_double_the_slash() {
        assert_eq!(join_display("/", "etc"), "/etc");
        assert_eq!(join_display("", "etc"), "/etc");
    }

    #[test]
    fn join_display_trims_and_collapses_separators() {
        assert_eq!(join_display("/a/b", "c.txt"), "/a/b/c.txt");
        assert_eq!(join_display("/a/b/", "c.txt"), "/a/b/c.txt");
        assert_eq!(join_display("/a//b", "c.txt"), "/a/b/c.txt");
        assert_eq!(join_display("/a/b", "файл 1.txt"), "/a/b/файл 1.txt");
    }
    #[test]
    fn offset_io_reaches_the_inner_provider_with_a_level_relative_path() {
        let (rec, r) = recording("/docs/a.zip/sub", "/sub");
        let _ = futures::executor::block_on(r.read_at("/docs/a.zip/sub/x.bin".to_string(), 16, 4));
        let _ = futures::executor::block_on(r.write_at(
            "/docs/a.zip/sub/x.bin".to_string(),
            32,
            vec![0u8; 8],
        ));
        let _ =
            futures::executor::block_on(r.set_file_length("/docs/a.zip/sub/x.bin".to_string(), 64));
        assert_eq!(
            rec.calls(),
            vec![
                "read_at /sub/x.bin @16 +4".to_string(),
                "write_at /sub/x.bin @32 +8".to_string(),
                "set_len /sub/x.bin = 64".to_string(),
            ]
        );
    }

    #[test]
    fn offset_io_support_is_forwarded_from_the_inner_provider() {
        let (_rec, r) = recording("/a.zip", "/");
        assert!(r.supports_offset_io());
        let dummy = RoutingProvider::from_parts(Rc::new(Dummy), String::new(), String::new());
        assert!(!dummy.supports_offset_io());
    }

    #[test]
    fn a_cell_click_reaches_the_inner_provider_with_a_level_relative_path() {
        let (rec, r) = recording("/docs/a.zip/sub", "/sub");
        assert!(r.toggle_cell("/sub", "one.flac", "fetch", true));
        assert_eq!(
            rec.calls(),
            vec!["toggle_cell /sub one.flac fetch true".to_string()]
        );
    }

    #[test]
    fn a_plain_provider_takes_no_cell_clicks() {
        let dummy = RoutingProvider::from_parts(Rc::new(Dummy), String::new(), String::new());
        assert!(!dummy.toggle_cell("/", "a", "b", true));
    }

    #[test]
    fn the_mounts_scope_is_forwarded_from_the_inner_provider() {
        let (_rec, r) = recording("/a.zip", "/");
        assert_eq!(r.plugin_scope().as_deref(), Some(".zip"));
        let dummy = RoutingProvider::from_parts(Rc::new(Dummy), String::new(), String::new());
        assert!(dummy.plugin_scope().is_none());
    }

    #[test]
    fn extra_columns_are_forwarded_from_the_inner_provider() {
        let (_rec, r) = recording("/a.zip", "/");
        let cols = r.extra_columns();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].key, "status");
        assert_eq!(cols[0].width, Some(120));
        let dummy = RoutingProvider::from_parts(Rc::new(Dummy), String::new(), String::new());
        assert!(dummy.extra_columns().is_empty());
    }
}
