// Copyright 2023-2023 CrabNebula Ltd.
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use core_graphics::{display::CGDisplay, event::KeyCode, event_source::CGEventSourceStateID};
use objc2_foundation::{NSProcessInfo, NSRunLoop, NSRunLoopCommonModes, NSTimer};
use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    rc::Rc,
};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

extern "C" {
    fn CGEventSourceKeyState(state: CGEventSourceStateID, key: u16) -> bool;
}
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, NSObjectProtocol, ProtocolObject},
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_foundation::{NSArray, NSData, NSMutableArray, NSPoint, NSRect, NSSize, NSString, NSURL};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{CursorPosition, DragItem, DragMode, DragResult, Image, Options};
use objc2_app_kit::{
    NSApp, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent,
    NSEventType, NSImage, NSPasteboardItem, NSPasteboardItemDataProvider, NSView,
};

type OnDropCallback = Box<dyn Fn(DragResult, CursorPosition) + Send>;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DragRsDataProvider"]
    #[ivars = DragRsDataProviderIvars]
    struct DragRsDataProvider;

    unsafe impl NSObjectProtocol for DragRsDataProvider {}

    unsafe impl NSPasteboardItemDataProvider for DragRsDataProvider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        unsafe fn provide_data(
            &self,
            _pasteboard: &objc2_app_kit::NSPasteboard,
            item: &NSPasteboardItem,
            data_type: &NSString,
        ) {
            let ivars = self.ivars();
            let provider = &ivars.provider;

            if let Some(data) = provider(&data_type.to_string()) {
                let ns_data = NSData::from_vec(data);
                let _ = item.setData_forType(&ns_data, data_type);
            }
        }
    }
);

struct DragRsDataProviderIvars {
    provider: crate::DataProvider,
}

impl DragRsDataProvider {
    pub fn new(provider: crate::DataProvider, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DragRsDataProviderIvars { provider });
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DragRsSource"]
    #[ivars = DragRsSourceIvars]
    struct DragRsSource;

    unsafe impl NSObjectProtocol for DragRsSource {}

    impl DragRsSource {
        // Spring-loading can activate Finder before mouse-up. Only in that
        // case relay Escape to this application's own AppKit tracking loop.
        #[unsafe(method(checkDragEscape:))]
        fn check_escape(&self, _timer: &NSTimer) {
            let app = NSApp(self.mtm());
            if NSEvent::pressedMouseButtons() & 1 == 0 {
                self.stop_tracking();
                return;
            }
            if app.isActive() {
                return;
            }
            // SAFETY: Quartz takes only the session selector and a virtual key.
            if !self.ivars().escape_seen.get() && !unsafe { CGEventSourceKeyState(CGEventSourceStateID::CombinedSessionState, KeyCode::ESCAPE) } {
                return;
            }
            self.stop_tracking();
            let esc = NSString::from_str("\u{1b}");
            let timestamp = NSProcessInfo::processInfo().systemUptime();
            let make = |kind| {
                NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                    kind, NSPoint::new(0.0, 0.0), objc2_app_kit::NSEventModifierFlags::empty(),
                    timestamp, self.ivars().window_number, None, &esc, &esc, false, KeyCode::ESCAPE,
                )
            };
            if let (Some(down), Some(up)) = (make(NSEventType::KeyDown), make(NSEventType::KeyUp)) {
                // Inserting at the front in reverse order keeps the pair together.
                app.postEvent_atStart(&up, true);
                app.postEvent_atStart(&down, true);
            }
        }
    }

    unsafe impl NSDraggingSource for DragRsSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        unsafe fn dragging_session(
            &self,
            session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> objc2_app_kit::NSDragOperation {
            let ivars = self.ivars();
            session
                .setAnimatesToStartingPositionsOnCancelOrFail(ivars.animate_on_cancel_or_failure);

            ivars.drag_mode.into()
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        unsafe fn dragging_session_end(
            &self,
            _session: &NSDraggingSession,
            ended_at_point: NSPoint,
            operation: objc2_app_kit::NSDragOperation,
        ) {
            self.stop_tracking();
            let callback = &self.ivars().on_drop_callback;

            let mouse_location = CursorPosition {
                x: ended_at_point.x as i32,
                y: CGDisplay::main().pixels_high() as i32 - ended_at_point.y as i32,
            };

            let callback_closure = callback.as_ref();

            if operation == objc2_app_kit::NSDragOperation::None {
                callback_closure(DragResult::Cancel, mouse_location);
            } else {
                callback_closure(DragResult::Dropped, mouse_location);
            }
        }
    }
);

struct DragRsSourceIvars {
    on_drop_callback: OnDropCallback,
    animate_on_cancel_or_failure: bool,
    drag_mode: DragMode,
    window_number: isize,
    escape_timer: RefCell<Option<Retained<NSTimer>>>,
    escape_seen: Rc<Cell<bool>>,
    monitor: RefCell<Option<Retained<objc2::runtime::AnyObject>>>,
}

impl DragRsSource {
    fn stop_tracking(&self) {
        if let Some(timer) = self.ivars().escape_timer.take() {
            timer.invalidate();
        }
        if let Some(token) = self.ivars().monitor.take() {
            // SAFETY: the token is removed exactly once, on the main thread.
            unsafe { NSEvent::removeMonitor(&token) };
        }
    }

