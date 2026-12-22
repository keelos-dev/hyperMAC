//! hyperMAC's window (gui.rs opens it): System Settings–style grouped cards with switches.
//!
//! Pages: not in /Applications (just says so) -> first run (the Mac password, the two Privacy
//! grants, Remote Login) -> the main page (connection, settings, permissions, account). The
//! whole content is rebuilt by `render` after every action, and by a 2-second timer when what
//! it shows (service, grants, SSH) has changed. Buttons and switches carry a tag; the one
//! Objective-C target looks the tag up in this render's action list.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, Message, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBezelStyle, NSBox, NSBoxType, NSButton,
    NSColor, NSControl, NSFont, NSFontWeightBold, NSFontWeightMedium, NSFontWeightRegular, NSFontWeightSemibold,
    NSImage, NSImageScaling, NSImageSymbolConfiguration, NSImageView, NSLayoutAttribute, NSLayoutConstraintOrientation, NSMenu, NSMenuItem, NSPopover, NSPopoverBehavior, NSCellImagePosition, NSViewController,
    NSPasteboard, NSPasteboardTypeString, NSSecureTextField, NSSegmentStyle, NSSegmentSwitchTracking, NSSegmentedControl, NSStackView, NSStackViewDistribution, NSSwitch,
    NSTextField, NSTitlePosition, NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_foundation::{NSEdgeInsets, NSNotification, NSObject, NSPoint, NSRect, NSSize, NSString, NSTimer};

use crate::gui::{self, ns, pick, t};

const WIDTH: f64 = 540.0;
/// The main page: two columns of this width (user 2026-11-10: one column was too tall for a
/// MacBook Air's screen), 20 between them and at the sides.
const COLUMN: f64 = 470.0;
pub const MAIN_WIDTH: f64 = COLUMN * 2.0 + 60.0;

/// What `same_width` leaves out of a stack's width for its own side insets.
pub fn insets(root: &NSStackView) -> f64 {
    let e = root.edgeInsets();
    e.left + e.right
}

#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    NotInApplications,
    Welcome,
    Permissions,
    Ssh,
    Main,
    /// the tokens there are (from the Host tab's token row)
    Tokens,
}

/// The main page's two tabs (user 2026-11-10): this Mac's settings, and the extension's
/// (ext.rs; hyperMAC: the virtual machines). Without an extension there are no tabs.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tab {
    Host,
    Other,
}

struct Ui {
    mtm: MainThreadMarker,
    state: PathBuf,
    window: Retained<NSWindow>,
    target: Retained<Target>,
    page: Page,
    actions: Vec<Rc<dyn Fn()>>,
    /// what the timer compares to decide on a re-render
    seen: String,
    /// the first-run password field and the message under it
    password: Option<Retained<NSSecureTextField>>,
    note: String,
    /// the first-run Remote Login switch (default off)
    ssh_choice: bool,
    /// Check for Updates (update.rs)
    upd: Upd,
    /// the About row's status line, updated in place while downloading
    upd_label: Option<Retained<NSTextField>>,
    tab: Tab,
    /// a window of the extension's own (`own_window`; hyperMAC: New Virtual Machine) has its
    /// own action list: the main window re-renders (and renumbers its actions) behind it
    own_actions: Vec<Rc<dyn Fn()>>,
    /// controls bound now belong to that window (`own_bind`)
    binding_own: bool,
}

/// tags from here on index Ui.own_actions
const OWN_TAG: isize = 1 << 20;

#[derive(Clone)]
enum Upd {
    Idle,
    Checking,
    UpToDate,
    Downloading(Arc<crate::update::Progress>, u64),
    /// the new app is in place; the service and this window still run the old one until reloaded
    Installed(String, PathBuf),
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "HyperMACTarget"]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        // the app menu's items (main_menu)
        #[unsafe(method(menuUpdate:))]
        fn menu_update(&self, _sender: &AnyObject) {
            if with(|u| matches!(u.upd, Upd::Idle | Upd::UpToDate)) {
                check_for_updates();
            }
        }

        #[unsafe(method(menuSendLogs:))]
        fn menu_send_logs(&self, _sender: &AnyObject) {
            gui::send_logs(mtm(), &state());
        }

        #[unsafe(method(menuClient:))]
        fn menu_client(&self, _sender: &AnyObject) {
            gui::open(gui::KRDPCLIENT_URL);
        }

        #[unsafe(method(menuRestart:))]
        fn menu_restart(&self, _sender: &AnyObject) {
            if crate::agent_plist().map(|p| p.exists()).unwrap_or(false) {
                gui::restart_service();
                render();
            }
        }

        #[unsafe(method(menuUninstall:))]
        fn menu_uninstall(&self, _sender: &AnyObject) {
            if !crate::agent_plist().map(|p| p.exists()).unwrap_or(false) {
                return;
            }
            if gui::confirm_uninstall(mtm()) {
                if let Err(e) = crate::uninstall() {
                    gui::error(mtm(), t("卸载失败", "Uninstall failed", "アンインストールできませんでした"), &format!("{e:#}"));
                }
            }
            render();
        }

        #[unsafe(method(act:))]
        fn act(&self, sender: &NSControl) {
            let tag = sender.tag();
            let action = UI.with(|u| {
                u.borrow().as_ref().and_then(|u| {
                    if tag >= OWN_TAG { u.own_actions.get((tag - OWN_TAG) as usize).cloned() } else { u.actions.get(tag as usize).cloned() }
                })
            });
            if let Some(a) = action {
                a();
            }
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &AnyObject) {
            // (the extension's windows are its own: looked at whatever the main window shows)
            if let Some(e) = crate::ext::get() {
                e.tick();
            }
            // the menu bar process keeps the closed window: nothing to keep fresh then
            if !UI.with(|u| u.borrow().as_ref().is_some_and(|u| u.window.isVisible())) {
                return;
            }
            let page = UI.with(|u| u.borrow().as_ref().map(|u| u.page));
            if !matches!(page, Some(Page::Main | Page::Permissions)) {
                return;
            }
            let now = snapshot();
            let changed = UI.with(|u| u.borrow().as_ref().is_some_and(|u| u.seen != now));
            if changed {
                render();
            }
        }
    }

    unsafe impl NSWindowDelegate for Target {
        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, n: &NSNotification) {
            // a window of the extension's (`own_window`): only that ends
            let closing = n.object().map(|o| Retained::as_ptr(&o) as usize);
            let main = UI.with(|u| u.borrow().as_ref().map(|u| Retained::as_ptr(&u.window) as usize));
            if closing != main {
                if let Some(e) = crate::ext::get() {
                    e.window_closed();
                }
                return;
            }
            // in the menu bar process the window just closes; the menu bar icon stays and
            // the Dock icon goes (with the extension's windows, if one is still open)
            let app = NSApplication::sharedApplication(self.mtm());
            if !crate::menubar::is_menu_process() {
                app.terminate(None);
                return;
            }
            if let Some(e) = crate::ext::get() {
                e.close_windows();
            }
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

fn with<R>(f: impl FnOnce(&mut Ui) -> R) -> R {
    UI.with(|u| f(u.borrow_mut().as_mut().expect("ui")))
}

pub fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("main thread")
}

pub fn state() -> PathBuf {
    with(|u| u.state.clone())
}

fn go(page: Page) {
    with(|u| u.page = page);
    render();
}

/// Everything the main / permissions pages show that can change behind our back.
fn snapshot() -> String {
    if with(|u| u.page == Page::Main && u.tab == Tab::Other) {
        // plus what the shared header shows (service status, paused)
        let paused = crate::settings::get(&state(), "paused", false);
        let tab = crate::ext::get().map(|e| e.tab_snapshot()).unwrap_or_default();
        return format!("{tab}{:?}{paused}", gui::service_pid());
    }
    let st = state();
    let creds = crate::account::read(&st).unwrap_or_default();
    format!(
        "{:?}{}{}{}{:?}{}{:?}{}{}{}{:?}",
        crate::menubar::status(&st),
        gui::screen_ok(),
        gui::ax_ok(),
        gui::extra_grants() && gui::lan_ok(),
        gui::audio_ok(),
        gui::capture_ok(&st),
        gui::service_pid(),
        gui::ssh_on(),
        crate::agent_plist().map(|p| p.exists()).unwrap_or(false),
        creds.hash_current(),
        gui::addresses()
    )
}

/// Open the window on `page` and run the app until it closes (no menu bar process yet: the
/// first-time setup, or not in /Applications).
pub fn run(mtm: MainThreadMarker, state: PathBuf, page: Page) {
    show(mtm, state, page);
    NSApplication::sharedApplication(mtm).run();
}

/// Open the window on `page` (or bring it to the front there, when it exists already).
pub fn show(mtm: MainThreadMarker, state: PathBuf, page: Page) {
    let app = NSApplication::sharedApplication(mtm);
    // a Dock icon while the window is open, none without one (user 2026-11-11; before that:
    // never). The menu bar icon stands for hyperMAC the rest of the time; LSUIElement too.
    let was = app.activationPolicy();
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    gui::set_app_icon(&app);
    if let Some(window) = UI.with(|u| u.borrow().as_ref().map(|u| u.window.clone())) {
        with(|u| {
            u.state = state;
            u.page = page;
            if !matches!(u.upd, Upd::Downloading(..) | Upd::Installed(..)) {
                u.upd = Upd::Idle;
            }
        });
        render();
        if !window.isVisible() {
            window.center();
        }
        window.makeKeyAndOrderFront(None);
        front(&app, was);
        return;
    }
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, 600.0)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&ns("hyperMAC"));
    let target = Target::new(mtm);
    window.setDelegate(Some(ProtocolObject::from_ref(&*target)));
    app.setMainMenu(Some(&main_menu(mtm, &target)));
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui {
            mtm,
            state,
            window: window.clone(),
            target: target.clone(),
            page,
            actions: Vec::new(),
            seen: String::new(),
            password: None,
            note: String::new(),
            ssh_choice: false,
            upd: Upd::Idle,
            upd_label: None,
            tab: Tab::Host,
            own_actions: Vec::new(),
            binding_own: false,
        })
    });
    render();
    window.center();
    window.makeKeyAndOrderFront(None);
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(2.0, &target, sel!(tick:), None, true)
    };
    front(&app, was);
}

