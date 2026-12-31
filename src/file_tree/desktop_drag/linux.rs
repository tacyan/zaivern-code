//! X11 only. winit retains the implicit pointer grab and delivers release / Esc.
//! A private connection serves text/uri-list without blocking the UI.
//! https://wiki.freedesktop.org/Specifications/XDND/
use super::*;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};
use x11rb::{
    connection::Connection,
    protocol::{xproto::*, Event},
    wrapper::ConnectionExt as _,
    CURRENT_TIME, NONE,
};

x11rb::atom_manager! {
    Atoms: Names {
        XdndAware, XdndEnter, XdndLeave, XdndPosition, XdndStatus, XdndDrop,
        XdndFinished, XdndSelection, XdndActionList, XdndActionCopy, XdndActionMove,
        TARGETS, Uri: b"text/uri-list",
    }
}

fn id() -> egui::Id {
    egui::Id::new("tree.xdnd")
}

pub(super) fn input(ctx: &egui::Context, raw: &mut egui::RawInput) {
    let Some(tx) = ctx.data(|d| d.get_temp::<Sender<bool>>(id())) else {
        return;
    };
    let mut cancel = !raw.focused;
    let mut release = false;
    raw.events.retain(|e| match e {
        egui::Event::Key {
            key: Key::Escape,
            pressed: true,
            ..
        } => {
            cancel = true;
            false
        }
        egui::Event::PointerButton {
            button: egui::PointerButton::Primary,
            pressed: false,
            ..
        } => {
            release = true;
            true
        }
        _ => true,
    });
    if cancel || release {
        let _ = tx.send(!cancel);
    }
}

pub(super) fn start(ctx: &egui::Context, paths: Vec<PathBuf>, copy: bool) -> Result<(), String> {
    if ctx.data(|d| d.get_temp::<Sender<bool>>(id()).is_some()) {
        return Err(tr("tree.external_drag_failed"));
    }
    let (tx, rx) = mpsc::channel();
    ctx.data_mut(|d| d.insert_temp(id(), tx));
    let repaint = ctx.clone();
    std::thread::Builder::new()
        .name("tree-xdnd".into())
        .spawn(move || {
            let result = run(paths, copy, rx);
            repaint.data_mut(|d| {
                d.remove::<Sender<bool>>(id());
                d.insert_temp(egui::Id::new(FINISHED), Some(result));
            });
            repaint.request_repaint();
        })
        .map_err(|err| {
            ctx.data_mut(|d| d.remove::<Sender<bool>>(id()));
            format!("{} ({err})", tr("tree.external_drag_failed"))
        })?;
    Ok(())
}

fn uris(paths: Vec<PathBuf>) -> Result<String, String> {
    let mut list = String::new();
    for path in paths {
        list.push_str(
            url::Url::from_file_path(path)
                .map_err(|_| "invalid file path")?
                .as_str(),
        );
        list.push_str("\r\n");
    }
    Ok(list)
}

fn run(paths: Vec<PathBuf>, copy: bool, rx: Receiver<bool>) -> Result<bool, String> {
    let list = uris(paths)?;
    session(&list, copy, rx).map_err(|e| e.to_string())
}

