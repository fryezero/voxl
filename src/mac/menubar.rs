//! Native macOS Menu Bar status item (`NSStatusItem`) for voxl.
//!
//! Runs on the AppKit main thread (`NSApplicationActivationPolicy::Accessory` so there is
//! no Dock icon) and exposes live viewer/encoder status, Pause/Resume streaming, Copy URL,
//! macOS privacy permission checks (clicking opens System Settings), switching between
//! the desktop stream and file-transfer-only mode (--mode=files), and Quit.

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
    /// Running with --mode=files: no stream, so no pause or permission items.
    pub files_only: bool,
    /// The shared folder, shown in file transfer mode.
    pub files_root: String,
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

        #[unsafe(method(switchMode:))]
        fn switch_mode(&self, _sender: Option<&NSObject>) {
            let files = !self.ivars().cfg.files_only;
            log::info!(
                "switching to {} mode via menu bar",
                if files { "file transfer" } else { "remote desktop" }
            );
            if let Some(tx) = self.ivars().hub.input.lock().as_ref() {
                let _ = tx.send(InputEvent::Shutdown);
            }
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(120));
                restart_in_mode(files);
            });
        }

        #[unsafe(method(quitVoxl:))]
        fn quit_voxl(&self, _sender: Option<&NSObject>) {
            log::info!("quitting via menu bar");
            if let Some(tx) = self.ivars().hub.input.lock().as_ref() {
                let _ = tx.send(InputEvent::Shutdown);
            }
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(120));
                unload_launch_agent();
                std::process::exit(0);
            });
        }
    }
);

/// Quitting from the menu bar means voxl stays closed: when launchd started it (a
/// LaunchAgent, which may have KeepAlive set), unload that job first so launchd does not
/// start it again; it runs again when launched (scripts/voxl-launch.sh, or a login if
/// its plist is in ~/Library/LaunchAgents). Unloading stops this process
/// (SIGTERM, which exits cleanly); the caller exits anyway if that does not happen.
fn unload_launch_agent() {
    // launchd names its jobs' processes by label; "0" when started from a shell, and
    // "application.<bundle id>..." when opened from Finder.
    let Ok(label) = std::env::var("XPC_SERVICE_NAME") else {
        return;
    };
    if label.is_empty() || label == "0" || label.starts_with("application.") {
        return;
    }
    let uid = unsafe { libc::getuid() };
    log::info!("unloading launchd job {label} so voxl stays closed");
    match std::process::Command::new("/bin/launchctl")
        .arg("bootout")
        .arg(format!("gui/{uid}/{label}"))
        .spawn()
    {
        // launchd sends SIGTERM while bootout runs; give it a moment.
        Ok(_) => std::thread::sleep(std::time::Duration::from_secs(3)),
        Err(e) => log::warn!("cannot unload {label}: {e}"),
    }
}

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

        let files_only = self.ivars().cfg.files_only;
        let item_toggle = (!files_only).then(|| {
            let it = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str("Pause Streaming"),
                    Some(sel!(togglePause:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { it.setTarget(Some(self)) };
            menu.addItem(&it);
            it
        });

        let switch = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(if files_only {
                    "Switch to Remote Desktop Mode"
                } else {
                    "Switch to File Transfer Mode"
                }),
                Some(sel!(switchMode:)),
                &NSString::from_str(""),
            )
        };
        unsafe { switch.setTarget(Some(self)) };
        menu.addItem(&switch);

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

        // Screen Recording and Accessibility only matter for streaming the desktop.
        let permissions = (!files_only).then(|| {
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
            (item_screen, item_access)
        });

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
                &NSString::from_str("Quit Voxl Completely"),
                Some(sel!(quitVoxl:)),
                &NSString::from_str("q"),
            )
        };
        unsafe { quit.setTarget(Some(self)) };
        menu.addItem(&quit);

        item.setMenu(Some(&menu));

        *self.ivars().status_item.borrow_mut() = Some(item);
        *self.ivars().item_status.borrow_mut() = Some(item_status);
        *self.ivars().item_toggle.borrow_mut() = item_toggle;
        if let Some((item_screen, item_access)) = permissions {
            *self.ivars().item_screen.borrow_mut() = Some(item_screen);
            *self.ivars().item_access.borrow_mut() = Some(item_access);
        }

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
        if self.ivars().cfg.files_only {
            return self.update_files_ui();
        }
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
            format!(
                "Active · {} ({})",
                enc.codec.to_uppercase(),
                enc.backend.to_uppercase()
            )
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

    /// File transfer mode: a fixed status line and a folder icon.
    fn update_files_ui(&self) {
        let root = &self.ivars().cfg.files_root;
        if let Some(it) = self.ivars().item_status.borrow().as_ref() {
            it.setTitle(&NSString::from_str(&format!("File Transfer Mode · {root}")));
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        if let Some(btn) = self
            .ivars()
            .status_item
            .borrow()
            .as_ref()
            .and_then(|s| s.button(mtm))
        {
            if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("folder"),
                Some(&NSString::from_str("Voxl File Transfer")),
            ) {
                img.setTemplate(true);
                btn.setImage(Some(&img));
            }
            btn.setTitle(&NSString::from_str(""));
        }
    }
}

/// Replaces this process with voxl started in the other mode, with the same flags
/// otherwise. Same process ID, so launchd (KeepAlive) and its log files carry on; the
/// listening socket closes on exec (close-on-exec) and the new image binds it again.
/// Logging in again starts voxl with the LaunchAgent's own flags.
fn restart_in_mode(files: bool) {
    use std::os::unix::process::CommandExt;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args = crate::args_for_mode(&args, files);
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            log::error!("cannot switch modes: {e}");
            return;
        }
    };
    let e = std::process::Command::new(exe).args(args).exec();
    // Input has already been shut down: exit and let launchd start voxl again.
    log::error!("cannot switch modes: {e}");
    std::process::exit(1);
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
