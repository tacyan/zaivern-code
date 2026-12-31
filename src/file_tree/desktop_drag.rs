//! Only hand a live tree drag to the OS at the window boundary. Inside the
//! window egui retains ownership (tree transfers and terminal path insertion).
use super::*;
#[cfg(target_os = "linux")]
mod linux;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
fn leaving(rect: egui::Rect, pos: Option<egui::Pos2>, gone: bool, down: bool) -> bool {
    down && pos.map_or(gone, |p| !rect.contains(p))
}

pub(super) fn top_level(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut result: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !result.iter().any(|p| path.starts_with(p)) {
            result.retain(|p| !p.starts_with(&path));
            result.push(path);
        }
    }
    result
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
const FINISHED: &str = "tree.os_drag.finished";

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl FileTree {
    // Native file drags do not consistently generate CursorMoved. Resolve
    // the actual drop point in client coordinates, including zoom and DPI.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn update_desktop_pointer(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        self.desktop_pointer =
            if ctx.input(|i| !i.raw.dropped_files.is_empty() || !i.raw.hovered_files.is_empty()) {
                Self::client_pointer(ctx, frame)
            } else {
                None
            };
    }

    #[cfg(target_os = "macos")]
    fn client_pointer(ctx: &egui::Context, frame: &eframe::Frame) -> Option<egui::Pos2> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = frame.window_handle().ok()?;
        let RawWindowHandle::AppKit(raw) = handle.as_raw() else {
            return None;
        };
        // SAFETY: eframe calls update on the AppKit main thread. The NSView
        // belongs to this live, borrowed frame and never escapes this call.
        let view = unsafe { raw.ns_view.cast::<objc2_app_kit::NSView>().as_ref() };
        let window = view.window()?;
        let p = view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
        let bounds = view.bounds();
        let y = p.y - bounds.origin.y;
        let y = if view.isFlipped() {
            y
        } else {
            bounds.size.height - y
        };
        Some(egui::pos2((p.x - bounds.origin.x) as f32, y as f32) / ctx.zoom_factor())
    }

    #[cfg(target_os = "windows")]
    fn client_pointer(ctx: &egui::Context, frame: &eframe::Frame) -> Option<egui::Pos2> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::{
            Foundation::POINT, Graphics::Gdi::ScreenToClient, UI::WindowsAndMessaging::GetCursorPos,
        };
        let handle = frame.window_handle().ok()?;
        let RawWindowHandle::Win32(raw) = handle.as_raw() else {
            return None;
        };
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: handle is borrowed from the active frame, and p is writable.
        unsafe {
            if GetCursorPos(&mut p) == 0 || ScreenToClient(raw.hwnd.get() as _, &mut p) == 0 {
                return None;
            }
        }
        Some(egui::pos2(p.x as f32, p.y as f32) / ctx.pixels_per_point())
    }

    // OLE/AppKit can consume mouse-up outside the source window.
    pub(crate) fn finish_desktop_drag(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        #[cfg(target_os = "linux")]
        {
            linux::input(ctx, raw);
            if let Some(result) = ctx.data_mut(|d| {
                d.remove_temp::<Option<Result<bool, String>>>(egui::Id::new(FINISHED))
                    .flatten()
            }) {
                match result {
                    Ok(true) => self.invalidate(),
                    Ok(false) => {}
                    Err(e) => eprintln!("{} ({e})", tr("tree.external_drag_failed")),
                }
            }
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let Some(dropped) = ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::new(FINISHED)))
            else {
                return;
            };
            if dropped {
                self.invalidate();
            }
            if ctx.input(|i| i.pointer.primary_down()) {
                raw.events.insert(
                    0,
                    egui::Event::PointerButton {
                        pos: egui::pos2(-1.0, -1.0),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: raw.modifiers,
                    },
                );
            }
        }
    }

    pub(crate) fn desktop_drag(
        &self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> Result<(), String> {
        let Some(source) = egui::DragAndDrop::payload::<PathBuf>(ctx) else {
            return Ok(());
        };
        let rect = ctx.screen_rect();
        if !ctx.input(|i| {
            leaving(
                rect,
                i.pointer.hover_pos(),
                i.events.contains(&egui::Event::PointerGone),
                i.pointer.primary_down(),
            ) && !i.key_pressed(Key::Escape)
        }) {
            return Ok(());
        }
        if root_for(&self.roots, &source).is_none() {
            return Ok(());
        }
        let paths = top_level(self.selection_targets(&source));
        if paths.is_empty() {
            return Ok(());
        }
        let copy = ctx.input(|i| copy_requested(i.modifiers));
        egui::DragAndDrop::clear_payload(ctx);
        ctx.stop_dragging();
        // Never copy bytes, resolve links, or delete a source ourselves. Only
        // the receiving file manager knows if a move actually succeeded.
        if paths
            .iter()
            .any(|p| !p.is_absolute() || p.to_str().is_none())
        {
            return Err(tr("tree.external_drag_failed"));
        }
        #[cfg(target_os = "linux")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match frame.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)) => {
                    linux::start(ctx, paths, copy)
                }
                _ => Err(tr("tree.external_drag_failed")),
            }
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let repaint = ctx.clone();
            let options = drag::Options {
                mode: if copy {
                    drag::DragMode::Copy
                } else {
                    drag::DragMode::CopyOrMove
                },
                ..Default::default()
            };
            drag::start_drag(
                frame,
                drag::DragItem::Files(paths),
                drag::Image::Raw(include_bytes!("../../assets/Zaivern.ico").to_vec()),
                move |result, _| {
                    repaint.data_mut(|d| {
                        d.insert_temp(
                            egui::Id::new(FINISHED),
                            matches!(result, drag::DragResult::Dropped),
                        )
                    });
                    repaint.request_repaint();
                },
                options,
            )
            .map_err(|err| format!("{} ({err})", tr("tree.external_drag_failed")))
        }
    }
}