/// This program in front, with a menu bar that answers. A program that is the active one while
/// it turns from a menu bar program (`was`) into a regular one keeps the menu bar of before:
/// its own menus are drawn and the Apple menu too, and neither opens (user 2026-12-21: "左边的
/// hypermac点了没响应", "苹果也点了没响应", gone after closing and opening the window). The menu
/// bar is made anew when a program becomes the active one: the Dock in front for a moment, then
/// this program (as the VM program does, vm/src/console.rs `regular`).
fn front(app: &NSApplication, was: NSApplicationActivationPolicy) {
    if was == NSApplicationActivationPolicy::Regular {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        return;
    }
    let dock = objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(&ns("com.apple.dock"));
    if let Some(d) = dock.firstObject() {
        #[allow(deprecated)]
        d.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        dispatch2::DispatchQueue::main().exec_async(|| {
            let Some(mtm) = MainThreadMarker::new() else { return };
            #[allow(deprecated)]
            NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        });
    });
}

/// Re-render the window if it is open (the menu bar changed something it shows).
pub fn refresh_if_open() {
    if UI.with(|u| u.borrow().as_ref().is_some_and(|u| u.window.isVisible())) {
        render();
    }
}

/// Quit / Cancel: the window closes; the app ends too, unless it is the menu bar process.
fn quit() {
    if crate::menubar::is_menu_process() {
        if let Some(w) = UI.with(|u| u.borrow().as_ref().map(|u| u.window.clone())) {
            w.performClose(None);
        }
    } else {
        NSApplication::sharedApplication(mtm()).terminate(None);
    }
}

/// The menu bar while the window is open. The app menu has what is not a setting and is
/// seldom needed (user 2026-11-11: not in the window): the version, Check for Updates,
/// Get kRDPclient, Restart Service, Uninstall.
fn main_menu(mtm: MainThreadMarker, target: &Target) -> Retained<NSMenu> {
    let item = |title: &str, action: objc2::runtime::Sel, key: &str| unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(title), Some(action), &ns(key))
    };
    let ours = |title: &str, action: objc2::runtime::Sel| {
        let i = item(title, action, "");
        unsafe { i.setTarget(Some(target)) };
        i
    };
    let bar = NSMenu::new(mtm);
    let app_menu = NSMenu::new(mtm);
    let about = NSMenuItem::new(mtm);
    about.setTitle(&ns(&format!("hyperMAC {}", gui::version())));
    about.setEnabled(false);
    app_menu.addItem(&about);
    app_menu.addItem(&ours(t("检查更新…", "Check for Updates…", "アップデートを確認…"), sel!(menuUpdate:)));
    app_menu.addItem(&ours(t("发送日志…", "Send Logs…", "ログを送信…"), sel!(menuSendLogs:)));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&ours(t("下载 kRDPclient", "Get kRDPclient", "kRDPclient を入手"), sel!(menuClient:)));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&ours(t("重启服务", "Restart Service", "サービスを再起動"), sel!(menuRestart:)));
    app_menu.addItem(&ours(t("卸载…", "Uninstall…", "アンインストール…"), sel!(menuUninstall:)));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    // ⌘Q: in the menu bar process it closes the window (the icon stays; Pause is in its menu)
    if crate::menubar::is_menu_process() {
        app_menu.addItem(&item(t("关闭窗口", "Close Window", "ウインドウを閉じる"), sel!(performClose:), "q"));
    } else {
        app_menu.addItem(&item(t("退出 hyperMAC", "Quit hyperMAC", "hyperMAC を終了"), sel!(terminate:), "q"));
    }
    let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(t("编辑", "Edit", "編集")));
    edit.addItem(&item(t("剪切", "Cut", "カット"), sel!(cut:), "x"));
    edit.addItem(&item(t("拷贝", "Copy", "コピー"), sel!(copy:), "c"));
    edit.addItem(&item(t("粘贴", "Paste", "ペースト"), sel!(paste:), "v"));
    edit.addItem(&item(t("全选", "Select All", "すべてを選択"), sel!(selectAll:), "a"));
    let window_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(t("窗口", "Window", "ウインドウ")));
    window_menu.addItem(&item(t("关闭", "Close", "閉じる"), sel!(performClose:), "w"));
    for sub in [app_menu, edit, window_menu] {
        let holder = NSMenuItem::new(mtm);
        holder.setSubmenu(Some(&sub));
        bar.addItem(&holder);
    }
    bar
}

// ---- building blocks ----------------------------------------------------------------------

/// An action for a control: its tag indexes this render's action list.
pub fn bind(control: &NSControl, action: impl Fn() + 'static) {
    with(|u| {
        if u.binding_own {
            u.own_actions.push(Rc::new(action));
            control.setTag(OWN_TAG + (u.own_actions.len() - 1) as isize);
        } else {
            u.actions.push(Rc::new(action));
            control.setTag((u.actions.len() - 1) as isize);
        }
        unsafe {
            control.setTarget(Some(&u.target));
            control.setAction(Some(sel!(act:)));
        }
    });
}

/// A window of the extension's own, beside the main one: its controls act through the same
/// target (`own_bind`), and its closing is told to the extension (`Extension::window_closed`).
pub fn own_window(window: &NSWindow) {
    with(|u| window.setDelegate(Some(ProtocolObject::from_ref(&*u.target))));
}

/// Build that window's content in `f`: the controls bound meanwhile go to its own action list
/// (which starts empty), not to the main window's.
pub fn own_bind(f: impl FnOnce()) {
    with(|u| {
        u.own_actions.clear();
        u.binding_own = true;
    });
    f();
    with(|u| u.binding_own = false);
}

/// That window is gone: so are its actions.
pub fn own_clear() {
    with(|u| u.own_actions.clear());
}

/// Any view as a plain NSView (retained).
pub fn as_view(v: &NSView) -> Retained<NSView> {
    v.retain()
}

pub fn label(text: &str, size: f64, weight: f64, color: &NSColor) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&ns(text), mtm());
    l.setFont(Some(&NSFont::systemFontOfSize_weight(size, weight)));
    l.setTextColor(Some(color));
    l
}

pub fn wrapping(text: &str, size: f64, color: &NSColor, width: f64) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&ns(text), mtm());
    l.setFont(Some(&NSFont::systemFontOfSize(size)));
    l.setTextColor(Some(color));
    l.setPreferredMaxLayoutWidth(width);
    l.setSelectable(false);
    l
}

pub fn fixed_size(v: &NSView, w: f64, h: f64) {
    v.setTranslatesAutoresizingMaskIntoConstraints(false);
    v.widthAnchor().constraintEqualToConstant(w).setActive(true);
    v.heightAnchor().constraintEqualToConstant(h).setActive(true);
}

pub fn same_width(v: &NSView, of: &NSView, minus: f64) {
    v.setTranslatesAutoresizingMaskIntoConstraints(false);
    v.widthAnchor().constraintEqualToAnchor_constant(&of.widthAnchor(), -minus).setActive(true);
}

/// An SF Symbol, or one of the systems' own marks ("os.windows", "os.linux", "os.freebsd":
/// SF Symbols has Apple's only). Those are assets/os/*.svg, drawn in the tint like a symbol.
pub fn symbol(name: &str, size: f64) -> Option<Retained<NSImage>> {
    let svg: Option<&'static [u8]> = match name {
        "os.windows" => Some(include_bytes!("../../assets/os/windows.svg")),
        "os.linux" => Some(include_bytes!("../../assets/os/linux.svg")),
        "os.freebsd" => Some(include_bytes!("../../assets/os/freebsd.svg")),
        _ => None,
    };
    if let Some(svg) = svg {
        let img = NSImage::initWithData(<NSImage as objc2::AnyThread>::alloc(), &objc2_foundation::NSData::with_bytes(svg))?;
        img.setTemplate(true);
        // a symbol's glyph is about this much larger than its point size
        img.setSize(NSSize::new(size + 3.0, size + 3.0));
        return Some(img);
    }
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), None)?;
    let cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { NSFontWeightSemibold });
    img.imageWithSymbolConfiguration(&cfg)
}

/// A white symbol on a coloured rounded square, like System Settings' rows.
fn tile(name: &str, color: &NSColor) -> Retained<NSView> {
    let b = NSBox::new(mtm());
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setBorderWidth(0.0);
    b.setCornerRadius(7.0);
    b.setFillColor(color);
    b.setContentViewMargins(NSSize::new(0.0, 0.0));
    if let Some(img) = symbol(name, 13.0) {
        let iv = NSImageView::imageViewWithImage(&img, mtm());
        iv.setContentTintColor(Some(&NSColor::whiteColor()));
        iv.setImageScaling(NSImageScaling::ScaleNone);
        b.setContentView(Some(&iv));
    }
    fixed_size(&b, 28.0, 28.0);
    b.into_super()
}

pub fn hstack(views: &[&NSView], spacing: f64) -> Retained<NSStackView> {
    let s = NSStackView::new(mtm());
    s.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    s.setAlignment(NSLayoutAttribute::CenterY);
    s.setSpacing(spacing);
    for v in views {
        s.addArrangedSubview(v);
    }
    s
}

