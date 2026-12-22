//! Double-clicking hyperMAC.app (main.rs routes here when the executable sits in an .app and has
//! no arguments): the window (ui.rs) — first-time setup, then the settings page. This file has
//! what the window uses: the checks (grants, service, SSH, addresses), the small modal dialogs
//! (password again, token, SSH, uninstall), and `upgrade`: a newer app dragged over the old one
//! replaces the running service on the next double-click.
//!
//! The service itself (launchd, with --state) never comes here and shows nothing.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSPasteboard, NSPasteboardTypeString,
    NSSecureTextField, NSTextField, NSView,
};
use objc2_foundation::{NSDictionary, NSLocale, NSNumber, NSPoint, NSRect, NSSize, NSString};

use crate::{AGENT_LABEL, agent_plist, app_bundle, app_in_applications};

pub const KRDPCLIENT_URL: &str = "https://github.com/keelos-dev/kRDPclient-releases";

pub const SETTINGS_SCREEN: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
pub const SETTINGS_AX: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
pub const SETTINGS_LAN: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork";
pub const SETTINGS_AUDIO: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture";
pub const SETTINGS_SHARING: &str = "x-apple.systempreferences:com.apple.Sharing-Settings.extension";

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> u8;
    fn CGRequestScreenCaptureAccess() -> u8;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: *const AnyObject) -> u8;
}

/// The window's language: the first of the person's preferred languages that hyperMAC has
/// (Chinese, English, Japanese), English when none is. MACRDP_UI_LANG=zh|en|ja overrides it,
/// for looking at the window in another language. vm/src/main.rs `lang` is the same rule.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Zh,
    En,
    Ja,
}

pub fn lang_of(code: &str) -> Option<Lang> {
    let c = code.to_ascii_lowercase();
    if c.starts_with("zh") {
        Some(Lang::Zh)
    } else if c.starts_with("ja") {
        Some(Lang::Ja)
    } else if c.starts_with("en") {
        Some(Lang::En)
    } else {
        None
    }
}

pub fn lang() -> Lang {
    static LANG: OnceLock<Lang> = OnceLock::new();
    *LANG.get_or_init(|| {
        if let Some(l) = std::env::var("MACRDP_UI_LANG").ok().as_deref().and_then(lang_of) {
            return l;
        }
        first_known(NSLocale::preferredLanguages().iter().map(|l| l.to_string()))
    })
}

fn first_known(preferred: impl IntoIterator<Item = String>) -> Lang {
    preferred.into_iter().find_map(|l| lang_of(&l)).unwrap_or(Lang::En)
}

/// One text in the window's language.
pub fn t(zh_text: &'static str, en: &'static str, ja: &'static str) -> &'static str {
    pick(zh_text, en, ja)
}

/// `t` for texts that are made (format!): all three are made, the one in the window's language kept.
pub fn pick<T>(zh_text: T, en: T, ja: T) -> T {
    match lang() {
        Lang::Zh => zh_text,
        Lang::En => en,
        Lang::Ja => ja,
    }
}

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// A modal alert; returns the index of the button pressed (0 = the first = the default one).
fn alert(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    buttons: &[&str],
    accessory: Option<&NSView>,
    warning: bool,
) -> usize {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    if warning {
        a.setAlertStyle(NSAlertStyle::Warning);
    }
    for b in buttons {
        a.addButtonWithTitle(&ns(b));
    }
    if let Some(v) = accessory {
        a.setAccessoryView(Some(v));
    }
    #[allow(deprecated)] // activate() is macOS 14+
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    let r = a.runModal();
    // NSAlertFirstButtonReturn = 1000, the second 1001, ...
    (r - 1000).clamp(0, buttons.len().saturating_sub(1) as isize) as usize
}

pub fn open(url: &str) {
    let _ = std::process::Command::new("open").arg(url).status();
}

pub fn run(state: &Path) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().context("not on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    set_app_icon(&app);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let exe = std::env::current_exe()?.canonicalize()?;
    let bundle = app_bundle(&exe).context("not in an app")?;
    // MACRDP_UI_PREVIEW=welcome|permissions|ssh|main: that page directly, wherever the app is
    // (for looking at the window; run it with a scratch HOME so it touches nothing real)
    let preview = std::env::var("MACRDP_UI_PREVIEW").ok().and_then(|p| match p.as_str() {
        "welcome" => Some(crate::ui::Page::Welcome),
        "permissions" => Some(crate::ui::Page::Permissions),
        "ssh" => Some(crate::ui::Page::Ssh),
        "main" => Some(crate::ui::Page::Main),
        _ => None,
    });
    if let Some(p) = preview {
        crate::ui::run(mtm, state.to_path_buf(), p);
        return Ok(());
    }
    // Set up already: the window belongs to the menu bar process (menubar.rs). A double-click
    // only lands here when that process is not running (else it gets the reopen).
    let set_up = agent_plist().is_ok_and(|p| p.exists())
        && app_in_applications(&bundle)
        && crate::account::read(state).is_ok_and(|c| c.is_system());
    if set_up {
        match crate::menubar::hand_over(state, &exe) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!("menu bar: {e:#}; the window opens here"),
        }
    }
    crate::ui::run(mtm, state.to_path_buf(), page_for(mtm, state));
    Ok(())
}