/// Open a folder only after continuous hover. A skipped pass means the
/// pointer left the row, the drag ended, or the tree was hidden.
pub(super) fn spring_open(ctx: &egui::Context, path: &Path) {
    const DELAY: f64 = 0.7;
    let now = ctx.input(|i| i.time);
    let pass = ctx.cumulative_pass_nr();
    let id = egui::Id::new("tree.spring");
    let folder = dir_state_id(path);
    let start = ctx.data_mut(|d| {
        let state = d.get_temp_mut_or(id, (folder, pass, now));
        if state.0 != folder || pass.saturating_sub(state.1) > 1 {
            *state = (folder, pass, now);
        }
        state.1 = pass;
        state.2
    });
    let remaining = DELAY - (now - start);
    if remaining <= 0.0 {
        set_open(ctx, path, true);
        ctx.request_repaint();
    } else {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));
    }
}

pub(super) fn copy_requested(modifiers: egui::Modifiers) -> bool {
    modifiers.alt || (!cfg!(target_os = "macos") && modifiers.ctrl)
}

impl FileTree {
    // egui clears the payload at end_pass, after targets can process mouse-up.
    pub(crate) fn cancel_tree_drag(ctx: &egui::Context, raw: &mut egui::RawInput) {
        if !egui::DragAndDrop::has_payload_of_type::<PathBuf>(ctx) {
            return;
        }
        let before = raw.events.len();
        raw.events.retain(|event| {
            !matches!(
                event,
                egui::Event::Key {
                    key: Key::Escape,
                    pressed: true,
                    ..
                }
            )
        });
        if raw.events.len() != before {
            egui::DragAndDrop::clear_payload(ctx);
            ctx.stop_dragging();
        }
    }