pub fn vstack(views: &[&NSView], spacing: f64) -> Retained<NSStackView> {
    let s = NSStackView::new(mtm());
    s.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    s.setAlignment(NSLayoutAttribute::Leading);
    s.setSpacing(spacing);
    for v in views {
        s.addArrangedSubview(v);
    }
    s
}

pub fn spacer() -> Retained<NSView> {
    let v = NSView::new(mtm());
    v.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);
    v
}

/// One row: icon tile, title (+ subtitle), the control at the right.
pub fn row(icon: Option<(&str, Retained<NSColor>)>, title: &str, subtitle: Option<&str>, accessory: Option<&NSView>) -> Retained<NSView> {
    let title_l = label(title, 13.0, unsafe { NSFontWeightRegular }, &NSColor::labelColor());
    row_of(icon, &title_l, subtitle, accessory)
}

/// A row whose explanation is behind a question mark beside the title, not under it.
fn row_help(icon: Option<(&str, Retained<NSColor>)>, title: &str, help: &str, accessory: Option<&NSView>) -> Retained<NSView> {
    let title_l = label(title, 13.0, unsafe { NSFontWeightRegular }, &NSColor::labelColor());
    row_of(icon, &hstack(&[&title_l, &question(help)], 5.0), None, accessory)
}

/// A small question mark; a click shows `text` in a bubble, a click elsewhere closes it.
fn question(text: &str) -> Retained<NSButton> {
    let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(t("说明", "Help", "説明")), None, None, mtm()) };
    b.setBordered(false);
    if let Some(img) = symbol("questionmark.circle", 12.0) {
        b.setImage(Some(&img));
        b.setImagePosition(NSCellImagePosition::ImageOnly);
    }
    b.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
    let (me, text) = (b.clone(), text.to_string());
    bind(&b, move || {
        // (a width of its own: the bubble takes the smallest one that fits, which for wrapping
        // text is none; a short text keeps to one line)
        let line = label(&text, 12.0, unsafe { NSFontWeightRegular }, &NSColor::labelColor());
        let width = (line.fittingSize().width + 4.0).min(300.0);
        let l = wrapping(&text, 12.0, &NSColor::labelColor(), width);
        l.setTranslatesAutoresizingMaskIntoConstraints(false);
        l.widthAnchor().constraintEqualToConstant(width).setActive(true);
        // (constraints, not a stack's insets: the bubble squeezed those out)
        let v = NSView::new(mtm());
        v.addSubview(&l);
        l.topAnchor().constraintEqualToAnchor_constant(&v.topAnchor(), 12.0).setActive(true);
        v.bottomAnchor().constraintEqualToAnchor_constant(&l.bottomAnchor(), 12.0).setActive(true);
        l.leadingAnchor().constraintEqualToAnchor_constant(&v.leadingAnchor(), 14.0).setActive(true);
        v.trailingAnchor().constraintEqualToAnchor_constant(&l.trailingAnchor(), 14.0).setActive(true);
        let c = NSViewController::new(mtm());
        c.setView(&v);
        let pop = NSPopover::new(mtm());
        pop.setBehavior(NSPopoverBehavior::Transient);
        pop.setContentViewController(Some(&c));
        pop.setContentSize(v.fittingSize());
        // (AppKit keeps it for as long as it is shown)
        pop.showRelativeToRect_ofView_preferredEdge(me.bounds(), &me, objc2_foundation::NSRectEdge::MaxY);
    });
    b
}

fn row_of(icon: Option<(&str, Retained<NSColor>)>, heading: &NSView, subtitle: Option<&str>, accessory: Option<&NSView>) -> Retained<NSView> {
    let texts = vstack(&[heading], 2.0);
    if let Some(s) = subtitle {
        let sub = wrapping(s, 11.0, &NSColor::secondaryLabelColor(), 300.0);
        sub.setMaximumNumberOfLines(2);
        texts.addArrangedSubview(&sub);
    }
    texts.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);
    let r = NSStackView::new(mtm());
    r.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    r.setAlignment(NSLayoutAttribute::CenterY);
    r.setSpacing(10.0);
    r.setEdgeInsets(NSEdgeInsets { top: 5.0, left: 12.0, bottom: 5.0, right: 12.0 });
    if let Some((name, color)) = icon {
        r.addArrangedSubview(&tile(name, &color));
    }
    r.addArrangedSubview(&texts);
    r.addArrangedSubview(&spacer());
    if let Some(a) = accessory {
        r.addArrangedSubview(a);
    }
    r.setTranslatesAutoresizingMaskIntoConstraints(false);
    r.heightAnchor().constraintGreaterThanOrEqualToConstant(40.0).setActive(true);
    r.into_super()
}

/// Rows on one rounded card, hairlines between them.
fn card(rows: &[Retained<NSView>]) -> Retained<NSView> {
    let b = NSBox::new(mtm());
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setCornerRadius(10.0);
    b.setBorderWidth(1.0);
    b.setBorderColor(&NSColor::separatorColor());
    b.setFillColor(&NSColor::controlBackgroundColor());
    b.setContentViewMargins(NSSize::new(0.0, 0.0));
    let s = vstack(&[], 0.0);
    // trailing: the hairlines start after the icon column, like System Settings
    s.setAlignment(NSLayoutAttribute::Trailing);
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            let line = NSBox::new(mtm());
            line.setBoxType(NSBoxType::Separator);
            s.addArrangedSubview(&line);
            same_width(&line, &s, 52.0);
            s.setCustomSpacing_afterView(0.0, &line);
        }
        s.addArrangedSubview(r);
        same_width(r, &s, 0.0);
    }
    b.setContentView(Some(&s));
    b.into_super()
}

/// A section: a small heading over a card (and an optional footnote under it).
pub fn section(root: &NSStackView, heading: &str, rows: &[Retained<NSView>], footnote: Option<&str>) {
    let h = label(heading, 12.0, unsafe { NSFontWeightSemibold }, &NSColor::secondaryLabelColor());
    let c = card(rows);
    let s = vstack(&[&h, &c], 5.0);
    s.setEdgeInsets(NSEdgeInsets { top: 0.0, left: 0.0, bottom: 0.0, right: 0.0 });
    if let Some(f) = footnote {
        let l = wrapping(f, 11.0, &NSColor::secondaryLabelColor(), COLUMN - 20.0);
        s.addArrangedSubview(&l);
    }
    root.addArrangedSubview(&s);
    same_width(&s, root, insets(root));
    same_width(&c, &s, 0.0);
}

pub fn button(title: &str, action: impl Fn() + 'static) -> Retained<NSButton> {
    let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(title), None, None, mtm()) };
    b.setBezelStyle(NSBezelStyle::Push);
    bind(&b, action);
    b
}

pub fn primary(title: &str, action: impl Fn() + 'static) -> Retained<NSButton> {
    let b = button(title, action);
    b.setKeyEquivalent(&ns("\r"));
    b
}

pub fn switch(on: bool, action: impl Fn(bool) + 'static) -> Retained<NSSwitch> {
    let s = NSSwitch::new(mtm());
    s.setState(if on { 1 } else { 0 });
    let me = s.clone();
    bind(&s, move || action(me.state() == 1));
    s
}

fn check(ok: bool, fix: impl Fn() + 'static) -> Retained<NSView> {
    if ok {
        let mark = symbol("checkmark.circle.fill", 15.0).map(|img| {
            let iv = NSImageView::imageViewWithImage(&img, mtm());
            iv.setContentTintColor(Some(&NSColor::systemGreenColor()));
            iv
        });
        let l = label(t("已允许", "Allowed", "許可済み"), 12.0, unsafe { NSFontWeightMedium }, &NSColor::systemGreenColor());
        match mark {
            Some(m) => as_view(&hstack(&[&m, &l], 4.0)),
            None => as_view(&l),
        }
    } else {
        as_view(&button(t("去设置…", "Open Settings…", "設定を開く…"), fix))
    }
}

/// The same for a permission macOS asks about itself: the button has it ask (`ask`: true =
/// asked now), and opens System Settings at `settings` when that no longer brings a question.
fn check_ask(ok: bool, ask: impl Fn() -> bool + 'static, settings: &'static str) -> Retained<NSView> {
    if ok {
        return check(true, || {});
    }
    as_view(&button(t("允许…", "Allow…", "許可…"), move || {
        if !ask() {
            gui::open(settings);
        }
    }))
}

pub fn copy(text: String) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    unsafe { pb.setString_forType(&ns(&text), NSPasteboardTypeString) };
}

/// The app icon, big, with the title and a status line beside it; returns the row (the main
/// page puts the About card at its right end).
fn header(root: &NSStackView, title: &str, status: Option<(&str, Retained<NSColor>)>) -> Retained<NSStackView> {
    let icon = NSApplication::sharedApplication(mtm()).applicationIconImage();
    let mut views: Vec<Retained<NSView>> = Vec::new();
    if let Some(img) = icon {
        let iv = NSImageView::imageViewWithImage(&img, mtm());
        fixed_size(&iv, 64.0, 64.0);
        views.push(as_view(&iv));
    }
    let title_l = label(title, 22.0, unsafe { NSFontWeightBold }, &NSColor::labelColor());
    let texts = vstack(&[&title_l], 3.0);
    if let Some((text, color)) = status {
        let dot = label("●", 11.0, unsafe { NSFontWeightRegular }, &color);
        let l = label(text, 12.0, unsafe { NSFontWeightMedium }, &NSColor::secondaryLabelColor());
        texts.addArrangedSubview(&hstack(&[&dot, &l], 4.0));
    }
    views.push(as_view(&texts));
    let refs: Vec<&NSView> = views.iter().map(|v| &**v).collect();
    let h = hstack(&refs, 14.0);
    root.addArrangedSubview(&h);
    h
}