    // An instantaneous key press can fall entirely between timer ticks.
    // Only use AppKit's passive monitor when accessibility is already granted.
    // Never request access. The callback retains only a per-drag Escape bit.
    fn watch_short_escape(&self) {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return;
        }
        let seen = self.ivars().escape_seen.clone();
        let handler = block2::RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit delivers a live key-down event on the main thread.
            if unsafe { event.as_ref().keyCode() } == KeyCode::ESCAPE {
                seen.set(true);
            }
        });
        let token = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
            objc2_app_kit::NSEventMask::KeyDown,
            &handler,
        );
        self.ivars().monitor.replace(token);
    }

    pub fn new<F: Fn(DragResult, CursorPosition) + Send + 'static>(
        on_drop_callback: F,
        options: &Options,
        window_number: isize,
        mtm: MainThreadMarker,
    ) -> Retained<Self> {
        let on_drop_callback: OnDropCallback = Box::new(on_drop_callback);

        let this = Self::alloc(mtm).set_ivars(DragRsSourceIvars {
            on_drop_callback,
            animate_on_cancel_or_failure: !options.skip_animatation_on_cancel_or_failure,
            drag_mode: options.mode,
            window_number,
            escape_timer: RefCell::new(None),
            escape_seen: Rc::new(Cell::new(false)),
            monitor: RefCell::new(None),
        });
        unsafe { msg_send![super(this), init] }
    }
}

pub fn start_drag<W: HasWindowHandle, F: Fn(DragResult, CursorPosition) + Send + 'static>(
    handle: &W,
    item: DragItem,
    image: Image,
    on_drop_callback: F,
    options: Options,
) -> crate::Result<()> {
    if let Ok(RawWindowHandle::AppKit(w)) = handle.window_handle().map(|h| h.as_raw()) {
        unsafe {
            let mtm = MainThreadMarker::new_unchecked();
            let ns_view = &*(w.ns_view.as_ptr() as *const NSView);
            let window = ns_view.window().expect("Failed to get window");
            let content_view = window.contentView().expect("Failed to get contentView");

            let current_position: NSPoint = window.mouseLocationOutsideOfEventStream();

            let img = match image {
                Image::File(path) => {
                    if !path.exists() {
                        return Err(crate::Error::ImageNotFound);
                    }
                    NSImage::initByReferencingFile(
                        NSImage::alloc(),
                        &NSString::from_str(&path.to_string_lossy()),
                    )
                }
                Image::Raw(bytes) => {
                    let data = NSData::from_vec(bytes);
                    NSImage::initWithData(NSImage::alloc(), &data)
                }
            };
            let img = img.expect("Failed to create NSImage");
            let image_size: NSSize = img.size();
            let image_rect = NSRect::new(
                NSPoint::new(
                    current_position.x - image_size.width / 2.,
                    current_position.y - image_size.height / 2.,
                ),
                image_size,
            );

            let dragging_items = NSMutableArray::new();

            match item {
                DragItem::Files(files) => {
                    for path in files {
                        let nsurl = NSURL::fileURLWithPath_isDirectory(
                            &NSString::from_str(&path.display().to_string()),
                            false,
                        );
                        let item = NSDraggingItem::initWithPasteboardWriter(
                            NSDraggingItem::alloc(),
                            &ProtocolObject::from_retained(nsurl),
                        );
                        item.setDraggingFrame_contents(image_rect, Some(&*img));
                        dragging_items.addObject(&*item);
                    }
                }
                DragItem::Data { provider, types } => {
                    let data_provider = DragRsDataProvider::new(provider, mtm);

                    let item = NSPasteboardItem::new();
                    let types_array = types
                        .into_iter()
                        .map(|t| NSString::from_str(&t))
                        .collect::<Vec<_>>();
                    let types_array = NSArray::from_retained_slice(&types_array);

                    item.setDataProvider_forTypes(
                        &ProtocolObject::from_retained(data_provider),
                        &types_array,
                    );

                    let drag_item = NSDraggingItem::initWithPasteboardWriter(
                        NSDraggingItem::alloc(),
                        &ProtocolObject::from_retained(item),
                    );
                    drag_item.setDraggingFrame_contents(image_rect, Some(&*img));
                    dragging_items.addObject(&*drag_item);
                }
            }

            let current_event = NSApp(mtm).currentEvent();
            let window_number = window.windowNumber();
            // A redraw can run after mouse-up or Escape. Never resurrect that drag.
            if NSEvent::pressedMouseButtons() & 1 == 0
                || current_event.as_ref().is_some_and(|e| {
                    e.r#type() == NSEventType::KeyDown && e.keyCode() == KeyCode::ESCAPE
                })
            {
                on_drop_callback(
                    DragResult::Cancel,
                    CursorPosition {
                        x: current_position.x as i32,
                        y: CGDisplay::main().pixels_high() as i32 - current_position.y as i32,
                    },
                );
                return Ok(());
            }
            // Preserve AppKit's event identity, timestamp and modifier state.
            let drag_event = match current_event {
                Some(event) if event.r#type() == NSEventType::LeftMouseDragged
                    && event.windowNumber() == window_number => event,
                other => NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    NSEventType::LeftMouseDragged,
                    current_position,
                    NSEvent::modifierFlags_class(),
                    other.map(|e| e.timestamp()).unwrap_or(0.0),
                    window_number,
                    None,
                    0,
                    1,
                    1.0,
                ).expect("Failed to create NSEvent"),
            };

            let source = DragRsSource::new(on_drop_callback, &options, window_number, mtm);
            // The timer target is retained until draggingSession:endedAtPoint:operation:.
            // A display-frame interval catches short presses without an idle poll.
            let timer = NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                1.0 / 60.0,
                &source,
                objc2::sel!(checkDragEscape:),
                None,
                true,
            );
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            source.ivars().escape_timer.replace(Some(timer));
            source.watch_short_escape();

            let _ = content_view.beginDraggingSessionWithItems_event_source(
                &dragging_items,
                &drag_event,
                &ProtocolObject::<dyn NSDraggingSource>::from_retained(source),
            );

            Ok(())
        }
    } else {
        Err(crate::Error::UnsupportedWindowHandle)
    }
}