/// The page the window opens on: not in /Applications, the first-time setup, or the main page
/// (after `upgrade`). A development build (no app) goes to the main page.
pub fn page_for(mtm: MainThreadMarker, state: &Path) -> crate::ui::Page {
    let exe = std::env::current_exe().and_then(|e| e.canonicalize()).unwrap_or_default();
    match app_bundle(&exe) {
        Some(b) if !app_in_applications(&b) => crate::ui::Page::NotInApplications,
        _ if !crate::account::read(state).is_ok_and(|c| c.is_system()) => {
            // not set up, or an early build's separate password (no users then): the Mac account
            crate::ui::Page::Welcome
        }
        Some(_) => {
            upgrade(mtm, state, &exe);
            crate::ui::Page::Main
        }
        None => crate::ui::Page::Main,
    }
}

/// The Mac user's own login password, checked by the system, into credentials.json as the
/// account (account.rs). Asked once: mstsc's NLA needs the password's NT hash, which macOS
/// does not keep. false = cancelled.
pub fn password_dialog(mtm: MainThreadMarker, state: &Path) -> anyhow::Result<bool> {
    let first = false;
    let user = crate::account::mac_user();
    let field = NSSecureTextField::initWithFrame(
        NSSecureTextField::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 24.0)),
    );
    field.setPlaceholderString(Some(&ns(t("这台 Mac 的登录密码", "This Mac's login password", "このMacのログインパスワード"))));
    let mut note = String::new();
    loop {
        let text = if lang() == Lang::Ja {
            format!(
                "hyperMAC へのリモート接続には、このMac自身のアカウントを使います：\n\nユーザ名：{user}\nパスワード：このMacにログインするときのパスワード\n\n\
                 ログインパスワードを一度入力してください。システムが確認します。hyperMAC はパスワード自体を保存せず、mstsc のログインに必要なハッシュだけを\
                 （あなただけが読めるファイルに）保存します。Macのパスワードを変更したら、新しいパスワードで kRDPclient から一度ログインすれば（または hyperMAC を開いてもう一度入力すれば）、mstsc も追従します。{note}"
            )
        } else if lang() == Lang::Zh {
            format!(
                "远程连 hyperMAC 用的就是这台 Mac 的账号：\n\n用户名：{user}\n密码：你登录这台 Mac 的密码\n\n\
                 请输入一次登录密码，由系统核对。hyperMAC 不保存密码本身；只存 mstsc 登录要用的一个哈希\
                 （在只有你能读的文件里）。以后改了 Mac 密码，用新密码从 kRDPclient 登录一次（或者再打开 hyperMAC 输一次），mstsc 也就跟上了。{note}"
            )
        } else {
            format!(
                "Connecting to hyperMAC uses this Mac's own account:\n\nUser name: {user}\nPassword: the one you log in to this Mac with\n\n\
                 Type the login password once; the system checks it. hyperMAC does not keep the password itself, only a hash \
                 that mstsc's login needs (in a file only you can read). After you change the Mac's password, log in once \
                 with the new one from kRDPclient (or open hyperMAC and type it here) and mstsc follows.{note}"
            )
        };
        let title = if first { t("hyperMAC：用这台 Mac 的账号", "hyperMAC: use this Mac's account", "hyperMAC：このMacのアカウントを使用") } else { t("重新输入 Mac 登录密码", "Type the Mac's login password again", "Macのログインパスワードをもう一度入力") };
        let r = alert(mtm, title, &text, &[t("继续", "Continue", "続ける"), t("取消", "Cancel", "キャンセル")], Some(&field), false);
        if r == 1 {
            return Ok(false);
        }
        let pw = field.stringValue().to_string();
        note = if pw.is_empty() {
            t(
                "\n\n⚠️ 请输入密码。如果这台 Mac 没设登录密码，先在「系统设置 → 用户与群组」里设一个：远程登录不能没有密码。",
                "\n\n⚠️ Type the password. If this Mac has no login password, set one in System Settings → Users & Groups first: remote login needs one.",
                "\n\n⚠️ パスワードを入力してください。このMacにログインパスワードがない場合は、先に「システム設定 → ユーザとグループ」で設定してください：リモートログインにはパスワードが必要です。",
            )
            .into()
        } else if crate::account::set_system(state, &user, &pw).is_ok() {
            return Ok(true);
        } else {
            t("\n\n⚠️ 密码不对，请再试一次。", "\n\n⚠️ That is not the password, try again.", "\n\n⚠️ パスワードが違います。もう一度お試しください。").into()
        };
        field.setStringValue(&ns(""));
    }
}