fn paragraph(root: &NSStackView, text: &str) {
    let p = wrapping(text, 13.0, &NSColor::labelColor(), WIDTH - 40.0);
    root.addArrangedSubview(&p);
    same_width(&p, root, insets(root));
}

pub fn buttons_right(root: &NSStackView, left: Option<Retained<NSView>>, buttons: &[Retained<NSButton>]) {
    let mut views: Vec<Retained<NSView>> = Vec::new();
    if let Some(l) = left {
        views.push(l);
    }
    views.push(spacer());
    for b in buttons {
        views.push(as_view(b));
    }
    let refs: Vec<&NSView> = views.iter().map(|v| &**v).collect();
    let bar = hstack(&refs, 8.0);
    root.addArrangedSubview(&bar);
    same_width(&bar, root, insets(root));
}

// ---- pages --------------------------------------------------------------------------------

/// `root` as the window's content, `width` wide and as high as it needs.
pub fn set_content(window: &NSWindow, root: &NSStackView, width: f64) {
    root.setTranslatesAutoresizingMaskIntoConstraints(false);
    root.widthAnchor().constraintEqualToConstant(width).setActive(true);
    // keep the window's top edge where it is while its height follows the content
    let old = window.frame();
    window.setContentView(Some(root));
    root.layoutSubtreeIfNeeded();
    let size = root.fittingSize();
    let content = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, size.height));
    let frame = window.frameRectForContentRect(content);
    let top = old.origin.y + old.size.height;
    window.setFrame_display(
        NSRect::new(NSPoint::new(old.origin.x, top - frame.size.height), frame.size),
        true,
    );
}

/// Rebuild the window's content for the current page.
pub fn render() {
    let (window, page) = with(|u| {
        u.actions.clear();
        u.password = None;
        (u.window.clone(), u.page)
    });
    let root = vstack(&[], 12.0);
    root.setEdgeInsets(NSEdgeInsets { top: 16.0, left: 20.0, bottom: 16.0, right: 20.0 });
    root.setDistribution(NSStackViewDistribution::Fill);
    match page {
        Page::NotInApplications => page_not_in_applications(&root),
        Page::Welcome => page_welcome(&root),
        Page::Permissions => page_permissions(&root),
        Page::Ssh => page_ssh(&root),
        Page::Tokens => page_tokens(&root),
        Page::Main => {
            main_header(&root);
            tabs(&root);
            match with(|u| u.tab) {
                Tab::Host => page_main(&root),
                Tab::Other => {
                    if let Some(e) = crate::ext::get() {
                        e.tab_page(&root, MAIN_WIDTH);
                    }
                }
            }
        }
    }
    let width = if page == Page::Main { MAIN_WIDTH } else { WIDTH };
    set_content(&window, &root, width);
    let pw = with(|u| {
        u.seen = String::new();
        u.password.clone()
    });
    let now = snapshot();
    with(|u| u.seen = now);
    if let Some(f) = pw {
        window.makeFirstResponder(Some(&f));
    }
}

/// The Host | (the extension's tab) switch at the top of the main page; nothing without one.
fn tabs(root: &NSStackView) {
    let Some(other) = crate::ext::get().and_then(|e| e.tab()) else { return };
    let labels = [ns(t("主机", "Host", "ホスト")), ns(other)];
    let refs: Vec<&NSString> = labels.iter().map(|l| &**l).collect();
    let seg = unsafe { NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
        &objc2_foundation::NSArray::from_slice(&refs),
        NSSegmentSwitchTracking::SelectOne,
        None,
        None,
        mtm(),
    ) };
    seg.setSegmentStyle(NSSegmentStyle::Automatic);
    seg.setSelectedSegment(if with(|u| u.tab) == Tab::Other { 1 } else { 0 });
    let weak = objc2::rc::Weak::from_retained(&seg);
    bind(&seg, move || {
        let Some(seg) = weak.load() else { return };
        let tab = if seg.selectedSegment() == 1 { Tab::Other } else { Tab::Host };
        if with(|u| std::mem::replace(&mut u.tab, tab)) != tab {
            render();
        }
    });
    // pinned to the centre: between two spacers in a stack it jumped from centre to right
    // between the tabs (the layout picked either spacer to stretch)
    let bar = NSView::new(mtm());
    seg.setTranslatesAutoresizingMaskIntoConstraints(false);
    bar.addSubview(&seg);
    seg.centerXAnchor().constraintEqualToAnchor(&bar.centerXAnchor()).setActive(true);
    seg.topAnchor().constraintEqualToAnchor(&bar.topAnchor()).setActive(true);
    seg.bottomAnchor().constraintEqualToAnchor(&bar.bottomAnchor()).setActive(true);
    root.addArrangedSubview(&bar);
    same_width(&bar, root, insets(root));
}

fn page_not_in_applications(root: &NSStackView) {
    // an installed copy is there already: this one (opened in the dmg) can replace it itself,
    // which Finder will not do while the menu bar icon or a virtual machine runs from it
    let installed = std::path::Path::new("/Applications/hyperMAC.app").exists();
    let this = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok()).and_then(|e| crate::app_bundle(&e));
    if let (true, Some(this)) = (installed, this) {
        header(root, t("更新已安装的 hyperMAC", "Update the installed hyperMAC", "インストール済みの hyperMAC をアップデート"), None);
        paragraph(
            root,
            &pick(
                format!("「应用程序」里已经有一份 hyperMAC。点「更新」用这一份（{}）替换它，然后重启服务和菜单栏图标；正在运行的虚拟机不受影响，正在连着的远程会话会断开几秒。", gui::version()),
                format!("There is a hyperMAC in Applications already. Update replaces it with this copy ({}) and restarts the service and the menu bar icon; virtual machines that are running go on, a remote session in progress drops for a few seconds.", gui::version()),
                format!("「アプリケーション」にはすでに hyperMAC があります。「アップデート」をクリックすると、このコピー（{}）で置き換えて、サービスとメニューバーのアイコンを再起動します。実行中の仮想マシンには影響せず、接続中のリモートセッションは数秒切断されます。", gui::version()),
            ),
        );
        buttons_right(
            root,
            None,
            &[
                button(t("退出", "Quit", "終了"), quit),
                primary(t("更新", "Update", "アップデート"), move || match crate::update::install_from(&this) {
                    Ok(app) => {
                        // the service and the menu bar icon start again on the new files; the
                        // icon's process opens the window. Never set up: just open the new app.
                        if crate::agent_plist().map(|p| p.exists()).unwrap_or(false) {
                            gui::restart_service();
                            crate::menubar::restart(&state(), true);
                        } else {
                            let _ = std::process::Command::new("/bin/sh").arg("-c").arg(format!("sleep 1; /usr/bin/open -n '{}'", app.display())).spawn();
                        }
                        NSApplication::sharedApplication(mtm()).terminate(None);
                    }
                    Err(e) => gui::error(mtm(), t("没能更新", "The update failed", "アップデートできませんでした"), &format!("{e:#}")),
                }),
            ],
        );
        return;
    }
    header(root, t("先把 hyperMAC 拖进「应用程序」", "Move hyperMAC to Applications first", "先に hyperMAC を「アプリケーション」に移動してください"), None);
    paragraph(
        root,
        t(
            "hyperMAC 要从「应用程序」文件夹里运行，开机自启才能一直找到它。请把 hyperMAC 拖进「应用程序」（dmg 窗口里的箭头指的就是那里），然后从那里打开。",
            "hyperMAC has to run from the Applications folder so that the login item always finds it. Drag hyperMAC into Applications (where the arrow in the dmg window points), then open it from there.",
            "ログイン時の自動起動がいつでも見つけられるよう、hyperMAC は「アプリケーション」フォルダから実行する必要があります。hyperMAC を「アプリケーション」にドラッグして（dmg ウインドウの矢印の先です）、そこから開いてください。",
        ),
    );
    buttons_right(
        root,
        None,
        &[
            button(t("退出", "Quit", "終了"), quit),
            primary(t("打开「应用程序」", "Open Applications", "「アプリケーション」を開く"), || gui::open("/Applications")),
        ],
    );
}

fn page_welcome(root: &NSStackView) {
    let user = crate::account::mac_user();
    header(root, t("欢迎使用 hyperMAC", "Welcome to hyperMAC", "hyperMAC へようこそ"), None);
    paragraph(
        root,
        t(
            "从别的电脑连进这台 Mac 的桌面。登录用的就是这台 Mac 的账号和登录密码，不用另记密码。",
            "Reach this Mac's desktop from another computer. You log in with this Mac's own account and login password; there is nothing new to remember.",
            "ほかのコンピュータからこのMacのデスクトップに接続します。ログインにはこのMac自身のアカウントとログインパスワードを使うので、新しく覚えるものはありません。",
        ),
    );
    let field = NSSecureTextField::initWithFrame(
        NSSecureTextField::alloc(mtm()),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(220.0, 24.0)),
    );
    field.setPlaceholderString(Some(&ns(t("登录密码", "Login password", "ログインパスワード"))));
    fixed_size(&field, 220.0, 24.0);
    bind(&field, welcome_continue);
    let subtitle = t("请输入这台 Mac 的登录密码", "Type this Mac's login password", "このMacのログインパスワードを入力");
    section(
        root,
        t("账号", "ACCOUNT", "アカウント"),
        &[row(Some(("person.fill", NSColor::systemBlueColor())), &user, Some(subtitle), Some(&field))],
        Some(t(
            "系统会核对这个密码。hyperMAC 不保存密码本身，只存 mstsc 登录要用的一个哈希；你以后改了 Mac 密码，旧密码立刻就不能再登录。",
            "The system checks the password. hyperMAC does not keep it, only a hash that mstsc's login needs; once you change the Mac password, the old one no longer logs in.",
            "パスワードはシステムが確認します。hyperMAC はパスワード自体を保存せず、mstsc のログインに必要なハッシュだけを保存します。Macのパスワードを変更すると、古いパスワードではすぐにログインできなくなります。",
        )),
    );
    let note = with(|u| {
        u.password = Some(field.clone());
        u.note.clone()
    });
    let left = (!note.is_empty())
        .then(|| as_view(&label(&note, 12.0, unsafe { NSFontWeightMedium }, &NSColor::systemRedColor())));
    buttons_right(
        root,
        left,
        &[
            button(t("取消", "Cancel", "キャンセル"), quit),
            primary(t("继续", "Continue", "続ける"), welcome_continue),
        ],
    );
}

