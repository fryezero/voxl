//! Native macOS Menu Bar status item (`NSStatusItem`) for voxl.
//!
//! Runs on the AppKit main thread (`NSApplicationActivationPolicy::Accessory` so there is
//! no Dock icon) and exposes live viewer/encoder status, Pause/Resume streaming, Copy URL,
//! macOS privacy permission checks (clicking opens System Settings), and Quit.

use crate::hub::{Hub, Out};
use crate::input::InputEvent;
use objc2::rc::Retained;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSImage, NSMenu, NSMenuItem, NSPasteboard,
    NSPasteboardTypeString, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSString, NSTimer};
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub struct MenuConfig {
    pub public_url: Option<String>,
    pub local_url: String,
}

struct MenuIvars {
    hub: Arc<Hub>,
    cfg: MenuConfig,
    status_item: RefCell<Option<Retained<NSStatusItem>>>,
    item_status: RefCell<Option<Retained<NSMenuItem>>>,
    item_toggle: RefCell<Option<Retained<NSMenuItem>>>,
    item_screen: RefCell<Option<Retained<NSMenuItem>>>,
    item_access: RefCell<Option<Retained<NSMenuItem>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VoxlMenuController"]
    #[ivars = MenuIvars]
    struct MenuController;

    unsafe impl NSObjectProtocol for MenuController {}

    impl MenuController {
        #[unsafe(method(refresh:))]
        fn refresh(&self, _sender: Option<&NSObject>) {
            self.update_ui();
        }

        #[unsafe(method(togglePause:))]
        fn toggle_pause(&self, _sender: Option<&NSObject>) {
            let hub = &self.ivars().hub;
            let was_paused = hub.paused.load(Ordering::Relaxed);
            hub.paused.store(!was_paused, Ordering::Relaxed);
            hub.wake();
            let hello = hub.hello();
            hub.broadcast(|| Out::Text(hello.clone()));
            self.update_ui();
        }

        #[unsafe(method(copyPublicUrl:))]
        fn copy_public_url(&self, _sender: Option<&NSObject>) {
            let url = self
                .ivars()
                .cfg
                .public_url
                .as_deref()
                .unwrap_or(&self.ivars().cfg.local_url);
            copy_to_clipboard(url);
        }

        #[unsafe(method(copyLocalUrl:))]
        fn copy_local_url(&self, _sender: Option<&NSObject>) {
            copy_to_clipboard(&self.ivars().cfg.local_url);
        }

        #[unsafe(method(openScreenSettings:))]
        fn open_screen_settings(&self, _sender: Option<&NSObject>) {
            let _ = std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
                .spawn();
        }

        #[unsafe(method(openAccessibilitySettings:))]
        fn open_accessibility_settings(&self, _sender: Option<&NSObject>) {
            let _ = std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
                .spawn();
        }

        #[unsafe(method(openLogs:))]
        fn open_logs(&self, _sender: Option<&NSObject>) {
            if let Ok(home) = std::env::var("HOME") {
                let path = format!("{home}/Library/Logs/voxl.err.log");
                let _ = std::process::Command::new("open").arg(path).spawn();
            }
        }

        #[unsafe(method(quitVoxl:))]
        fn quit_voxl(&self, _sender: Option<&NSObject>) {
            log::info!("quitting via menu bar");
            if let Some(tx) = self.ivars().hub.input.lock().as_ref() {
                let _ = tx.send(InputEvent::Shutdown);
            }
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(120));
                std::process::exit(0);
            });
        }
    }
);