/// The service's grants as it last wrote them (status.json), for the menu bar's copy of the
/// binary: its own would be asked about the wrong executable. None: not that copy.
fn service_grants() -> Option<(bool, bool)> {
    if !crate::is_menu_copy() {
        return None;
    }
    let v = std::fs::read(crate::menubar::state().join("status.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let get = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(|b| b.as_bool()).unwrap_or(false);
    Some((get("screen"), get("ax")))
}

pub fn screen_ok() -> bool {
    service_grants().map_or_else(|| unsafe { CGPreflightScreenCaptureAccess() != 0 }, |g| g.0)
}

pub fn ax_ok() -> bool {
    service_grants().map_or_else(|| unsafe { AXIsProcessTrusted() != 0 }, |g| g.1)
}

/// The three permissions macOS asks about by itself, at the first use: Local Network (the answer
/// to kRDPclient's Discover), System Audio Recording (the tap, tap.rs) and the direct capture
/// of the screen (the first stream, capture.rs), the last two in front of the first client.
/// The window lists them and has the system ask during setup (user 2026-12-22: "都是等添加的
/// 时候才弹出来。最好提前让用户设置"). Not in the menu bar's copy of a development install:
/// the answers would be about that copy, and a service outside an app is not asked at all.
pub fn extra_grants() -> bool {
    !crate::is_menu_copy()
}

/// Looking at the window (MACRDP_UI_PREVIEW): nothing is asked of the system.
fn preview() -> bool {
    std::env::var_os("MACRDP_UI_PREVIEW").is_some()
}

/// Local Network, by trying (l2 `lan_probe`): every few seconds while it is refused (nothing
/// leaves the Mac then), twice a minute once it is allowed.
pub fn lan_ok() -> bool {
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    if preview() {
        return false;
    }
    let mut last = LAST.lock().unwrap();
    match *last {
        Some((at, ok)) if at.elapsed() < Duration::from_secs(if ok { 30 } else { 3 }) => ok,
        _ => {
            let ok = crate::l2::lan_probe().unwrap_or(true);
            *last = Some((Instant::now(), ok));
            ok
        }
    }
}

type TccPreflight = unsafe extern "C" fn(*const AnyObject, *const AnyObject) -> i32;
type TccRequest = unsafe extern "C" fn(*const AnyObject, *const AnyObject, &block2::DynBlock<dyn Fn(Bool)>);

/// TCC's own two calls (as Apple's sample for audio taps and AudioCap use them): the public
/// API has no way to read or ask for System Audio Recording. None: not in this macOS.
fn tcc() -> Option<(TccPreflight, TccRequest)> {
    static FNS: OnceLock<Option<(usize, usize)>> = OnceLock::new();
    let (p, r) = (*FNS.get_or_init(|| unsafe {
        let lib = libc::dlopen(c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC".as_ptr(), libc::RTLD_NOW);
        if lib.is_null() {
            return None;
        }
        let p = libc::dlsym(lib, c"TCCAccessPreflight".as_ptr());
        let r = libc::dlsym(lib, c"TCCAccessRequest".as_ptr());
        (!p.is_null() && !r.is_null()).then_some((p as usize, r as usize))
    }))?;
    Some(unsafe { (std::mem::transmute::<usize, TccPreflight>(p), std::mem::transmute::<usize, TccRequest>(r)) })
}

const TCC_AUDIO: &str = "kTCCServiceAudioCapture";

/// System Audio Recording: Some(allowed), or None where it cannot be told or does not apply
/// (no taps before macOS 14.2: the sound is ScreenCaptureKit's then, under Screen Recording).
pub fn audio_ok() -> Option<bool> {
    if !crate::tap::available() {
        return None;
    }
    if preview() {
        return Some(false);
    }
    let (preflight, _) = tcc()?;
    // 0 allowed, 1 refused, 2 not asked yet
    Some(unsafe { preflight(Retained::as_ptr(&ns(TCC_AUDIO)).cast(), std::ptr::null()) } == 0)
}

/// Have macOS ask about System Audio Recording (it does once; refused, only System Settings
/// changes it: false then).
pub fn request_audio() -> bool {
    let Some((preflight, request)) = tcc() else { return false };
    let service = ns(TCC_AUDIO);
    if unsafe { preflight(Retained::as_ptr(&service).cast(), std::ptr::null()) } == 1 {
        return false;
    }
    let done = block2::RcBlock::new(|_allowed: Bool| {});
    unsafe { request(Retained::as_ptr(&service).cast(), std::ptr::null(), &done) };
    true
}

/// The direct capture of the screen: a stream has started here before (capture.rs `ALLOWED`).
pub fn capture_ok(state: &Path) -> bool {
    !preview() && crate::settings::get(state, crate::capture::ALLOWED, false)
}

/// Have macOS ask about it, by starting a stream for a moment (off the main thread: the call
/// waits for the answer). Nothing without Screen Recording, which comes first. false: one
/// asked before in this process ended without a stream (refused: System Settings then).
pub fn request_capture(state: &Path) -> bool {
    static BUSY: AtomicBool = AtomicBool::new(false);
    static FAILED: AtomicBool = AtomicBool::new(false);
    if preview() || !screen_ok() || BUSY.swap(true, Ordering::Relaxed) {
        return true;
    }
    let again = !FAILED.load(Ordering::Relaxed);
    let state = state.to_path_buf();
    std::thread::spawn(move || {
        let r = crate::capture::ask(&state);
        if let Err(e) = &r {
            tracing::warn!("the screen capture asked from the window: {e:#}");
        }
        FAILED.store(r.is_err(), Ordering::Relaxed);
        BUSY.store(false, Ordering::Relaxed);
    });
    again
}

/// Ask the system for both grants once (first run): Screen Recording shows its own prompt;
/// Accessibility adds hyperMAC to its list (switched off) with the system's hint. Not from the
/// menu bar's copy: that would ask for the copy, not the service.
pub fn request_permissions(state: &Path) {
    if crate::is_menu_copy() || preview() {
        return;
    }
    // the three the system asks about by itself, now and not in front of the first client
    // (each is one "Allow"; the capture's only once Screen Recording is there)
    lan_ok();
    if audio_ok() == Some(false) {
        request_audio();
    }
    if screen_ok() && !capture_ok(state) {
        request_capture(state);
    }
    if !screen_ok() {
        unsafe { CGRequestScreenCaptureAccess() };
    }
    if !ax_ok() {
        let key = ns("AXTrustedCheckOptionPrompt"); // kAXTrustedCheckOptionPrompt
        let yes = NSNumber::new_bool(true);
        let opts = NSDictionary::from_slices(&[&*key], &[&*yes]);
        unsafe { AXIsProcessTrustedWithOptions(Retained::as_ptr(&opts).cast()) };
    }
}

/// A modal question; the index of the button pressed.
pub fn ask(mtm: MainThreadMarker, title: &str, text: &str, buttons: &[&str]) -> usize {
    alert(mtm, title, text, buttons, None, false)
}

pub fn confirm_uninstall(mtm: MainThreadMarker) -> bool {
    alert(
        mtm,
        t("停止 hyperMAC 并取消自动运行？", "Stop hyperMAC and no longer run it at login?", "hyperMACを停止して、ログイン時の自動起動をやめますか？"),
        t(
            "服务会停下，登录时也不再启动；正在连着的会话会断开。设置（账号哈希、证书、token）留在 ~/Library/Application Support/hyperMAC，要彻底删就删掉那个文件夹和 hyperMAC.app。\n\n远程登录（SSH）是系统设置，不会被关掉。",
            "The service stops and no longer starts at login; a session in progress is disconnected. The settings (account hash, certificate, tokens) stay in ~/Library/Application Support/hyperMAC: delete that folder and hyperMAC.app to remove everything.\n\nRemote Login (SSH) is a system setting and stays as it is.",
            "サービスが停止し、ログイン時にも起動しなくなります。接続中のセッションは切断されます。設定（アカウントのハッシュ、証明書、トークン）は ~/Library/Application Support/hyperMAC に残ります。すべて削除するには、そのフォルダと hyperMAC.app を削除してください。\n\nリモートログイン（SSH）はシステムの設定なので、そのままです。",
        ),
        &[t("取消", "Cancel", "キャンセル"), t("停止", "Stop", "停止")],
        None,
        true,
    ) == 1
}

/// Remote Login (the system's sshd) answering on this Mac's port 22.
pub fn ssh_on() -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], 22).into(), std::time::Duration::from_millis(500)).is_ok()
}