fn welcome_continue() {
    let Some(field) = with(|u| u.password.clone()) else { return };
    let pw = field.stringValue().to_string();
    let user = crate::account::mac_user();
    let note = if pw.is_empty() {
        t("请输入密码（Mac 没设登录密码的话，先在「用户与群组」里设一个）", "Type the password (no login password on this Mac? set one in Users & Groups first)", "パスワードを入力してください（Macにログインパスワードがない場合は、先に「ユーザとグループ」で設定してください）")
    } else if crate::account::set_system(&state(), &user, &pw).is_ok() {
        with(|u| u.note.clear());
        gui::request_permissions(&state());
        return go(Page::Permissions);
    } else {
        t("密码不对，请再试一次", "That is not the password, try again", "パスワードが違います。もう一度お試しください")
    };
    with(|u| u.note = note.into());
    render();
}

fn permission_rows() -> Vec<Retained<NSView>> {
    let mut rows = vec![
        row(
            Some(("record.circle", NSColor::systemRedColor())),
            t("屏幕录制", "Screen Recording", "画面収録"),
            Some(t("没有它客户端是黑屏", "Without it the screen stays black", "これがないとクライアントの画面が真っ黒になります")),
            Some(&check(gui::screen_ok(), || gui::open(gui::SETTINGS_SCREEN))),
        ),
        row(
            Some(("hand.point.up.left.fill", NSColor::systemBlueColor())),
            t("辅助功能", "Accessibility", "アクセシビリティ"),
            Some(t("键盘鼠标要用；需自己在列表里打开开关", "For keyboard and mouse; switch it on in the list yourself", "キーボードとマウス用。一覧で自分でオンにします")),
            Some(&check(gui::ax_ok(), || gui::open(gui::SETTINGS_AX))),
        ),
    ];
    // the three macOS asks about itself at the first use: asked here, ahead of it (gui.rs)
    if gui::extra_grants() {
        // (the first press tries, which is what makes macOS ask; a later one: it was refused)
        thread_local!(static LAN_ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        rows.push(row(
            Some(("network", NSColor::systemGreenColor())),
            t("本地网络", "Local Network", "ローカルネットワーク"),
            Some(t("kRDPclient「查找 keelOS」找到这台 Mac、融合模式要用", "For kRDPclient's Discover keelOS and for coherence mode", "kRDPclient の「keelOS を検索」とコヒーレンスモード用")),
            Some(&check_ask(gui::lan_ok(), || !LAN_ASKED.replace(true), gui::SETTINGS_LAN)),
        ));
        if let Some(ok) = gui::audio_ok() {
            rows.push(row(
                Some(("speaker.wave.2.fill", NSColor::systemOrangeColor())),
                t("系统录音", "System Audio Recording", "システムオーディオ録音"),
                Some(t("声音送到客户端，这台 Mac 同时静音", "The sound plays on the client, the Mac stays silent", "音をクライアントで再生し、このMacは消音します")),
                Some(&check_ask(ok, gui::request_audio, gui::SETTINGS_AUDIO)),
            ));
        }
        let screen = gui::screen_ok();
        rows.push(row(
            Some(("display", NSColor::systemPurpleColor())),
            t("直接采集屏幕和音频", "Direct Screen and Audio Capture", "画面とオーディオの直接収録"),
            Some(if screen {
                t("macOS 会再确认一次，点「允许」", "macOS asks once more: choose Allow", "macOS がもう一度確認します。「許可」を選びます")
            } else {
                t("先允许「屏幕录制」，再点这里", "Allow Screen Recording first, then this", "先に「画面収録」を許可してから")
            }),
            Some(&check_ask(gui::capture_ok(&state()), || gui::request_capture(&state()), gui::SETTINGS_SCREEN)),
        ));
    }
    rows
}

fn page_permissions(root: &NSStackView) {
    header(root, t("授权", "Permissions", "アクセス許可"), None);
    paragraph(
        root,
        t(
            "前两项在「系统设置 → 隐私与安全性」里允许；其余的 macOS 会各弹一次窗，点「允许」。允许后这里会自动变成绿色（「屏幕录制」有时要重开 hyperMAC 才显示）。",
            "Allow the first two in System Settings → Privacy & Security; for the others macOS asks once each: choose Allow. They turn green here once allowed (Screen Recording sometimes only after hyperMAC is reopened).",
            "最初の2つは「システム設定 → プライバシーとセキュリティ」で許可します。残りは macOS が1回ずつ確認するので「許可」を選びます。許可するとここが自動的に緑になります（「画面収録」は hyperMAC を開き直さないと反映されないことがあります）。",
        ),
    );
    section(
        root,
        t("权限", "PERMISSIONS", "アクセス許可"),
        &permission_rows(),
        Some(t(
            "现在没点的，macOS 会在第一次用到时再问：有人查找这台 Mac、第一次连上时。",
            "What is left open here macOS asks about at the first use: when this Mac is looked for, at the first connection.",
            "ここで許可しなかったものは、最初に使うとき（このMacが検索されたとき、最初の接続時）に macOS が確認します。",
        )),
    );
    let go_on = || {
        if let Err(e) = crate::install(&state()) {
            gui::error(mtm(), t("没能装上自启", "Could not install the login item", "ログイン項目をインストールできませんでした"), &format!("{e:#}"));
        }
        go(if gui::ssh_on() { Page::Main } else { Page::Ssh });
    };
    let skip = crate::ext::get().and_then(|e| e.without_host());
    buttons_right(
        root,
        None,
        &[
            // someone who wants the extension's desktops only (hyperMAC: the virtual machines):
            // no grants, the Mac's own desktop off (the switch is on the main page's Host tab)
            button(skip.unwrap_or_default(), move || {
                if let Err(e) = crate::settings::set(&state(), "host_desktop", false) {
                    gui::error(mtm(), t("没能保存", "Could not save", "保存できませんでした"), &format!("{e:#}"));
                }
                go_on();
            }),
            // without Accessibility a client sees the screen and can do nothing on it: say so
            // on the button, so that this is a choice and not a surprise later
            primary(if gui::ax_ok() { t("继续", "Continue", "続ける") } else { t("继续（只能看，不能操作）", "Continue (View Only)", "続ける（表示のみ、操作不可）") }, go_on),
        ][if skip.is_some() { 0 } else { 1 }..],
    );
}

/// "3 分钟前" for the token list.
fn ago(then: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let d = now.saturating_sub(then);
    let (n, unit) = match d {
        0..=119 => return t("刚刚", "just now", "たった今").into(),
        120..=7199 => (d / 60, t(" 分钟前", " minutes ago", "分前")),
        7200..=172_799 => (d / 3600, t(" 小时前", " hours ago", "時間前")),
        _ => (d / 86400, t(" 天前", " days ago", "日前")),
    };
    format!("{n}{unit}")
}

/// The tokens made so far: who for, when, last used; each can be taken away.
fn page_tokens(root: &NSStackView) {
    header(root, t("kRDPclient token", "kRDPclient tokens", "kRDPclient トークン"), None);
    let st = state();
    let tokens = crate::web::read_tokens(&st.join("tokens.json"));
    let mut list: Vec<(String, crate::web::TokenInfo)> =
        tokens.sha256.iter().map(|h| (h.clone(), tokens.info.get(h).cloned().unwrap_or_default())).collect();
    list.sort_by_key(|(_, i)| std::cmp::Reverse(i.last_used.max(i.created)));
    let rows: Vec<Retained<NSView>> = list
        .iter()
        .map(|(hash, i)| {
            let title = match (i.name.is_empty(), i.id.is_empty()) {
                (false, false) => format!("{} · keel_{}_…", i.name, i.id),
                (true, false) => format!("keel_{}_…", i.id),
                // made before the list existed: only the hash is known
                _ => format!("{} {}…", t("早期的 token，哈希", "An early token, hash", "初期のトークン、ハッシュ"), &hash[..hash.len().min(12)]),
            };
            let made = if i.created == 0 { t("创建时间不详", "made: not known", "作成日時不明").to_string() } else { format!("{} {}", t("创建于", "made", "作成"), ago(i.created)) };
            let used = if i.last_used == 0 { t("还没用过", "never used", "未使用").to_string() } else { format!("{} {}", t("最后使用", "last used", "最終使用"), ago(i.last_used)) };
            let hash = hash.clone();
            let del = button(t("删除", "Delete", "削除"), move || {
                if let Err(e) = crate::web::revoke_token(&state(), &hash) {
                    gui::error(mtm(), t("没能删除", "Could not delete", "削除できませんでした"), &format!("{e:#}"));
                }
                render();
            });
            del.setHasDestructiveAction(true);
            row(Some(("key.fill", NSColor::systemOrangeColor())), &title, Some(&format!("{made} · {used}")), Some(&del))
        })
        .collect();
    if rows.is_empty() {
        paragraph(root, t("还没有 token。", "No tokens yet.", "トークンはまだありません。"));
    } else {
        section(
            root,
            t("已发出的 token", "TOKENS", "発行済みトークン"),
            &rows,
            Some(t(
                "kRDPclient 用 Mac 密码添加主机时会自己换一个 token。删除后，用它的客户端要重新添加主机；已经连着的会话不受影响。「最后使用」从这一版开始记。",
                "kRDPclient trades the Mac password for a token of its own when it adds this host. After a delete, the client that used it must add the host again; a session that is up stays. Last used is recorded from this version on.",
                "kRDPclient は、Macのパスワードでホストを追加するときに自分用のトークンと引き換えます。削除すると、そのトークンを使っていたクライアントはホストを追加し直す必要があります。接続中のセッションには影響しません。「最終使用」はこのバージョンから記録されます。",
            )),
        );
    }
    buttons_right(
        root,
        None,
        &[
            button(t("新建…", "New…", "新規…"), || {
                gui::token_dialog(mtm(), &state());
                render();
            }),
            primary(t("完成", "Done", "完了"), || go(Page::Main)),
        ],
    );
}

fn page_ssh(root: &NSStackView) {
    header(root, t("远程登录（SSH）", "Remote Login (SSH)", "リモートログイン（SSH）"), None);
    paragraph(
        root,
        t(
            "打开后，可以在 kRDPclient 里直接开这台 Mac 的终端。SSH 也用这台 Mac 的账号和密码；局域网里能连到这台 Mac 22 端口的人都可以尝试登录。不需要的话保持关闭，以后随时能在 hyperMAC 里打开。",
            "With it on, kRDPclient can open a terminal on this Mac. SSH also logs in with this Mac's account and password; anyone who can reach this Mac's port 22 can try. Leave it off if you do not need it; you can turn it on in hyperMAC later.",
            "オンにすると、kRDPclient からこのMacのターミナルを直接開けます。SSH もこのMacのアカウントとパスワードでログインします。ネットワーク上でこのMacの22番ポートに届く人は誰でもログインを試せます。不要ならオフのままにしてください。あとからいつでも hyperMAC でオンにできます。",
        ),
    );
    let on = with(|u| u.ssh_choice);
    let sw = switch(on, |v| with(|u| u.ssh_choice = v));
    section(
        root,
        t("可选", "OPTIONAL", "オプション"),
        &[row(
            Some(("terminal.fill", NSColor::systemGrayColor())),
            t("打开远程登录", "Turn on Remote Login", "リモートログインをオンにする"),
            Some(t("会带你到「系统设置 → 通用 → 共享」，在那里打开", "Takes you to System Settings → General → Sharing to switch it on", "「システム設定 → 一般 → 共有」が開くので、そこでオンにしてください")),
            Some(&sw),
        )],
        None,
    );
    buttons_right(
        root,
        None,
        &[primary(t("完成", "Done", "完了"), || {
            if with(|u| u.ssh_choice) {
                gui::open(gui::SETTINGS_SHARING);
            }
            go(Page::Main);
        })],
    );
}

/// The top of the main page, the same on both tabs: name, service status, and an update's
/// progress while there is one.
fn main_header(root: &NSStackView) {
    let st = state();
    let _ = crate::ensure_cert(&st); // the fingerprint, before the service has made it
    let installed = crate::agent_plist().map(|p| p.exists()).unwrap_or(false);
    let pid = gui::service_pid();
    let paused = crate::settings::get(&st, "paused", false);
    let status = match (installed, pid) {
        (_, Some(_)) if paused => (
            t("已暂停远程：不接受新连接（在菜单栏图标里恢复）", "Remote paused: no new connections (resume from the menu bar icon)", "リモートは一時停止中：新しい接続を受け付けません（メニューバーのアイコンから再開）"),
            NSColor::systemOrangeColor(),
        ),
        (_, Some(_)) if !crate::settings::remote(&st) => {
            (t("远程连接已关闭：没有开放端口", "Remote access is off: no port is open", "リモート接続はオフです：開いているポートはありません"), NSColor::systemGrayColor())
        }
        // (the pointer of a client then stays where the Mac's is, and nothing it types arrives)
        (_, Some(_)) if !gui::ax_ok() && crate::settings::host_desktop(&st) => (
            t("服务运行中，但键盘鼠标不可用：缺「辅助功能」权限", "Service running, but no keyboard or mouse: the Accessibility permission is missing", "サービス実行中。ただしキーボードとマウスは使えません：「アクセシビリティ」の許可がありません"),
            NSColor::systemOrangeColor(),
        ),
        (_, Some(_)) => (t("服务运行中", "Service running", "サービス実行中"), NSColor::systemGreenColor()),
        (true, None) => (t("服务没在运行：检查授权，或稍等它重启", "Service not running: check the permissions, or wait for its restart", "サービスが実行されていません：アクセス許可を確認するか、再起動を少し待ってください"), NSColor::systemOrangeColor()),
        (false, None) => (t("没有开启自动运行", "Not set to run", "自動起動が設定されていません"), NSColor::systemGrayColor()),
    };
    let top = header(root, "hyperMAC", Some((status.0, status.1)));
    // Check for Updates is in the app menu; its progress and result show here, top right,
    // only while there is something to say (update.rs)
    let upd = with(|u| u.upd.clone());
    if matches!(upd, Upd::Idle) {
        with(|u| u.upd_label = None);
        same_width(&top, root, insets(root));
        return;
    }
    let status = upd_status(&upd);
    let restart = match &upd {
        Upd::Installed(_, app) => {
            let app = app.clone();
            Some(primary(t("立即重启", "Restart Now", "今すぐ再起動"), move || reload(app.clone())))
        }
        _ => None,
    };
    let about_row = row(
        Some(("arrow.triangle.2.circlepath", NSColor::systemBlueColor())),
        &format!("hyperMAC {}", gui::version()),
        Some(&status),
        restart.as_deref().map(|b| -> &NSView { b }),
    );
    let about_card = card(&[about_row.clone()]);
    about_card.setTranslatesAutoresizingMaskIntoConstraints(false);
    about_card.widthAnchor().constraintEqualToConstant(COLUMN).setActive(true);
    top.addArrangedSubview(&spacer());
    top.addArrangedSubview(&about_card);
    same_width(&top, root, insets(root));
    // the status line is the row's second label: kept to update it in place
    let sub = find_subtitle(&about_row);
    with(|u| u.upd_label = sub);
}

fn page_main(root: &NSStackView) {
    let st = state();
    let installed = crate::agent_plist().map(|p| p.exists()).unwrap_or(false);
    let pid = gui::service_pid();

    // two columns: what you look at (remote, connection, permissions) | what you set
    let left = vstack(&[], 12.0);
    let right = vstack(&[], 12.0);
    for c in [&left, &right] {
        c.setTranslatesAutoresizingMaskIntoConstraints(false);
        c.widthAnchor().constraintEqualToConstant(COLUMN).setActive(true);
    }

    // remote: who is connected, Disconnect, Pause — also in the menu bar icon's menu, which is
    // hidden while a client is connected (menubar.rs); this window is reached then from the
    // purple screen-recording indicator (clicking hyperMAC there opens it)
    let now = crate::menubar::status(&st);
    if pid.is_some() {
        let who = if now.connections > 0 {
            pick(
                format!("{} 个连接", now.connections),
                format!("{} {}", now.connections, if now.connections == 1 { "client connected" } else { "clients connected" }),
                format!("{} 件の接続", now.connections),
            )
        } else {
            t("没有连接", "Nobody connected", "接続なし").to_string()
        };
        let disconnect = button(t("断开", "Disconnect", "切断"), || {
            crate::menubar::disconnect(&state());
            render();
        });
        disconnect.setEnabled(now.connections > 0);
        let mut rows = vec![row(Some(("person.2.fill", NSColor::systemIndigoColor())), &who, None, Some(&disconnect))];
        if !gui::ax_ok() && crate::settings::host_desktop(&st) {
            rows.push(row(
                Some(("exclamationmark.triangle.fill", NSColor::systemOrangeColor())),
                t("键盘鼠标不可用", "No keyboard or mouse", "キーボードとマウスが使えません"),
                Some(t("缺「辅助功能」权限：对方只能看，不能操作", "The Accessibility permission is missing: a client can watch, not act", "「アクセシビリティ」の許可がありません：相手は見るだけで操作できません")),
                Some(&button(t("打开设置…", "Open Settings…", "設定を開く…"), || gui::open(gui::SETTINGS_AX))),
            ));
        }
        rows.push(
                row(
                    Some(("pause.circle.fill", NSColor::systemOrangeColor())),
                    t("暂停远程", "Pause remote", "リモートを一時停止"),
                    Some(t("不接受新连接；已连着的不断开", "No new connections; the ones up stay", "新しい接続を受け付けません。接続中のものは切断されません")),
                    Some(&switch(now.paused, |v| {
                        crate::menubar::set_paused(mtm(), &state(), v);
                        render();
                    })),
                ),
        );
        section(&left, t("远程", "REMOTE", "リモート"), &rows, None);
    }

    // connection
    let remote = crate::settings::remote(&st);
    let (rdp_port, web_port) = crate::settings::ports(&st);
    let addrs = gui::addresses();
    let addr_text = if addrs.is_empty() { "-".to_string() } else { addrs.join(", ") };
    let first_addr = addrs.first().cloned().unwrap_or_default();
    section(
        &left,
        t("连接", "CONNECTION", "接続"),
        &[
            row(
                Some(("network", NSColor::systemBlueColor())),
                &addr_text,
                Some(&if remote { format!("RDP {rdp_port} · kRDPclient {web_port}") } else { t("远程连接已关闭，没有开放端口", "Remote access is off: no port is open", "リモート接続はオフです。開いているポートはありません").to_string() }),
                Some(&button(t("拷贝", "Copy", "コピー"), move || copy(first_addr.clone()))),
            ),
            row(
                Some(("number", NSColor::systemGrayColor())),
                t("端口", "Ports", "ポート"),
                Some(t("443 被别的程序占用时可以换", "Change them when another program has 443", "443 をほかのプログラムが使っているときに変更できます")),
                Some(&button(t("更改…", "Change…", "変更…"), move || {
                    if let Some((r, w)) = gui::ports_dialog(mtm(), rdp_port, web_port) {
                        match crate::settings::set_ports(&state(), r, w) {
                            Ok(()) => gui::restart_service(),
                            Err(e) => gui::error(mtm(), t("没能保存", "Could not save", "保存できませんでした"), &format!("{e:#}")),
                        }
                    }
                    render();
                })),
            ),
            row(
                Some(("key.fill", NSColor::systemOrangeColor())),
                t("kRDPclient token", "kRDPclient token", "kRDPclient トークン"),
                Some(t("添加主机时直接填 Mac 密码也行", "Typing the Mac password in Add host works too", "ホスト追加時はMacのパスワードでも可")),
                Some(&as_view(&hstack(
                    &[
                        &as_view(&button(t("列表…", "List…", "一覧…"), || go(Page::Tokens))),
                        &as_view(&button(t("新建…", "New…", "新規…"), move || gui::token_dialog(mtm(), &state()))),
                    ],
                    8.0,
                ))),
            ),
        ],
        None,
    );

    // settings
    let feature = |key: &'static str| crate::settings::on(&st, key, "MACRDP_NONE");
    let set = |key: &'static str| {
        move |v: bool| {
            if let Err(e) = crate::settings::set(&state(), key, v) {
                gui::error(mtm(), t("没能保存", "Could not save", "保存できませんでした"), &format!("{e:#}"));
            }
            render();
        }
    };
    let ssh = gui::ssh_on();
    // (the extension's desktops: hyperMAC's virtual machines)
    let others = crate::ext::get().is_some_and(|e| e.tab().is_some());
    let mut rows = vec![
            row_help(
                Some(("antenna.radiowaves.left.and.right", NSColor::systemBlueColor())),
                t("允许远程连接", "Remote access", "リモート接続を許可"),
                if others { t("关掉后不开放任何端口，虚拟机只能在这台 Mac 上用", "Off: no port is open; the virtual machines are used on this Mac only", "オフにするとポートを一切開かず、仮想マシンはこのMac上でのみ使えます") } else { t("关掉后不开放任何端口", "Off: no port is open", "オフにするとポートを一切開きません") },
                Some(&switch(crate::settings::remote(&st), |v| {
                    match crate::settings::set(&state(), "remote", v) {
                        // the service reads it when it starts
                        Ok(()) => gui::restart_service(),
                        Err(e) => gui::error(mtm(), t("没能保存", "Could not save", "保存できませんでした"), &format!("{e:#}")),
                    }
                    render();
                })),
            ),
    ];
    if others {
        rows.push(
            row(
                Some(("desktopcomputer", NSColor::systemIndigoColor())),
                t("远程连接这台 Mac 的桌面", "Remote access to this Mac's desktop", "このMacのデスクトップへのリモート接続"),
                Some(t("关掉后只能连虚拟机，这台 Mac 自己连不上", "Off: only the virtual machines can be connected to, not this Mac", "オフにすると仮想マシンにだけ接続でき、このMac自体には接続できません")),
                Some(&switch(crate::settings::host_desktop(&st), set("host_desktop"))),
            ),
        );
    }
    rows.extend([
            row(
                Some(("power", NSColor::systemGreenColor())),
                t("登录时自动运行", "Run at login", "ログイン時に自動起動"),
                Some(t("关掉会停止服务，断开当前连接", "Off stops the service and its sessions", "オフにするとサービスが停止し、現在の接続が切断されます")),
                Some(&switch(installed, |v| {
                    if v {
                        if let Err(e) = crate::install(&state()) {
                            gui::error(mtm(), t("没能装上自启", "Could not install the login item", "ログイン項目をインストールできませんでした"), &format!("{e:#}"));
                        }
                    } else if gui::confirm_uninstall(mtm()) {
                        if let Err(e) = crate::uninstall() {
                            gui::error(mtm(), t("卸载失败", "Uninstall failed", "アンインストールできませんでした"), &format!("{e:#}"));
                        }
                    }
                    render();
                })),
            ),
            row(
                Some(("film.fill", NSColor::systemPurpleColor())),
                t("H.264 硬件视频", "H.264 hardware video", "H.264 ハードウェアビデオ"),
                Some(t("kRDPclient 用；关掉则走 RemoteFX", "For kRDPclient; off falls back to RemoteFX", "kRDPclient 用。オフにすると RemoteFX を使います")),
                Some(&switch(feature("video"), set("video"))),
            ),
            row(
                Some(("rectangle.arrowtriangle.2.inward", NSColor::systemIndigoColor())),
                t("显示器跟随客户端比例", "Display takes the client's shape", "ディスプレイをクライアントの比率に合わせる"),
                Some(t(
                    "没接显示器的 Mac：连接时按客户端要的分辨率建虚拟显示器（800×600 到 3840×2160）；下次连接起生效",
                    "A Mac without a monitor gets a virtual display of the resolution the client asks for at a login (800×600 to 3840×2160); from the next connection on",
                    "モニタのないMac：接続時にクライアントが指定した解像度（800×600〜3840×2160）の仮想ディスプレイを使います。次の接続から有効",
                )),
                Some(&switch(crate::settings::fit(&st), set("fit"))),
            ),
    ]);
    // (a MacBook only)
    if crate::lid::has_lid() {
        rows.push(
            row(
                Some(("laptopcomputer", NSColor::systemBrownColor())),
                t("盒盖不休眠", "Stay awake with the lid shut", "ふたを閉じてもスリープしない"),
                Some(t(
                    "盖上盖子照样能连，立即生效；会一直耗电，别这样放进包里",
                    "You can still connect with the lid shut. It keeps using the battery: not for a bag",
                    "ふたを閉じても接続できます（すぐに反映）。電力を使い続けるため、かばんに入れないでください",
                )),
                Some(&switch(crate::settings::lid_awake(&st), set("lid_awake"))),
            ),
        );
    }
    rows.extend([
            row(
                Some(("speaker.wave.2.fill", NSColor::systemPinkColor())),
                t("声音", "Sound", "サウンド"),
                Some(t("把这台 Mac 的声音传到客户端", "Plays this Mac's sound on the client", "このMacの音をクライアントで再生します")),
                Some(&switch(feature("sound"), set("sound"))),
            ),
            row(
                Some(("speaker.slash.fill", NSColor::systemOrangeColor())),
                t("远程时 Mac 静音", "Mute the Mac while remote", "リモート中はMacを消音"),
                Some(t(
                    "有连接时这台 Mac 不出声，立即生效；客户端响不响看客户端自己的声音开关",
                    "No sound from this Mac while connected, at once; the client's own sound switch decides there",
                    "接続中はこのMacから音を出しません（すぐに反映）。クライアント側で鳴るかはクライアントのサウンド設定次第です",
                )),
                Some(&switch(feature("mute_mac"), set("mute_mac"))),
            ),
            row(
                Some(("doc.on.clipboard.fill", NSColor::systemTealColor())),
                t("剪贴板", "Clipboard", "クリップボード"),
                Some(t("文字和图片双向复制粘贴", "Copy and paste text and pictures both ways", "テキストと画像を双方向にコピー＆ペースト")),
                Some(&switch(feature("clip"), set("clip"))),
            ),
            row(
                Some(("terminal.fill", NSColor::systemGrayColor())),
                t("远程登录（SSH）", "Remote Login (SSH)", "リモートログイン（SSH）"),
                Some(t("在 kRDPclient 里开这台 Mac 的终端", "A terminal on this Mac from kRDPclient", "kRDPclient からこのMacのターミナルを開く")),
                Some(&switch(ssh, move |_| {
                    if ssh {
                        gui::open(gui::SETTINGS_SHARING);
                    } else {
                        gui::ssh_dialog(mtm(), false);
                    }
                    render();
                })),
            ),
    ]);
    section(
        &right,
        t("设置", "SETTINGS", "設定"),
        &rows,
        Some(t(
            "视频、声音、剪贴板从下一次连接起生效。",
            "Video, sound and clipboard apply from the next connection on.",
            "ビデオ、サウンド、クリップボードは次の接続から反映されます。",
        )),
    );

    // permissions
    let host = crate::settings::host_desktop(&st);
    section(
        &left,
        t("权限", "PERMISSIONS", "アクセス許可"),
        &permission_rows(),
        (!host).then_some(t("只连虚拟机时只用得到「本地网络」。", "While only the virtual machines are served, Local Network is the only one in use.", "仮想マシンだけに接続する場合、使うのは「ローカルネットワーク」だけです。")),
    );

    // account
    let creds = crate::account::read(&st).unwrap_or_default();
    let (sub, warn) = if !creds.is_system() {
        (t("单独设的 hyperMAC 密码（hypermac passwd）", "A separate hyperMAC password (hypermac passwd)", "別に設定した hyperMAC パスワード（hypermac passwd）"), false)
    } else if creds.hash_current() {
        (t("密码 = 这台 Mac 的登录密码", "Password: this Mac's login password", "パスワード＝このMacのログインパスワード"), false)
    } else {
        (
            t(
                "Mac 密码改过了：kRDPclient 照常；mstsc 要先用新密码登录一次 kRDPclient，或在这里重新输入",
                "The Mac password changed: kRDPclient works; mstsc needs one kRDPclient login with the new one, or type it here",
                "Macのパスワードが変わりました：mstsc は新パスワードで kRDPclient に一度ログインか再入力",
            ),
            true,
        )
    };
    section(
        &right,
        t("账号", "ACCOUNT", "アカウント"),
        &[row(
            Some(if warn {
                ("exclamationmark.triangle.fill", NSColor::systemOrangeColor())
            } else {
                ("person.fill", NSColor::systemBlueColor())
            }),
            &creds.user,
            Some(sub),
            Some(&button(t("重新输入密码…", "Type password again…", "パスワードを再入力…"), || {
                let _ = gui::password_dialog(mtm(), &state());
                render();
            })),
        )],
        None,
    );


    // the shorter column's spare height goes to an empty view at its end, not into its cards
    for c in [&left, &right] {
        let fill = NSView::new(mtm());
        fill.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
        fill.setContentCompressionResistancePriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
        c.addArrangedSubview(&fill);
    }
    let columns = hstack(&[&left, &right], 20.0);
    columns.setAlignment(NSLayoutAttribute::Top);
    root.addArrangedSubview(&columns);

    let _ = gui::lang();
}