impl MenuController {
    fn new(mtm: MainThreadMarker, hub: Arc<Hub>, cfg: MenuConfig) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(MenuIvars {
            hub,
            cfg,
            status_item: RefCell::new(None),
            item_status: RefCell::new(None),
            item_toggle: RefCell::new(None),
            item_screen: RefCell::new(None),
            item_access: RefCell::new(None),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn setup(&self, mtm: MainThreadMarker) {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        if let Some(btn) = item.button(mtm) {
            if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("display"),
                Some(&NSString::from_str("Voxl")),
            ) {
                img.setTemplate(true);
                btn.setImage(Some(&img));
            } else {
                btn.setTitle(&NSString::from_str("voxl"));
            }
        }

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);

        let item_status = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Voxl: Starting…"),
                None,
                &NSString::from_str(""),
            )
        };
        item_status.setEnabled(false);
        menu.addItem(&item_status);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let item_toggle = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Pause Streaming"),
                Some(sel!(togglePause:)),
                &NSString::from_str(""),
            )
        };
        unsafe { item_toggle.setTarget(Some(self)) };
        menu.addItem(&item_toggle);

        if let Some(pub_url) = &self.ivars().cfg.public_url {
            let label = format!("Copy URL ({pub_url})");
            let copy_pub = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(&label),
                    Some(sel!(copyPublicUrl:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { copy_pub.setTarget(Some(self)) };
            menu.addItem(&copy_pub);
        }

        let copy_local = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Copy Local URL"),
                Some(sel!(copyLocalUrl:)),
                &NSString::from_str(""),
            )
        };
        unsafe { copy_local.setTarget(Some(self)) };
        menu.addItem(&copy_local);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let item_screen = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Screen Recording: checking…"),
                Some(sel!(openScreenSettings:)),
                &NSString::from_str(""),
            )
        };
        unsafe { item_screen.setTarget(Some(self)) };
        menu.addItem(&item_screen);

        let item_access = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Accessibility: checking…"),
                Some(sel!(openAccessibilitySettings:)),
                &NSString::from_str(""),
            )
        };
        unsafe { item_access.setTarget(Some(self)) };
        menu.addItem(&item_access);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let open_logs = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Open Logs"),
                Some(sel!(openLogs:)),
                &NSString::from_str(""),
            )
        };
        unsafe { open_logs.setTarget(Some(self)) };
        menu.addItem(&open_logs);

        let quit = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Quit Voxl"),
                Some(sel!(quitVoxl:)),
                &NSString::from_str("q"),
            )
        };
        unsafe { quit.setTarget(Some(self)) };
        menu.addItem(&quit);

        item.setMenu(Some(&menu));

        *self.ivars().status_item.borrow_mut() = Some(item);
        *self.ivars().item_status.borrow_mut() = Some(item_status);
        *self.ivars().item_toggle.borrow_mut() = Some(item_toggle);
        *self.ivars().item_screen.borrow_mut() = Some(item_screen);
        *self.ivars().item_access.borrow_mut() = Some(item_access);

        self.update_ui();

        unsafe {
            let _timer = NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                2.0,
                self,
                sel!(refresh:),
                None,
                true,
            );
        }
    }

    fn update_ui(&self) {
        let hub = &self.ivars().hub;
        let paused = hub.paused.load(Ordering::Relaxed);
        let active = hub.capture_active.load(Ordering::Relaxed);
        let viewers = hub.video_clients().len();
        let enc = hub.encoder_info.lock().clone();
        let screen_ok = super::has_screen_recording_permission();
        let access_ok = super::has_accessibility_permission();

        let status_text = if paused {
            "Paused (click Resume to allow viewers)".to_string()
        } else if !screen_ok {
            "Waiting for Screen Recording permission".to_string()
        } else if active && viewers > 0 {
            let v = if viewers == 1 { "viewer" } else { "viewers" };
            format!(
                "Streaming · {viewers} {v} · {} ({}) · {} fps",
                enc.codec.to_uppercase(),
                enc.backend.to_uppercase(),
                enc.fps
            )
        } else if active {
            format!("Active · {} ({})", enc.codec.to_uppercase(), enc.backend.to_uppercase())
        } else {
            format!(
                "Idle (On-Demand) · {} ({})",
                enc.codec.to_uppercase(),
                enc.backend.to_uppercase()
            )
        };

        if let Some(it) = self.ivars().item_status.borrow().as_ref() {
            it.setTitle(&NSString::from_str(&status_text));
        }
        if let Some(it) = self.ivars().item_toggle.borrow().as_ref() {
            it.setTitle(&NSString::from_str(if paused {
                "Resume Streaming"
            } else {
                "Pause Streaming"
            }));
        }
        if let Some(it) = self.ivars().item_screen.borrow().as_ref() {
            it.setTitle(&NSString::from_str(if screen_ok {
                "Screen Recording: Allowed"
            } else {
                "Screen Recording: Missing (Click to Fix)"
            }));
        }
        if let Some(it) = self.ivars().item_access.borrow().as_ref() {
            it.setTitle(&NSString::from_str(if access_ok {
                "Accessibility: Allowed"
            } else {
                "Accessibility: Missing (Click to Fix)"
            }));
        }

        if let Some(mtm) = MainThreadMarker::new() {
            if let Some(status_item) = self.ivars().status_item.borrow().as_ref() {
                if let Some(btn) = status_item.button(mtm) {
                    let symbol = if !screen_ok {
                        "display.trianglebadge.exclamationmark"
                    } else if active && viewers > 0 {
                        "dot.radiowaves.left.and.right"
                    } else {
                        "display"
                    };
                    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                        &NSString::from_str(symbol),
                        Some(&NSString::from_str("Voxl")),
                    ) {
                        img.setTemplate(true);
                        btn.setImage(Some(&img));
                    }
                    let title = if active && viewers > 0 {
                        format!(" {viewers}")
                    } else {
                        String::new()
                    };
                    btn.setTitle(&NSString::from_str(&title));
                }
            }
        }
    }
}

fn copy_to_clipboard(text: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    unsafe { pb.setString_forType(&NSString::from_str(text), NSPasteboardTypeString) };
}

/// Installs the menu bar item on the main thread (must be called once `NSApplication` is running).
pub fn install(hub: Arc<Hub>, cfg: MenuConfig) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            let controller = MenuController::new(mtm, hub, cfg);
            controller.setup(mtm);
            // Keep the controller alive for the process lifetime.
            std::mem::forget(controller);
        }
    });
}

/// Runs the AppKit accessory runloop on the main thread (replaces `dispatch_main()`).
pub fn run_app_loop() -> ! {
    let mtm = MainThreadMarker::new().expect("menubar must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.run();
    std::process::exit(0);
}