/// Ask whether to turn on Remote Login; the default answer is no. Yes takes the user to
/// System Settings → General → Sharing, where the system itself asks for an administrator
/// (hyperMAC never sees that password and changes no sshd setting).
pub fn ssh_dialog(mtm: MainThreadMarker, first: bool) {
    let r = alert(
        mtm,
        t("是否打开远程登录（SSH）？", "Turn on Remote Login (SSH)?", "リモートログイン（SSH）をオンにしますか？"),
        t(
            "打开后，可以在 kRDPclient 里直接开这台 Mac 的终端（树里这台 Mac 下面的「SSH」）。\n\n\
             • SSH 用的是这台 Mac 的系统账号和密码（或密钥），不是刚才设的 hyperMAC 密码。\n\
             • 打开后，局域网里能连到这台 Mac 22 端口的人都可以尝试登录。\n\n\
             选「打开」会带你到「系统设置 → 通用 → 共享」，在那里打开「远程登录」（系统会要管理员密码）。不需要的话选「不打开」，以后还能在 hyperMAC 里再开。",
            "With it on, kRDPclient can open a terminal on this Mac (the \"SSH\" node under this Mac in its tree).\n\n\
             • SSH logs in with this Mac's own account and password (or a key), not the hyperMAC password you just set.\n\
             • Anyone who can reach this Mac's port 22 on the network can then try to log in.\n\n\
             \"Turn On\" takes you to System Settings → General → Sharing; switch on Remote Login there (the system asks for an administrator). If you do not need it, choose \"Not Now\"; hyperMAC can turn it on later.",
            "オンにすると、kRDPclient からこのMacのターミナルを直接開けます（ツリーでこのMacの下にある「SSH」）。\n\n\
             • SSH はこのMac自身のアカウントとパスワード（または鍵）でログインします。さきほど設定した hyperMAC のパスワードではありません。\n\
             • オンにすると、ネットワーク上でこのMacの22番ポートに届く人は誰でもログインを試せます。\n\n\
             「オンにする」を選ぶと「システム設定 → 一般 → 共有」が開くので、そこで「リモートログイン」をオンにしてください（管理者のパスワードを求められます）。不要なら「今はしない」を選んでください。あとから hyperMAC でオンにできます。",
        ),
        &[if first { t("不打开", "Not Now", "今はしない") } else { t("取消", "Cancel", "キャンセル") }, t("打开…", "Turn On…", "オンにする…")],
        None,
        false,
    );
    if r != 1 {
        return;
    }
    open(SETTINGS_SHARING);
    alert(
        mtm,
        t("在「共享」里打开「远程登录」", "Switch on Remote Login in Sharing", "「共有」で「リモートログイン」をオンにしてください"),
        t(
            "在刚打开的「系统设置 → 通用 → 共享」里打开「远程登录」，弄好后点「好」。",
            "In System Settings → General → Sharing, which just opened, switch on Remote Login, then click OK.",
            "開いた「システム設定 → 一般 → 共有」で「リモートログイン」をオンにしてから、「OK」をクリックしてください。",
        ),
        &[t("好", "OK", "OK")],
        None,
        false,
    );
}

