use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use fm_core::rpc::FileSystemRpc;
use transfer_core::unattended::{
    carry_out_prepared, listed, prepare, LeftOut, Prepared, Request, Standing,
};
use transfer_core::ErrorAction;

use crate::app::App;
use crate::overlay::{ConfirmAction, InputAction, Overlay};
use crate::util::join_rel;

pub(crate) type Job = std::pin::Pin<Box<dyn std::future::Future<Output = Finished>>>;

pub(crate) struct Checked {
    src: Rc<dyn FileSystemRpc>,
    dest: Rc<dyn FileSystemRpc>,
    request: Request,
    prepared: Prepared,
}

pub(crate) enum Finished {
    Checked(Box<Checked>),
    Carried(bool, Result<Vec<LeftOut>, common::AppError>),
}

impl App {
    pub(crate) fn prompt_mkdir(&mut self) {
        self.overlay = Overlay::Input {
            title: "Create directory".into(),
            value: String::new(),
            action: InputAction::MkDir,
        };
    }

    pub(crate) fn prompt_rename(&mut self) {
        let Some(row) = self.panes[self.active].selected_row() else {
            return;
        };
        if row.is_parent {
            return;
        }
        let dir = self.panes[self.active].active_relative();
        let old_rel = join_rel(&dir, &row.name);
        self.overlay = Overlay::Input {
            title: "Rename".into(),
            value: row.name,
            action: InputAction::Rename { old_rel, dir },
        };
    }

    pub(crate) fn prompt_delete(&mut self) {
        let chosen = self.panes[self.active].chosen();
        if chosen.is_empty() {
            return;
        }
        let dir = self.panes[self.active].active_relative();
        let rels: Vec<String> = chosen.iter().map(|r| join_rel(&dir, &r.name)).collect();
        let message = match chosen.as_slice() {
            [one] => format!("Delete \"{}\"?", one.name),
            many => format!("Delete {} marked items?", many.len()),
        };
        self.overlay = Overlay::Confirm {
            title: "Delete".into(),
            message,
            action: ConfirmAction::Delete { rels },
        };
    }

    pub(crate) fn prompt_transfer(&mut self, move_it: bool) {
        let chosen = self.panes[self.active].chosen();
        if chosen.is_empty() {
            return;
        }
        let other = &self.panes[self.active ^ 1].core;
        let src_dir = self.panes[self.active].active_relative();
        let paths = chosen.iter().map(|r| join_rel(&src_dir, &r.name)).collect();
        let dst_abs = other.path.borrow().absolute_path();
        let verb = verb(move_it);
        let message = match chosen.as_slice() {
            [one] => format!("{verb} \"{}\" to {dst_abs}?", one.name),
            many => format!("{verb} {} marked items to {dst_abs}?", many.len()),
        };
        self.overlay = Overlay::Confirm {
            title: verb.into(),
            message,
            action: ConfirmAction::Transfer { move_it, paths },
        };
    }

    pub(crate) async fn do_mkdir(&mut self, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let core = self.panes[self.active].core.clone();
        let base = self.panes[self.active].active_relative();
        match core
            .active_provider()
            .create_directory(base, name, None)
            .await
        {
            Ok(_) => {
                let _ = core.refresh().await;
            }
            Err(e) => self.set_message("Create directory failed", e.to_string()),
        }
    }

    pub(crate) async fn do_rename(&mut self, old_rel: String, dir: String, new_name: String) {
        let new_name = new_name.trim().to_string();
        if new_name.is_empty() {
            return;
        }
        let core = self.panes[self.active].core.clone();
        let new_rel = join_rel(&dir, &new_name);
        match core.active_provider().rename_entry(old_rel, new_rel).await {
            Ok(_) => {
                let _ = core.refresh().await;
                self.active_pane().select_name(&new_name);
            }
            Err(e) => self.set_message("Rename failed", e.to_string()),
        }
    }

    pub(crate) async fn do_delete(&mut self, rels: Vec<String>) {
        let core = self.panes[self.active].core.clone();
        match core.active_provider().delete_entries(rels).await {
            Ok(_) => {
                let _ = core.refresh().await;
            }
            Err(e) => self.set_message("Delete failed", e.to_string()),
        }
    }

    pub(crate) fn check_transfer(&mut self, move_it: bool, paths: Vec<String>) {
        let src = self.panes[self.active].core.active_provider();
        let dest = self.panes[self.active ^ 1].core.active_provider();
        let request = Request {
            paths,
            dest_parent: self.panes[self.active ^ 1].active_relative(),
            is_move: move_it,
            on_error: ErrorAction::Abort,
            cancellation_flag: Arc::new(AtomicBool::new(false)),
        };
        self.start(request, |request, _| {
            Box::pin(async move {
                match prepare(&src, &dest, &request).await {
                    Ok(prepared) => Finished::Checked(Box::new(Checked {
                        src,
                        dest,
                        request,
                        prepared,
                    })),
                    Err(why) => Finished::Carried(move_it, Err(why)),
                }
            })
        });
    }

    pub(crate) fn run_transfer(&mut self, checked: Checked) {
        let Checked {
            src,
            dest,
            request,
            prepared,
        } = checked;
        self.start(request, |request, standing| {
            Box::pin(async move {
                let is_move = request.is_move;
                let carried = carry_out_prepared(src, dest, prepared, request, |now| {
                    *standing.borrow_mut() = now.clone();
                })
                .await;
                Finished::Carried(is_move, carried)
            })
        });
    }

    fn start(
        &mut self,
        request: Request,
        work: impl FnOnce(Request, Rc<RefCell<Standing>>) -> Job,
    ) {
        if self.job.is_some() {
            return self.set_message("Busy", "Another copy or move is still running.");
        }
        let standing = Rc::new(RefCell::new(Standing::default()));
        self.overlay = Overlay::Transfer {
            title: verb(request.is_move).into(),
            standing: standing.clone(),
            cancel: request.cancellation_flag.clone(),
        };
        self.job = Some(work(request, standing));
    }

    pub(crate) async fn on_finished(&mut self, finished: Finished) {
        if matches!(self.overlay, Overlay::Transfer { .. }) {
            self.overlay = Overlay::None;
        }
        match finished {
            Finished::Checked(checked) => match warning(&checked.prepared) {
                None => self.run_transfer(*checked),
                Some(message) => {
                    self.overlay = Overlay::Confirm {
                        title: format!("{} anyway", verb(checked.request.is_move)),
                        message,
                        action: ConfirmAction::Checked(checked),
                    }
                }
            },
            Finished::Carried(is_move, carried) => {
                for pane in &self.panes {
                    let _ = pane.core.refresh().await;
                }
                match carried {
                    Ok(left) if left.is_empty() => {}
                    Ok(left) => self.set_message("Left out", listed(&left)),
                    Err(common::AppError::Cancelled) => {}
                    Err(why) => {
                        self.set_message(&format!("{} failed", verb(is_move)), why.to_string())
                    }
                }
            }
        }
    }
}

fn warning(prepared: &Prepared) -> Option<String> {
    if prepared.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(folder) = &prepared.unchecked {
        parts.push(format!(
            "{folder} cannot be read: what is already there may be replaced"
        ));
    }
    if !prepared.replaces.is_empty() {
        parts.push(format!(
            "Already there and will be replaced:\n{}",
            listed(&prepared.replaces)
        ));
    }
    if !prepared.left_out().is_empty() {
        parts.push(format!("Will be skipped:\n{}", listed(prepared.left_out())));
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn verb(move_it: bool) -> &'static str {
    if move_it {
        "Move"
    } else {
        "Copy"
    }
}