// ---- Check for Updates ----------------------------------------------------------------------

fn upd_status(upd: &Upd) -> String {
    match upd {
        Upd::Idle => match crate::update::running_tag() {
            Some(_) => t("从 GitHub 上的 hyperMAC 检查新版本", "Checks hyperMAC on GitHub for a newer version", "GitHub で hyperMAC の新しいバージョンを確認します").into(),
            None => t("开发版（没有发布标签）", "Development build (no release tag)", "開発版（リリースタグなし）").into(),
        },
        Upd::Checking => t("正在检查…", "Checking…", "確認中…").into(),
        Upd::UpToDate => t("✓ 已是最新版本", "✓ Up to date", "✓ 最新バージョンです").into(),
        Upd::Installed(tag, _) => format!(
            "{} {}",
            short_tag(tag),
            t("已装好，重启后生效（正在连着的会话会断开几秒）", "is installed; it takes over after a restart (a session drops for a few seconds)", "をインストールしました。再起動後に反映されます（接続中のセッションは数秒切断されます）")
        ),
        Upd::Downloading(p, total) => {
            let got = p.received.load(Ordering::Relaxed);
            if *total > 0 && got < *total {
                format!("{} {}%", t("正在下载新版本…", "Downloading the new version…", "新しいバージョンをダウンロード中…"), got * 100 / total)
            } else {
                t("正在检查并安装…", "Checking and installing…", "確認してインストール中…").into()
            }
        }
    }
}