/// "Send Logs…": says what goes where, takes a line about what happened, sends (report.rs) and
/// shows the upload's number, which the user passes on to whoever asked for the logs.
pub fn send_logs(mtm: MainThreadMarker, state: &Path) {
    let names: Vec<String> = crate::report::files(state).into_iter().map(|(n, _)| n).collect();
    if names.is_empty() {
        return error(mtm, t("没有日志", "There are no logs", "ログがありません"), "");
    }
    let list = names.join("\n");
    let host = crate::report::HOST;
    let text = pick(
        format!("下面这些文件的末尾部分会压缩后发到 {host}，只有 hyperMAC 的维护者能看到，不会对外公开：\n\n{list}\n\n日志里有这台 Mac 的用户名、电脑名、局域网地址和连接记录；没有密码。\n\n出了什么问题（可以不填）："),
        format!("The ends of these files are compressed and sent to {host}. Only hyperMAC's maintainers can read them; they are never published:\n\n{list}\n\nThe logs have this Mac's user name, computer name, local addresses and the record of connections in them; no passwords.\n\nWhat went wrong (may be left empty):"),
        format!("次のファイルの末尾部分を圧縮して {host} に送信します。hyperMAC のメンテナだけが読むことができ、公開されることはありません：\n\n{list}\n\nログには、このMacのユーザ名、コンピュータ名、ローカルアドレス、接続の記録が含まれます。パスワードは含まれません。\n\n何が起きたか（空欄でもかまいません）："),
    );
    let field = NSTextField::new(mtm);
    field.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(320.0, 24.0)));
    if alert(mtm, t("发送日志", "Send Logs", "ログを送信"), &text, &[t("发送", "Send", "送信"), t("取消", "Cancel", "キャンセル")], Some(&field), false) != 0 {
        return;
    }
    let note = field.stringValue().to_string();
    let state = state.to_path_buf();
    std::thread::spawn(move || {
        let result = crate::report::send(&state, &note).map_err(|e| format!("{e:#}"));
        dispatch2::DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else { return };
            match result {
                Ok(id) => {
                    let text = pick(
                        format!("编号：{id}\n\n把这个编号告诉向你要日志的人。"),
                        format!("Number: {id}\n\nPass this number on to whoever asked for the logs."),
                        format!("番号：{id}\n\nログを求めた人にこの番号を伝えてください。"),
                    );
                    alert(mtm, t("日志已发送", "The logs were sent", "ログを送信しました"), &text, &[t("好", "OK", "OK")], None, false);
                }
                Err(e) => error(mtm, t("日志没能发出去", "The logs could not be sent", "ログを送信できませんでした"), &e),
            }
        });
    });
}