fn session(list: &str, copy: bool, rx: Receiver<bool>) -> Result<bool, Box<dyn std::error::Error>> {
    let (c, screen) = x11rb::connect(None)?;
    let root = c.setup().roots[screen].root;
    let a = Atoms::new(&c)?.reply()?;
    let src = c.generate_id()?;
    c.create_window(
        0,
        src,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &Default::default(),
    )?
    .check()?;
    let actions = [a.XdndActionCopy, a.XdndActionMove];
    let allowed = if copy { &actions[..1] } else { &actions[..] };
    c.change_property32(
        PropMode::REPLACE,
        src,
        a.XdndActionList,
        AtomEnum::ATOM,
        allowed,
    )?;
    if c.get_selection_owner(a.XdndSelection)?.reply()?.owner != NONE {
        return Ok(false);
    }
    c.set_selection_owner(src, a.XdndSelection, CURRENT_TIME)?;
    if c.get_selection_owner(a.XdndSelection)?.reply()?.owner != src {
        return Ok(false);
    }
    let mut dest = NONE;
    let mut pending = None;
    let mut protocol = 0;
    let mut accepted = false;
    let mut last = None;
    let mut dropped = None;
    let mut releasing = None;
    let mut previewed = false;
    let mut rechecked = false;
    let send = |window, kind, data: [u32; 5]| {
        c.send_event(
            false,
            window,
            EventMask::NO_EVENT,
            ClientMessageEvent::new(32, window, kind, data),
        )
        .map(|_| ())
    };
    // Round-trip before closing our private connection. A flush alone can
    // lose Leave if unread Status events cause the socket to reset on close.
    let cancel = |target| -> Result<bool, Box<dyn std::error::Error>> {
        if target != NONE {
            send(target, a.XdndLeave, [src, 0, 0, 0, 0])?;
            c.sync()?;
        }
        Ok(false)
    };
    let start = Instant::now();
    loop {
        // Yield to cancellation even if the target floods the event queue.
        for _ in 0..64 {
            let Some(event) = c.poll_for_event()? else {
                break;
            };
            match event {
                Event::SelectionClear(_) => return Ok(false),
                Event::ClientMessage(m) if m.window == src && m.format == 32 && dest != NONE => {
                    let data = m.data.as_data32();
                    if data[0] != dest {
                        continue;
                    }
                    if m.type_ == a.XdndStatus {
                        if let Some(requested) = pending.take() {
                            accepted = data[1] & 1 != 0
                                && allowed.contains(&data[4])
                                && (requested != a.XdndActionCopy || data[4] == requested);
                        }
                    } else if m.type_ == a.XdndFinished && dropped.is_some() {
                        return Ok(protocol < 5 || data[1] & 1 != 0);
                    }
                }
                Event::SelectionRequest(r) if r.selection == a.XdndSelection && r.owner == src => {
                    let mut property = if r.property == NONE {
                        r.target
                    } else {
                        r.property
                    };
                    if dest != NONE && r.target == a.Uri {
                        previewed = true;
                        c.change_property8(
                            PropMode::REPLACE,
                            r.requestor,
                            property,
                            a.Uri,
                            list.as_bytes(),
                        )?;
                    } else if r.target == a.TARGETS {
                        c.change_property32(
                            PropMode::REPLACE,
                            r.requestor,
                            property,
                            AtomEnum::ATOM,
                            &[a.TARGETS, a.Uri],
                        )?;
                    } else {
                        property = NONE;
                    }
                    c.send_event(
                        false,
                        r.requestor,
                        EventMask::NO_EVENT,
                        SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: r.time,
                            requestor: r.requestor,
                            selection: r.selection,
                            target: r.target,
                            property,
                        },
                    )?;
                }
                _ => {}
            }
        }
        let now = Instant::now();
        if let Some(t) = dropped {
            // Bound selection ownership if a receiver exits without Finished.
            if now.duration_since(t) > Duration::from_secs(30) {
                return Err("XdndFinished timeout".into());
            }
        } else {
            match rx.try_recv() {
                Ok(true) => {
                    releasing.get_or_insert(now);
                }
                // Bound orphaned drags when the source stops sending input.
                Err(TryRecvError::Empty) if start.elapsed() < Duration::from_secs(300) => {}
                _ => return cancel(dest),
            }
            let p = c.query_pointer(root)?.reply()?;
            let action = if copy || p.mask.intersects(KeyButMask::CONTROL | KeyButMask::MOD1) {
                a.XdndActionCopy
            } else {
                a.XdndActionMove
            };
            let point = ((p.root_x as u16 as u32) << 16) | p.root_y as u16 as u32;
            let state = (p.child, point, action);
            if (releasing.is_some() || !p.mask.contains(KeyButMask::BUTTON1)) && last != Some(state)
            {
                // Never redirect a release to a window entered after mouse-up.
                return cancel(dest);
            }
            // XdndStatus has no sequence number. Keep at most one outstanding
            // position per target so a stale move cannot authorize a copy.
            if last != Some(state) {
                // Walk through WM decorations to the XDND-aware client.
                let mut child = p.child;
                let mut target = NONE;
                let mut version = 0;
                while child != NONE {
                    let prop = c
                        .get_property(false, child, a.XdndAware, AtomEnum::ATOM, 0, 1)?
                        .reply()?;
                    if let Some(v) = prop
                        .value32()
                        .and_then(|mut it| it.next())
                        .filter(|v| *v >= 3)
                    {
                        target = child;
                        version = v.min(5);
                        break;
                    }
                    child = c
                        .translate_coordinates(root, child, p.root_x, p.root_y)?
                        .reply()?
                        .child;
                }
                if dest != target {
                    if dest != NONE {
                        send(dest, a.XdndLeave, [src, 0, 0, 0, 0])?;
                    }
                    dest = target;
                    protocol = version;
                    previewed = false;
                    pending = None;
                    if dest != NONE {
                        send(dest, a.XdndEnter, [src, version << 24, a.Uri, 0, 0])?;
                    }
                }
                accepted = false;
                if dest != NONE && pending.is_none() {
                    pending = Some(action);
                    send(dest, a.XdndPosition, [src, 0, point, CURRENT_TIME, action])?;
                    last = Some(state);
                } else if dest == NONE {
                    last = Some(state);
                }
            }
            if let Some(t) = releasing {
                if dest == NONE {
                    return Ok(false);
                }
                if accepted && pending.is_none() {
                    send(dest, a.XdndDrop, [src, 0, CURRENT_TIME, 0, 0])?;
                    dropped = Some(now);
                } else if previewed && !rechecked && pending.is_none() {
                    // Thunar initially rejects while it inspects the URI list.
                    // Recheck the unchanged position once on release, even if
                    // the pointer has not moved since entering the target.
                    rechecked = true;
                    pending = Some(action);
                    send(dest, a.XdndPosition, [src, 0, point, CURRENT_TIME, action])?;
                } else if now.duration_since(t) > Duration::from_millis(500) {
                    return cancel(dest);
                }
            }
        }
        c.flush()?;
        std::thread::sleep(Duration::from_millis(16));
    }
}

#[test]
fn file_list_escapes_paths() {
    assert_eq!(
        uris(vec!["/tmp/a #1".into(), "/tmp/雪".into()]).unwrap(),
        "file:///tmp/a%20%231\r\nfile:///tmp/%E9%9B%AA\r\n"
    );
}