/// The subtitle label of a row built by `row` (its texts stack's second view).
fn find_subtitle(row_view: &NSView) -> Option<Retained<NSTextField>> {
    let subviews = row_view.subviews();
    for v in subviews.iter() {
        if let Some(stack) = v.downcast_ref::<NSStackView>() {
            let inner = stack.arrangedSubviews();
            if inner.count() >= 2 {
                if let Ok(l) = inner.objectAtIndex(1).downcast::<NSTextField>() {
                    return Some(l);
                }
            }
        }
    }
    None
}

fn set_upd(upd: Upd) {
    with(|u| u.upd = upd);
    render();
}

fn check_for_updates() {
    set_upd(Upd::Checking);
    std::thread::spawn(|| {
        let result = crate::update::check().map_err(|e| format!("{e:#}"));
        dispatch2::DispatchQueue::main().exec_async(move || on_checked(result));
    });
}

/// How many commits the update dialog lists.
const MAX_LISTED: usize = 30;

fn on_checked(result: Result<Option<crate::update::Release>, String>) {
    let release = match result {
        Ok(Some(r)) => r,
        Ok(None) => return set_upd(Upd::UpToDate),
        Err(e) => {
            set_upd(Upd::Idle);
            return gui::error(mtm(), t("没能检查更新", "Cannot check for updates", "アップデートを確認できません"), &e);
        }
    };
    // the release's notes and the commits since this build, in a box that scrolls (a long list
    // made the dialog taller than the screen, user 2026-11-11); Markdown's marks taken out
    let mut long = String::new();
    if !release.notes.is_empty() {
        long.push_str(release.notes.replace("**", "").replace('`', "").trim());
        long.push_str("\n\n");
    }
    if !release.changes.is_empty() {
        long.push_str(if release.partial { t("最近的改动：\n", "Latest changes:\n", "最近の変更：\n") } else { t("这次的改动：\n", "What changed:\n", "今回の変更：\n") });
        for c in release.changes.iter().take(MAX_LISTED) {
            long.push_str(&format!("• {c}\n"));
        }
        if release.changes.len() > MAX_LISTED {
            long.push_str("…\n");
        }
    }
    let text = t(
        "更新会下载新版本、核对签名，替换「应用程序」里的 hyperMAC；装好后再问你要不要立即重启（重启时正在连着的会话会断开几秒）。授权不用重新给。",
        "Updating downloads the new version, checks its signature and replaces hyperMAC in Applications; then it asks whether to restart now (a session in progress drops for a few seconds then). The permissions stay.",
        "アップデートでは新しいバージョンをダウンロードして署名を確認し、「アプリケーション」の hyperMAC を置き換えます。そのあと今すぐ再起動するか確認します（再起動時、接続中のセッションは数秒切断されます）。アクセス許可はそのまま引き継がれます。",
    );
    let title = format!("{} {}", t("有新版本：", "New version:", "新しいバージョン："), short_tag(&release.tag));
    if gui::ask_long(mtm(), &title, text, long.trim_end(), &[t("以后再说", "Later", "あとで"), t("更新", "Update", "アップデート")]) != 1 {
        return set_upd(Upd::Idle);
    }
    start_install(release);
}