pub fn error(mtm: MainThreadMarker, title: &str, text: &str) {
    alert(mtm, title, text, &[t("好", "OK", "OK")], None, true);
}

/// What the service wrote at its start (main.rs `serve`): its pid and the executable's
/// modification time, so a newer app (dragged over the old one) is noticed.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Running {
    pub pid: u32,
    pub exe_mtime: u64,
    pub version: String,
}

pub fn exe_mtime(exe: &Path) -> u64 {
    std::fs::metadata(exe)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// The LaunchAgent's pid while it runs.
pub fn service_pid() -> Option<u32> {
    let o = std::process::Command::new("launchctl")
        .args(["print", &format!("gui/{}/{AGENT_LABEL}", uid())])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&o.stdout);
    s.lines().find_map(|l| l.trim().strip_prefix("pid = ")).and_then(|p| p.trim().parse().ok())
}

pub fn restart_service() {
    let _ = std::process::Command::new("launchctl")
        .args(["kickstart", "-k", &format!("gui/{}/{AGENT_LABEL}", uid())])
        .status();
}

/// After an upgrade: point the LaunchAgent at this app if it points elsewhere (a development
/// copy, an old location), or restart it if it still runs an older executable.
fn upgrade(mtm: MainThreadMarker, state: &Path, exe: &Path) {
    let Ok(plist) = agent_plist() else { return };
    let Ok(xml) = std::fs::read_to_string(&plist) else { return }; // not installed: nothing to replace
    if !xml.contains(&format!("<string>{}</string>", exe.display())) {
        // another hypermac runs as the service (a development copy, another location): replace
        // it only when asked — a session in progress over it is disconnected
        let other = xml
            .split("<key>ProgramArguments</key><array>")
            .nth(1)
            .and_then(|s| s.split("<string>").nth(1))
            .and_then(|s| s.split("</string>").next())
            .unwrap_or("?")
            .to_string();
        let text = pick(
            format!("现在的 hyperMAC 服务跑的是：\n{other}\n\n换成这个 app（{}）吗？正在通过 hyperMAC 连着的会话会断开，几秒后可以重连。", exe.display()),
            format!("The hyperMAC service now runs:\n{other}\n\nSwitch it to this app ({})? A session in progress over hyperMAC is disconnected; reconnect after a few seconds.", exe.display()),
            format!("現在の hyperMAC サービスが実行しているのは：\n{other}\n\nこのアプリ（{}）に切り替えますか？hyperMAC 経由で接続中のセッションは切断されます。数秒後に接続し直せます。", exe.display()),
        );
        let r = alert(
            mtm,
            t("换成这个 hyperMAC？", "Switch the service to this hyperMAC?", "サービスをこの hyperMAC に切り替えますか？"),
            &text,
            &[t("先不换", "Not Now", "今はしない"), t("换", "Switch", "切り替える")],
            None,
            true,
        );
        if r != 1 {
            return;
        }
        if let Err(e) = crate::install(state) {
            error(mtm, t("没能更新自启", "Could not update the login item", "ログイン項目を更新できませんでした"), &format!("{e:#}"));
        }
        return;
    }
    let running: Option<Running> =
        std::fs::read(state.join("service.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if let (Some(pid), Some(r)) = (service_pid(), running) {
        if r.pid == pid && r.exe_mtime != exe_mtime(exe) {
            restart_service();
        }
    }
}

/// IPv4 addresses of this Mac (no loopback, no link-local).
pub fn addresses() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifa) != 0 {
            return out;
        }
        let mut p = ifa;
        while !p.is_null() {
            let a = (*p).ifa_addr;
            if !a.is_null() && (*a).sa_family as i32 == libc::AF_INET {
                let sin = &*(a as *const libc::sockaddr_in);
                let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_link_local() && !out.contains(&ip.to_string()) {
                    out.push(ip.to_string());
                }
            }
            p = (*p).ifa_next;
        }
        libc::freeifaddrs(ifa);
    }
    out
}

/// SHA-256 of the certificate (what a client shows on its first connection).
pub fn fingerprint(state: &Path) -> Option<String> {
    let o = std::process::Command::new("openssl")
        .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
        .arg(state.join("tls/cert.pem"))
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&o.stdout);
    s.trim().split_once('=').map(|(_, f)| f.to_string())
}