    /// Finder/Explorer → tree. Consume the drop only over a real tree target.
    /// A foreign file is copied, never deleted. Keep the existing collision UI.
    pub(super) fn import_drop(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        dest: &Path,
        actions: &mut TreeActions,
    ) {
        let (hovering, dropped) = ui.input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                !i.raw.dropped_files.is_empty(),
            )
        });
        if !hovering && !dropped {
            return;
        }
        let Some(pos) = self
            .desktop_pointer
            .or_else(|| ui.input(|i| i.pointer.hover_pos()))
        else {
            return;
        };
        if !rect.intersect(ui.clip_rect()).contains(pos)
            || ui.ctx().layer_id_at(pos) != Some(ui.layer_id())
        {
            return;
        }
        if !dropped {
            if rect != ui.clip_rect() {
                ui.painter()
                    .rect_stroke(rect, 3.0, ui.visuals().selection.stroke);
            }
            return;
        }
        let files = ui.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        let paths = files.into_iter().filter_map(|f| f.path);
        self.import_paths(paths, dest, actions);
    }

    fn import_paths(
        &self,
        paths: impl Iterator<Item = PathBuf>,
        dest: &Path,
        actions: &mut TreeActions,
    ) {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for path in paths {
            if !seen.insert(path.clone()) || path.parent() == Some(dest) {
                continue;
            }
            if path.is_dir()
                && crate::pathx::canonical(dest).starts_with(crate::pathx::canonical(&path))
            {
                actions.notice = Some(tr("フォルダを自身の中へは移動できません"));
                continue;
            }
            match transfer_plan(&path, dest, Transfer::Copy, Numbering::Ask) {
                Ok(Some(item)) => items.push(item),
                Ok(None) => {}
                Err(msg) => actions.notice = Some(msg),
            }
        }
        if !items.is_empty() {
            actions.transfer = Some(TransferJob {
                items,
                kind: Transfer::Copy,
                from_drag: true,
                merge_root: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folder_needs_continuous_hover() {
        let ctx = egui::Context::default();
        let path = Path::new("folder");
        let hover = |time, over| {
            let raw = egui::RawInput {
                time: Some(time),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                if over {
                    spring_open(ctx, path);
                }
            });
            is_open(&ctx, path, false)
        };
        assert!(!hover(0.0, true));
        assert!(!hover(0.6, false));
        assert!(!hover(0.8, true));
        assert!(!hover(1.4, true));
        assert!(hover(1.6, true));
    }

    #[test]
    fn escape_cancels_before_release() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::ALT,
        });
        raw.events.push(egui::Event::PointerButton {
            pos: egui::Pos2::ZERO,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::ALT,
        });
        FileTree::cancel_tree_drag(&ctx, &mut raw);
        assert_eq!(raw.events.len(), 2);
        egui::DragAndDrop::set_payload(&ctx, PathBuf::from("写真.png"));
        FileTree::cancel_tree_drag(&ctx, &mut raw);
        assert!(!egui::DragAndDrop::has_payload_of_type::<PathBuf>(&ctx));
        assert!(matches!(
            raw.events.as_slice(),
            [egui::Event::PointerButton { pressed: false, .. }]
        ));
    }

    #[test]
    fn copy_modifier_matches_desktop() {
        assert!(!copy_requested(egui::Modifiers::NONE));
        assert!(copy_requested(egui::Modifiers::ALT));
        assert_eq!(
            copy_requested(egui::Modifiers::CTRL),
            !cfg!(target_os = "macos")
        );
    }

    #[test]
    fn native_handoff_requires_held_pointer_outside_window() {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400., 300.));
        assert!(!leaving(rect, Some(rect.center()), false, true));
        assert!(!leaving(rect, None, true, false));
        assert!(!leaving(rect, None, false, true));
        assert!(leaving(rect, None, true, true));
        assert!(leaving(rect, Some(egui::pos2(-2., 5.)), false, true));
    }

    #[test]
    fn selection_does_not_transfer_children_twice() {
        let dir = PathBuf::from("output");
        assert_eq!(
            top_level(vec![
                dir.join("音楽.mp3"),
                dir.clone(),
                dir.join("画像.png")
            ]),
            vec![dir]
        );
    }

    #[test]
    fn invalid_destination_cancels_the_whole_selection() {
        let root = crate::test_util::unique_temp_dir("tree", "group-drop");
        let folder = root.join("folder");
        let file = root.join("file");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&file, "data").unwrap();
        let mut tree = FileTree::new(vec![root.clone()], false);
        tree.sel.toggle(&file);
        tree.sel.toggle(&folder);
        let mut actions = TreeActions::default();
        tree.drop_into(&file, folder, false, &mut actions);
        assert!(actions.transfer.is_none());
        assert!(actions.notice.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn drop_only_consumed_over_tree_target() {
        let root = crate::test_util::unique_temp_dir("tree", "drop-target");
        let dest = root.join("output");
        std::fs::create_dir_all(&dest).unwrap();
        let path = root.join("写真.png");
        std::fs::write(&path, b"source").unwrap();
        let mut tree = FileTree::new(vec![dest.clone()], false);
        let ctx = egui::Context::default();
        let mut actions = TreeActions::default();
        for x in [200., 30.] {
            let mut raw = egui::RawInput::default();
            raw.dropped_files.push(egui::DroppedFile {
                path: Some(path.clone()),
                ..Default::default()
            });
            tree.desktop_pointer = Some(egui::pos2(x, 30.));
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tree.import_drop(
                        ui,
                        egui::Rect::from_x_y_ranges(10.0..=100.0, 10.0..=50.0),
                        &dest,
                        &mut actions,
                    );
                    assert_eq!(ui.input(|i| i.raw.dropped_files.is_empty()), x == 30.);
                });
            });
            assert_eq!(actions.transfer.is_some(), x == 30.);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn external_media_uses_one_copy_job_with_collision_checks() {
        let root = crate::test_util::unique_temp_dir("tree", "media-import");
        let dest = root.join("output");
        std::fs::create_dir_all(&dest).unwrap();
        let sources = ["写真.png", "音楽.mp3", "映像.mp4", "SKILL.md"].map(|n| root.join(n));
        for p in &sources {
            std::fs::write(p, b"source").unwrap();
        }
        std::fs::write(dest.join("写真.png"), b"keep").unwrap();
        let tree = FileTree::new(vec![dest.clone()], false);
        let mut actions = TreeActions::default();
        tree.import_paths(sources.iter().cloned(), &dest, &mut actions);
        let job = actions.transfer.unwrap();
        assert_eq!(job.kind, Transfer::Copy);
        assert_eq!(job.items.len(), 4);
        assert!(job.items[0].clash.is_some());
        assert_eq!(std::fs::read(dest.join("写真.png")).unwrap(), b"keep");
        assert!(sources.iter().all(|p| p.exists()));
        let mut blocked = TreeActions::default();
        tree.import_paths(
            [root.clone(), dest.join("写真.png")].into_iter(),
            &dest,
            &mut blocked,
        );
        assert!(blocked.transfer.is_none());
        assert!(blocked.notice.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }
}