/// "hypermac-0.1-8dd0ff0-20261109T064810Z-macos-arm64" -> "0.1 (8dd0ff0, 2026-11-09)"
fn short_tag(tag: &str) -> String {
    let p: Vec<&str> = tag.split('-').collect();
    match p.as_slice() {
        [_, mm, commit, time, ..] if time.len() >= 8 => format!("{mm} ({commit}, {}-{}-{})", &time[..4], &time[4..6], &time[6..8]),
        _ => tag.to_string(),
    }
}

fn start_install(release: crate::update::Release) {
    let Some(app) = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok()).and_then(|e| crate::app_bundle(&e)) else {
        return gui::error(mtm(), t("没能更新", "Cannot update", "アップデートできません"), t("找不到 hyperMAC.app", "hyperMAC.app not found", "hyperMAC.app が見つかりません"));
    };
    let progress = Arc::new(crate::update::Progress::default());
    set_upd(Upd::Downloading(progress.clone(), release.size));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // the status line, twice a second while it runs
    {
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(500));
                dispatch2::DispatchQueue::main().exec_async(|| {
                    if let Some((l, upd)) = UI.with(|u| u.borrow().as_ref().and_then(|u| u.upd_label.clone().map(|l| (l, u.upd.clone())))) {
                        l.setStringValue(&ns(&upd_status(&upd)));
                    }
                });
            }
        });
    }
    let tag = release.tag.clone();
    std::thread::spawn(move || {
        let result = crate::update::install(&release, &app, progress).map_err(|e| format!("{e:#}"));
        done.store(true, Ordering::Relaxed);
        dispatch2::DispatchQueue::main().exec_async(move || on_installed(result, app, tag));
    });
}

fn on_installed(result: Result<(), String>, app: PathBuf, tag: String) {
    if let Err(e) = result {
        set_upd(Upd::Idle);
        return gui::error(mtm(), t("更新没有完成", "The update did not complete", "アップデートが完了しませんでした"), &e);
    }
    // ask before the restart: whoever is connected through hyperMAC drops for a few seconds
    let title = format!("{} {}", short_tag(&tag), t("已经装好", "is installed", "をインストールしました"));
    let text = t(
        "现在重启 hyperMAC 就换成新版本：后台服务重启，正在通过 hyperMAC 连着的会话会断开几秒，之后重新连上即可；这个窗口也会重新打开。\n\n选「稍后」的话，新版本在下次重启服务（或下次打开 hyperMAC）时生效。",
        "Restart hyperMAC now to switch to the new version: the background service restarts, a session connected through hyperMAC drops for a few seconds (reconnect then), and this window reopens.\n\nWith \"Later\" the new version takes over at the next service restart (or the next time you open hyperMAC).",
        "今 hyperMAC を再起動すると新しいバージョンに切り替わります：バックグラウンドのサービスが再起動し、hyperMAC 経由で接続中のセッションは数秒切断されます（そのあと接続し直してください）。このウインドウも開き直します。\n\n「あとで」を選ぶと、次にサービスを再起動したとき（または次に hyperMAC を開いたとき）に新しいバージョンになります。",
    );
    // the status line says so while the question is up (it showed the download's last percentage)
    set_upd(Upd::Installed(tag, app.clone()));
    if gui::ask(mtm(), &title, text, &[t("稍后", "Later", "あとで"), t("立即重启", "Restart Now", "今すぐ再起動")]) != 1 {
        return;
    }
    reload(app);
}

/// The service runs the app's executable: restart it on the new one, then reopen the window —
/// in the menu bar process when this is it (restarted by launchd on the new executable).
fn reload(app: PathBuf) {
    if crate::agent_plist().map(|p| p.exists()).unwrap_or(false) {
        gui::restart_service();
    }
    if crate::menubar::is_menu_process() {
        crate::menubar::restart(&state(), true);
        NSApplication::sharedApplication(mtm()).terminate(None);
        return;
    }
    let _ = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("sleep 1; /usr/bin/open -n '{}'", app.display()))
        .spawn();
    NSApplication::sharedApplication(mtm()).terminate(None);
}