pub fn version() -> String {
    match option_env!("MACRDP_COMMIT") {
        Some(c) => format!("{} ({c})", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// A question with a long text under it (what an update changes): the text in a box of a fixed
/// height that scrolls, so the dialog stays small however much there is to say.
pub fn ask_long(mtm: MainThreadMarker, title: &str, text: &str, long: &str, buttons: &[&str]) -> usize {
    use objc2_app_kit::{NSFont, NSScrollView, NSTextView};
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(440.0, 220.0));
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
    scroll.setHasVerticalScroller(true);
    scroll.setBorderType(objc2_app_kit::NSBorderType::BezelBorder);
    let view = NSTextView::initWithFrame(NSTextView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(424.0, 220.0)));
    view.setString(&ns(long));
    view.setEditable(false);
    view.setFont(Some(&NSFont::systemFontOfSize(12.0)));
    view.setTextContainerInset(NSSize::new(6.0, 6.0));
    scroll.setDocumentView(Some(&view));
    alert(mtm, title, text, buttons, Some(&scroll), false)
}

/// "Connect to the hyperMAC inside…": the guest's account, to trade for a token there.
pub fn pair_dialog(mtm: MainThreadMarker, vm: &str) -> Option<(String, String)> {
    let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 60.0)));
    let label = |y: f64, name: &str| {
        let l = NSTextField::labelWithString(&ns(name), mtm);
        l.setFrame(NSRect::new(NSPoint::new(0.0, y + 2.0), NSSize::new(100.0, 20.0)));
        view.addSubview(&l);
    };
    label(34.0, t("用户名", "User name", "ユーザ名"));
    label(2.0, t("密码", "Password", "パスワード"));
    let user = NSTextField::initWithFrame(NSTextField::alloc(mtm), NSRect::new(NSPoint::new(110.0, 34.0), NSSize::new(180.0, 24.0)));
    let pass = NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), NSRect::new(NSPoint::new(110.0, 2.0), NSSize::new(180.0, 24.0)));
    view.addSubview(&user);
    view.addSubview(&pass);
    let text = pick(
        format!("先在虚拟机 {vm} 里装好 hyperMAC 并完成它的首次设置。这里输一次虚拟机里那个 Mac 账号的用户名和密码：只用来向它换一个 token，密码不保存。之后 kRDPclient 在这台 Mac 的列表里双击 {vm} 就直接进它的桌面。"),
        format!("Install hyperMAC inside the virtual machine {vm} first and finish its first-run setup. Type the user name and password of the Mac account in the virtual machine once: they are traded for a token there, the password is not kept. After that kRDPclient opens {vm}'s desktop from this Mac's list."),
        format!("先に仮想マシン {vm} の中に hyperMAC をインストールして、初回設定を済ませてください。ここで仮想マシン内のMacアカウントのユーザ名とパスワードを一度入力します：トークンと引き換えるためだけに使い、パスワードは保存しません。そのあと kRDPclient で、このMacの一覧の {vm} をダブルクリックすると直接そのデスクトップに入れます。"),
    );
    let r = alert(mtm, t("连接虚拟机里的 hyperMAC", "Connect to the hyperMAC inside", "仮想マシン内の hyperMAC に接続"), &text, &[t("配对", "Pair", "ペアリング"), t("取消", "Cancel", "キャンセル")], Some(&view), false);
    let (u, p) = (user.stringValue().to_string().trim().to_string(), pass.stringValue().to_string());
    (r == 0 && !u.is_empty() && !p.is_empty()).then_some((u, p))
}

/// "Ports…": the two ports the service listens on. None = cancelled or not two different ports.
pub fn ports_dialog(mtm: MainThreadMarker, rdp: u16, web: u16) -> Option<(u16, u16)> {
    let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 60.0)));
    let field = |y: f64, name: &str, value: u16| {
        let l = NSTextField::labelWithString(&ns(name), mtm);
        // the alert's width is fixed: the small font keeps the longer names whole (all were cut at 13 pt)
        l.setFont(Some(&objc2_app_kit::NSFont::systemFontOfSize(11.0)));
        l.setFrame(NSRect::new(NSPoint::new(0.0, y + 3.0), NSSize::new(222.0, 18.0)));
        let f = NSTextField::initWithFrame(NSTextField::alloc(mtm), NSRect::new(NSPoint::new(226.0, y), NSSize::new(64.0, 24.0)));
        f.setStringValue(&ns(&value.to_string()));
        view.addSubview(&l);
        view.addSubview(&f);
        f
    };
    let rdp_f = field(34.0, t("RDP（mstsc、kRDPclient 的画面）", "RDP (mstsc, kRDPclient's picture)", "RDP（mstsc、kRDPclient の画面）"), rdp);
    let web_f = field(2.0, t("kRDPclient 添加主机（HTTPS）", "kRDPclient's Add host (HTTPS)", "kRDPclient のホスト追加（HTTPS）"), web);
    let r = alert(
        mtm,
        t("端口", "Ports", "ポート"),
        t(
            "默认是 3389 和 443。443 被别的程序占着时改这里；改了之后在 kRDPclient 里添加主机要写「地址:端口」。保存后服务会重启，正在连着的会话会断开。",
            "The defaults are 3389 and 443. Change 443 here when another program has it; kRDPclient then adds this host as address:port. Saving restarts the service: sessions in progress drop.",
            "デフォルトは 3389 と 443 です。443 をほかのプログラムが使っているときはここで変更してください。変更後は kRDPclient でホストを「アドレス:ポート」で追加します。保存するとサービスが再起動し、接続中のセッションは切断されます。",
        ),
        &[t("保存并重启服务", "Save and Restart", "保存して再起動"), t("取消", "Cancel", "キャンセル")],
        Some(&view),
        false,
    );
    if r != 0 {
        return None;
    }
    let num = |f: &NSTextField| f.stringValue().to_string().trim().parse::<u16>().ok().filter(|n| *n > 0);
    match (num(&rdp_f), num(&web_f)) {
        (Some(a), Some(b)) if a != b => Some((a, b)),
        _ => {
            error(mtm, t("端口没有改", "The ports were not changed", "ポートは変更されていません"), t("要两个不同的数字，1–65535。", "Two different numbers are needed, 1–65535.", "1〜65535 の異なる2つの数字が必要です。"));
            None
        }
    }
}

pub fn token_dialog(mtm: MainThreadMarker, state: &Path) {
    let token = match crate::web::new_token(state, "hyperMAC") {
        Ok(t) => t,
        Err(e) => return error(mtm, t("没能生成 token", "Could not make a token", "トークンを作成できませんでした"), &format!("{e:#}")),
    };
    let f = NSTextField::initWithFrame(
        NSTextField::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(420.0, 24.0)),
    );
    f.setStringValue(&ns(&token));
    f.setEditable(false);
    f.setSelectable(true);
    let r = alert(
        mtm,
        t("kRDPclient token", "kRDPclient token", "kRDPclient トークン"),
        t(
            "在 kRDPclient 里「添加 keelOS 主机」，地址填这台 Mac，token 填下面这串。它只显示这一次（hyperMAC 只存它的哈希）。",
            "In kRDPclient, \"Add keelOS host\" with this Mac's address and the token below. It is shown only this once (hyperMAC keeps only its hash).",
            "kRDPclient で「keelOS ホストを追加」を選び、アドレスにこのMac、トークンに下の文字列を入力してください。表示されるのはこの一度だけです（hyperMAC はハッシュしか保存しません）。",
        ),
        &[t("拷贝并关闭", "Copy and Close", "コピーして閉じる"), t("关闭", "Close", "閉じる")],
        Some(&f),
        false,
    );
    if r == 0 {
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();
        unsafe { pb.setString_forType(&ns(&token), NSPasteboardTypeString) };
    }
}

/// hyperMAC's icon (assets/hypermac-1024.png, tools/mkicon.swift) as this process's: the
/// service and the menu bar run as a bare executable (no app bundle) in a development install.
pub fn set_app_icon(app: &NSApplication) {
    static PNG: &[u8] = include_bytes!("../../assets/hypermac-1024.png");
    use objc2::AllocAnyThread;
    let data = objc2_foundation::NSData::with_bytes(PNG);
    if let Some(img) = objc2_app_kit::NSImage::initWithData(objc2_app_kit::NSImage::alloc(), &data) {
        unsafe { app.setApplicationIconImage(Some(&img)) };
    }
}

#[cfg(test)]
mod tests {
    use super::{Lang, first_known};

    #[test]
    fn window_language() {
        let l = |v: &[&str]| first_known(v.iter().map(|s| s.to_string()));
        assert_eq!(l(&["zh-Hans-JP", "ja-JP"]), Lang::Zh);
        assert_eq!(l(&["ja-JP", "zh-Hans-CN"]), Lang::Ja);
        assert_eq!(l(&["en-JP", "ja-JP"]), Lang::En);
        // a language hyperMAC does not have is passed over, not taken as English
        assert_eq!(l(&["fr-FR", "ja-JP"]), Lang::Ja);
        assert_eq!(l(&["zh-Hant-TW"]), Lang::Zh);
        assert_eq!(l(&["de-DE"]), Lang::En);
        assert_eq!(l(&[]), Lang::En);
    }
}
