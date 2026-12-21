//! The main window's Virtual Machines tab (user 2026-11-10: "2个tab：一个是host设置，一个是vm列表，
//! 安装等等"): hyperMAC's VMs with their state, New / Start / Stop / Console / Bridged / Eject
//! Installer / Delete. Moved here from the VM program's own window (vm/src/ui.rs).
//!
//! The VMs are the VM program's processes (`hypermac-vm run NAME`, one per VM, started detached:
//! they outlive this window and the service); this tab starts them, creates new ones
//! (`hypermac-vm create`), and talks to running ones over their ctl.sock.

use std::path::PathBuf;

use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2_app_kit::{NSAccessibility, NSBackingStoreType, NSBezelStyle, NSBox, NSBoxType, NSTitlePosition, NSWindowOrderingMode, NSCellImagePosition, NSStackViewDistribution, NSWindow, NSWindowStyleMask, NSAlert, NSAlertStyle, NSColor, NSFontWeightMedium, NSFontWeightRegular, NSOpenPanel, NSSecureTextField, NSStackView, NSTextField, NSView};
use objc2_foundation::{NSEdgeInsets, NSPoint, NSRect, NSSize};

use macrdp::ui::{self, as_view, button, copy, fixed_size, hstack, insets, label, mtm, render, row, same_width, section, spacer, switch, wrapping};
use macrdp::gui::{ns, pick, t};
use crate::vms::{guests_dir, root, storage, vm_dir};

/// This tab's own state (main thread).
#[derive(Default)]
struct State {
    /// what was just asked of a VM: its row says "Starting…", "Shutting down…" and so on until
    /// the VM is there
    pending: Vec<(String, Op, std::time::Instant)>,
    /// New Virtual Machine's steps, while open
    wizard: Option<Wizard>,
}

thread_local! {
    static STATE: std::cell::RefCell<State> = Default::default();
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// One VM as the tab shows it.
#[derive(Clone, Debug)]
pub struct Vm {
    name: String,
    /// vm.json
    conf: serde_json::Value,
    /// ctl.sock's answer when the VM runs
    info: Option<serde_json::Value>,
    /// while `create` is still at work: macOS's install progress ("45"), or where a Windows
    /// install is (`win:stick`, `win:phase1`, `win:phase2`, `win:failed:WHY`; vm/src/winsetup.rs)
    installing: Option<String>,
}

fn vms() -> Vec<Vm> {
    let mut v: Vec<Vm> = std::fs::read_dir(guests_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let conf: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path().join("vm.json")).ok()?).ok()?;
            let installing = std::fs::read_to_string(e.path().join("installing")).ok().map(|s| s.trim().to_string());
            // a Windows install runs the VM meanwhile (its Console works); macOS's has no ctl.sock
            let info = ctl_request(&name, "info").ok();
            Some(Vm { name, conf, info, installing })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// What a button just asked of a VM. Its row shows this (user 2026-11-11: "点完之后先切换执行中，
/// 完成后改状态") until the VM is there, or until the time is up and the row shows what is true.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op {
    Start,
    /// the guest was asked to shut down: it may take its time, or ask its user first
    Stop,
    Kill,
    Pause,
    Resume,
    Suspend,
}

impl Op {
    fn done(self, vm: &Vm) -> bool {
        let paused = vm.info.as_ref().map(is_paused);
        match self {
            Op::Start => vm.info.is_some(),
            Op::Stop | Op::Kill | Op::Suspend => vm.info.is_none(),
            Op::Pause => paused != Some(false),
            Op::Resume => paused != Some(true),
        }
    }

    /// seconds after which the row stops saying so (a start that failed: run.log says why)
    fn patience(self) -> u64 {
        match self {
            Op::Start => 20,
            Op::Stop => 90,
            Op::Suspend => 60,
            Op::Kill | Op::Pause | Op::Resume => 10,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Op::Start => t("正在启动…", "Starting…", "起動中…"),
            Op::Stop => t("正在关机…", "Shutting down…", "シャットダウン中…"),
            Op::Kill => t("正在关闭…", "Stopping…", "停止中…"),
            Op::Pause => t("正在暂停…", "Pausing…", "一時停止中…"),
            Op::Resume => t("正在继续…", "Resuming…", "再開中…"),
            Op::Suspend => t("正在挂起…", "Suspending…", "サスペンド中…"),
        }
    }
}

fn is_paused(info: &serde_json::Value) -> bool {
    info.get("paused").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// `name`'s row says `op` from now on (instead of what was asked of it before).
fn mark(name: &str, op: Op) {
    with(|u| {
        u.pending.retain(|(n, _, _)| n != name);
        u.pending.push((name.to_string(), op, std::time::Instant::now()));
    });
}

/// Ask a running VM for `cmd`; when it took the request, its row says `op`.
fn ask(name: &str, cmd: &str, op: Op) {
    match ctl_request(name, cmd) {
        Ok(a) => match str_of(&a, "error") {
            Some(e) => {
                alert(t("没能执行", "That did not work", "実行できませんでした"), e, &[t("好", "OK", "OK")], None, true);
            }
            None => mark(name, op),
        },
        // no answer: it is gone already, the list shows that
        Err(_) => {}
    }
    render();
}

/// Forget what is done, what took too long, and what belongs to a VM that is no longer listed.
fn settle(list: &[Vm]) {
    with(|u| {
        u.pending.retain(|(n, op, at)| at.elapsed().as_secs() < op.patience() && list.iter().any(|v| &v.name == n && !op.done(v)))
    });
}

/// What the tab shows that changes behind its back (for the window's refresh timer).
pub fn snapshot() -> String {
    let vms = vms();
    settle(&vms);
    let pending = with(|u| u.pending.iter().map(|(n, op, _)| (n.clone(), *op)).collect::<Vec<_>>());
    // ip and state only: the rest of info (frame counters) changes all the time
    let list: Vec<String> = vms
        .iter()
        .map(|v| {
            let ip = v.info.as_ref().and_then(|i| i.get("ip")).cloned();
            format!("{}{}{:?}{:?}{:?}", v.name, v.conf, v.installing, ip, v.info.as_ref().map(is_paused))
        })
        .collect();
    format!("{list:?}{pending:?}")
}

/// One request to a running VM's ctl.sock, its JSON answer (1 s at most).
fn ctl_request(name: &str, cmd: &str) -> anyhow::Result<serde_json::Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut s = std::os::unix::net::UnixStream::connect(vm_dir(name).join("ctl.sock"))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    writeln!(s, "{cmd}")?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

fn str_of<'a>(c: &'a serde_json::Value, k: &str) -> Option<&'a str> {
    c.get(k).and_then(|v| v.as_str())
}

fn num_of(c: &serde_json::Value, k: &str) -> u64 {
    c.get(k).and_then(|v| v.as_u64()).unwrap_or(0)
}

/// Change vm.json (the VM is stopped: it reads it at its next start).
fn edit(name: &str, f: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) {
    let p = vm_dir(name).join("vm.json");
    if let Some(mut c) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
        if let Some(m) = c.as_object_mut() {
            f(m);
            if let Ok(j) = serde_json::to_vec_pretty(&c) {
                let _ = std::fs::write(&p, j);
            }
        }
    }
}

/// Can this Mac run virtual machines? Not when it is one itself (hyperMAC installed in a macOS
/// guest so that the guest serves its own desktop): there it is the RDP server only. Asked of
/// the system: `kern.hv_vmm_present` (1 inside a virtual machine) and `kern.hv_support` (0 where
/// neither Virtualization.framework nor Hypervisor.framework works). Not known = yes.
/// (Should macOS guests ever get nested virtualization, hv_support alone is the test.)
pub fn can_virtualize() -> bool {
    static CAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    fn sysctl(name: &std::ffi::CStr) -> Option<libc::c_int> {
        let (mut v, mut len): (libc::c_int, libc::size_t) = (0, std::mem::size_of::<libc::c_int>());
        let r = unsafe { libc::sysctlbyname(name.as_ptr(), (&mut v as *mut libc::c_int).cast(), &mut len, std::ptr::null_mut(), 0) };
        (r == 0).then_some(v)
    }
    *CAN.get_or_init(|| sysctl(c"kern.hv_support") != Some(0) && sysctl(c"kern.hv_vmm_present") != Some(1))
}

/// The tab on a Mac that is itself a virtual machine: it has no hypervisor to offer, and the
/// tab says so (user 2026-11-11: keep the tab, say why it is empty).
pub fn page_unavailable(root: &NSStackView, width: f64) {
    let card = ui::vstack(&[], 8.0);
    card.setEdgeInsets(NSEdgeInsets { top: 28.0, left: 0.0, bottom: 28.0, right: 0.0 });
    card.addArrangedSubview(&label(
        t("这台 Mac 本身是一台虚拟机", "This Mac is itself a virtual machine", "このMac自体が仮想マシンです"),
        15.0,
        unsafe { objc2_app_kit::NSFontWeightSemibold },
        &NSColor::labelColor(),
    ));
    card.addArrangedSubview(&wrapping(
        t(
            "虚拟机里不能再运行虚拟机，所以这里的功能不可用。hyperMAC 在这台机器上只做远程桌面：别的电脑可以连它的桌面，设置在「主机」页。",
            "A virtual machine cannot run virtual machines, so this part is not available here. On this machine hyperMAC is the remote desktop only: other computers can connect to its desktop; the settings are on the Host tab.",
            "仮想マシンの中では仮想マシンを実行できないため、この機能はここでは使えません。このマシンでは hyperMAC はリモートデスクトップとしてだけ動作します：ほかのコンピュータからこのデスクトップに接続でき、設定は「ホスト」タブにあります。",
        ),
        13.0,
        &NSColor::secondaryLabelColor(),
        width - 40.0,
    ));
    root.addArrangedSubview(&card);
}

// ---- the tab --------------------------------------------------------------------------------

pub fn page(root_stack: &NSStackView, width: f64) {
    let list = vms();
    settle(&list);
    let running = list.iter().filter(|v| v.info.is_some()).count();

    let status = pick(
        format!("{} 台虚拟机，{} 台在运行", list.len(), running),
        format!("{} virtual machines, {} running", list.len(), running),
        format!("仮想マシン {} 台、{} 台実行中", list.len(), running),
    );
    let dot_color = if running > 0 { NSColor::systemGreenColor() } else { NSColor::tertiaryLabelColor() };
    let dot = label("●", 11.0, unsafe { NSFontWeightRegular }, &dot_color);
    let status_l = label(&status, 12.0, unsafe { NSFontWeightMedium }, &NSColor::secondaryLabelColor());
    let new = button(t("新建虚拟机…", "New Virtual Machine…", "新規仮想マシン…"), new_vm);
    let head = hstack(&[&dot, &status_l, &spacer(), &new], 6.0);
    root_stack.addArrangedSubview(&head);
    same_width(&head, root_stack, insets(root_stack));

    if runner().is_none() {
        let p = wrapping(
            t(
                "找不到虚拟机程序（hypermac-vm）：重新安装 hyperMAC（源码安装则重新运行 build.sh）。",
                "The VM program (hypermac-vm) is missing: install hyperMAC again (from source: run build.sh again).",
                "仮想マシンのプログラム（hypermac-vm）が見つかりません：hyperMAC をインストールし直してください（ソースからの場合は build.sh をもう一度実行）。",
            ),
            13.0,
            &NSColor::systemOrangeColor(),
            width - 40.0,
        );
        root_stack.addArrangedSubview(&p);
    }
    if list.is_empty() {
        let p = wrapping(
            t(
                "还没有虚拟机。点「新建虚拟机…」，选一个 macOS 的 .ipsw 恢复映像或 Linux 的 .iso 安装盘。",
                "No virtual machines yet. Click New Virtual Machine… and choose a macOS restore image (.ipsw) or a Linux installer (.iso).",
                "仮想マシンはまだありません。「新規仮想マシン…」をクリックして、macOS の復元イメージ（.ipsw）か Linux のインストーラ（.iso）を選んでください。",
            ),
            13.0,
            &NSColor::secondaryLabelColor(),
            width - 40.0,
        );
        root_stack.addArrangedSubview(&p);
    } else {
        let rows: Vec<Retained<NSView>> = list.iter().map(vm_row).collect();
        section(
            root_stack,
            t("虚拟机", "VIRTUAL MACHINES", "仮想マシン"),
            &rows,
            Some(t(
                "虚拟机在宿主上不开窗口，关掉这个窗口、重启服务它们照样运行。kRDPclient 连这台 Mac 时，每台虚拟机多显示一项；「控制台」用于安装和登录窗。",
                "The VMs show no window on this Mac and keep running when this window closes or the service restarts. kRDPclient lists each VM beside this Mac; Console is for installing and the login window.",
                "仮想マシンはこのMac上にウインドウを表示せず、このウインドウを閉じてもサービスを再起動しても動き続けます。kRDPclient でこのMacに接続すると、仮想マシンごとに項目が1つ増えます。「コンソール」はインストールとログイン画面用です。",
            )),
        );
    }
    // where they are kept (vms.rs `storage`)
    let at = storage();
    let change = button(t("更改…", "Change…", "変更…"), move || change_storage(running));
    let sub = match free_gb(&at) {
        Some(g) => pick(format!("可用 {g} GB"), format!("{g} GB free"), format!("空き {g} GB")),
        None => t("这个位置现在不在（磁盘没接上？）", "This folder is not there now (is the disk attached?)", "この場所が今ありません（ディスクが接続されていますか？）").into(),
    };
    section(
        root_stack,
        t("存储位置", "STORAGE", "保存場所"),
        &[row(Some(("externaldrive", NSColor::secondaryLabelColor())), &at.display().to_string(), Some(&sub), Some(&change))],
        Some(t(
            "里面是 guests（每台虚拟机一个文件夹）和 iso（安装盘，新建向导会列出里面的文件）。更改位置不会搬动已有的虚拟机：要带过去的话，先停机，把它在 guests 里的文件夹移到新位置的 guests 里。",
            "It holds guests (one folder per virtual machine) and iso (installers; the New Virtual Machine window lists the files in it). Changing it does not move the machines there are: to take one along, stop it and move its folder from guests into the new place's guests.",
            "中には guests（仮想マシンごとに1フォルダ）と iso（インストーラ。新規作成ウインドウにここのファイルが表示されます）があります。場所を変えても既存の仮想マシンは移動しません：持っていくには、停止してから guests 内のフォルダを新しい場所の guests に移動してください。",
        )),
    );
}

/// Free space of the volume `p` is on, in GB; None when the folder is not there.
fn free_gb(p: &std::path::Path) -> Option<u64> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_bsize as u64 / 1_000_000_000)
}

/// "Change…": another folder for the VMs and the installers. Not while a VM runs (it would
/// vanish from the list and from kRDPclient, still running).
fn change_storage(running: usize) {
    if running > 0 {
        alert(
            t("先停止运行中的虚拟机", "Stop the running virtual machines first", "先に実行中の仮想マシンを停止してください"),
            t("更改存储位置后，列表只显示新位置里的虚拟机。", "After the change the list shows only the machines of the new place.", "保存場所を変更すると、一覧には新しい場所の仮想マシンだけが表示されます。"),
            &[t("好", "OK", "OK")],
            None,
            false,
        );
        return;
    }
    let panel = NSOpenPanel::openPanel(mtm());
    panel.setMessage(Some(&ns(t("选一个文件夹放虚拟机和安装盘", "Choose a folder for the virtual machines and the installers", "仮想マシンとインストーラを置くフォルダを選択"))));
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    if panel.runModal() != 1 {
        return;
    }
    let Some(dir) = panel.URL().and_then(|u| u.path()).map(|p| PathBuf::from(p.to_string())) else { return };
    // a running VM's sockets are DIR/guests/NAME/ctl.sock and the like: a Unix socket's path
    // holds 103 bytes, leave room for the VM's name and the file's
    if dir.as_os_str().len() > 50 {
        alert(
            t("这个路径太长", "This path is too long", "パスが長すぎます"),
            t("虚拟机运行时的通信文件放在它的文件夹里，路径有长度上限。请选一个路径更短的文件夹（50 个字符以内）。", "A running machine keeps its sockets in its folder, and their path has a limit. Choose a folder with a shorter path (50 characters at most).", "実行中の仮想マシンは通信用のファイルを自分のフォルダに置き、そのパスには長さの上限があります。もっと短いパス（50文字以内）のフォルダを選んでください。"),
            &[t("好", "OK", "OK")],
            None,
            true,
        );
        return;
    }
    let made = std::fs::create_dir_all(dir.join("guests")).and_then(|_| std::fs::create_dir_all(dir.join("iso")));
    let saved = made.map_err(anyhow::Error::from).and_then(|_| macrdp::settings::set_str(&ui::state(), "vm_dir", &dir.to_string_lossy()));
    if let Err(e) = saved {
        alert(t("没能更改存储位置", "The storage folder was not changed", "保存場所を変更できませんでした"), &format!("{e:#}"), &[t("好", "OK", "OK")], None, true);
    }
    render();
}

/// What a row's icon does when clicked; None: not now (the icon is grey).
type Act = Option<Box<dyn Fn()>>;

fn act(f: impl Fn() + 'static) -> Act {
    Some(Box::new(f))
}

/// One square icon button of a row. Every row has the same ones in the same places (user
/// 2026-11-11: "弄成图标，方形的，对齐，不能按的就显示灰色"); what it does is its tooltip.
fn icon_button(symbol: &str, tip: &str, action: Act) -> Retained<NSView> {
    let b = button("", || {});
    b.setBezelStyle(NSBezelStyle::FlexiblePush);
    b.setImage(ui::symbol(symbol, 12.0).as_deref());
    b.setImagePosition(NSCellImagePosition::ImageOnly);
    b.setToolTip(Some(&ns(tip)));
    b.setAccessibilityLabel(Some(&ns(tip)));
    fixed_size(&b, 30.0, 26.0);
    match action {
        Some(f) => ui::bind(&b, f),
        None => b.setEnabled(false),
    }
    as_view(&b)
}

fn vm_row(vm: &Vm) -> Retained<NSView> {
    let c = &vm.conf;
    let os_key = str_of(c, "os").unwrap_or("linux");
    let (icon, color) = match os_key {
        "macos" => ("apple.logo", NSColor::systemGrayColor()),
        "windows" => ("os.windows", NSColor::systemBlueColor()),
        "freebsd" => ("os.freebsd", NSColor::systemRedColor()),
        _ => ("os.linux", NSColor::systemOrangeColor()),
    };
    let os = match os_key {
        "macos" => "macOS",
        "windows" => "Windows",
        "freebsd" => "FreeBSD",
        _ => "Linux",
    };
    let (cpus, mem) = (num_of(c, "cpus"), num_of(c, "mem_gb"));
    let spec = pick(format!("{os} · {cpus} 核 · {mem} GB"), format!("{os} · {cpus} CPU · {mem} GB"), format!("{os} · {cpus} コア · {mem} GB"));
    let name = vm.name.clone();
    let op = with(|u| u.pending.iter().find(|(n, _, _)| n == &vm.name).map(|(_, op, _)| *op));

    // the icons, left to right; each branch below fills in what can be done now
    let (mut copy_a, mut console_a, mut run_a, mut suspend_a, mut stop_a, mut eject_a, mut snap_a, mut edit_a, mut delete_a): (Act, Act, Act, Act, Act, Act, Act, Act, Act) =
        (None, None, None, None, None, None, None, None, None);
    // Windows on bhyve: its windows as windows of the Mac (vm/src/coherence.rs)
    // the third one starts, pauses or resumes
    let (mut run_icon, mut run_tip) = ("play.fill", t("启动", "Start", "起動"));
    let mut delete_tip = t("删除…", "Delete…", "削除…");
    // rare, and only for a macOS guest: a text button before the icons
    let mut lead: Vec<Retained<NSView>> = Vec::new();
    // the row's ground says how the machine is (user 2026-11-11: running light green, paused
    // light yellow, an error light red, stopped plain)
    let mut tint: Option<Retained<NSColor>> = None;
    // A machine on the bhyve engine has its windows in a process of this program's
    // (vmwin.rs); one on Virtualization.framework in the VM's own (Apple's view lives there).
    let own_window = str_of(c, "engine") == Some("bhyve");
    let console = |n: String| {
        act(move || {
            if own_window {
                if let Err(e) = crate::vmwin::request(&n, "console") {
                    alert(t("没能打开控制台", "Could not open the console", "コンソールを開けませんでした"), &format!("{e:#}"), &[t("好", "OK", "OK")], None, true);
                }
            } else {
                let _ = ctl_request(&n, "console");
            }
        })
    };

    let state: String = if let Some(what) = &vm.installing {
        // a Windows install runs the VM meanwhile (its Console works)
        if vm.info.is_some() {
            console_a = console(name.clone());
        }
        if what.starts_with("win:") {
            let n = name.clone();
            if what.starts_with("win:failed:") {
                tint = Some(NSColor::systemRedColor());
            } else {
                delete_tip = t("取消安装…", "Cancel Install…", "インストールをキャンセル…");
            }
            delete_a = act(move || delete(&n));
        }
        install_state(what)
    } else if let (Some(op), true) = (op.filter(|op| *op != Op::Start), vm.info.is_some()) {
        // on its way to what was asked. A shutdown is the guest's to do (macOS asks its user
        // first): the screen and Force Off stay at hand
        (run_icon, run_tip) = ("pause.fill", t("暂停", "Pause", "一時停止"));
        if op == Op::Stop {
            let n = name.clone();
            console_a = console(name.clone());
            stop_a = act(move || stop(&n));
        }
        op.text().to_string()
    } else if let Some(info) = &vm.info {
        let ip = info.get("ip").and_then(|v| v.as_str()).map(str::to_string);
        if let Some(ip) = ip.clone() {
            copy_a = act(move || copy(ip.clone()));
        }
        // a macOS guest serves its own desktop (hyperMAC installed in it): pair with it once, and
        // kRDPclient opens it from this Mac's list (vms.rs "a guest that serves its own desktop")
        if os_key == "macos" && ip.is_some() && !crate::vms::auto_paired(&name) {
            let n = name.clone();
            if crate::vms::paired(&name) {
                lead.push(as_view(&button(t("取消远程配对", "Unpair Remote", "リモートのペアリングを解除"), move || {
                    crate::vms::unpair(&n);
                    render();
                })));
            } else {
                lead.push(as_view(&button(t("远程配对…", "Pair for Remote…", "リモート用にペアリング…"), move || {
                    if let Some((user, password)) = macrdp::gui::pair_dialog(mtm(), &n) {
                        if let Err(e) = crate::vms::pair(&n, &user, &password) {
                            alert(t("没能配对", "Pairing failed", "ペアリングできませんでした"), &format!("{e:#}"), &[t("好", "OK", "OK")], None, true);
                        }
                    }
                    render();
                })));
            }
        }
        console_a = console(name.clone());
        if os_key == "windows" && str_of(c, "engine") == Some("bhyve") {
            // Coherence is a state of the running machine: a switch, as it is now (user
            // 2026-11-12: "虚拟机界面可以有一个slide？")
            let (n, has_agent) = (name.clone(), str_of(c, "agent").is_some());
            let on = crate::vmwin::peek(&name, "coherence status").and_then(|s| s.get("on").and_then(|v| v.as_bool())).unwrap_or(false);
            let sw = ui::switch(on, move |_| coherence(&n, has_agent));
            sw.setControlSize(objc2_app_kit::NSControlSize::Small);
            let tip = t("融合模式：Windows 的每个窗口变成 Mac 桌面上的一个窗口", "Coherence: each of Windows' windows as a window on the Mac's desktop", "コヒーレンス：Windows の各ウインドウがMacのデスクトップ上のウインドウになります");
            sw.setToolTip(Some(&ns(tip)));
            sw.setAccessibilityLabel(Some(&ns(t("融合模式", "Coherence", "コヒーレンス"))));
            let l = ui::label(t("融合", "Coherence", "コヒーレンス"), 11.0, unsafe { objc2_app_kit::NSFontWeightRegular }, &NSColor::secondaryLabelColor());
            lead.push(as_view(&hstack(&[&l, &sw], 4.0)));
        }
        // pause: the machine stands still in memory. suspend (where the engine can): its memory
        // goes to a file, the process ends, the next start goes on from there
        let paused = is_paused(info);
        let n = name.clone();
        (run_icon, run_tip) = if paused { ("play.fill", t("继续", "Resume", "再開")) } else { ("pause.fill", t("暂停", "Pause", "一時停止")) };
        run_a = act(move || if paused { ask(&n, "resume", Op::Resume) } else { ask(&n, "pause", Op::Pause) });
        if info.get("can_suspend").and_then(|v| v.as_bool()).unwrap_or(false) {
            let n = name.clone();
            suspend_a = act(move || ask(&n, "suspend", Op::Suspend));
        }
        let n = name.clone();
        stop_a = act(move || stop(&n));
        // the settings can be looked at while it runs (user 2026-12-21); changed only when stopped
        let n = name.clone();
        edit_a = act(move || edit_vm(&n));
        let running = if paused { t("已暂停", "Paused", "一時停止中") } else { t("运行中", "Running", "実行中") };
        tint = Some(if paused { NSColor::systemYellowColor() } else { NSColor::systemGreenColor() });
        match ip {
            Some(ip) => format!("{running} · {ip}"),
            None => format!("{running} · {}", t("还没有地址", "no address yet", "アドレスなし")),
        }
    } else if op == Some(Op::Start) {
        Op::Start.text().to_string()
    } else {
        // stopped. Bridged or NAT is the machine's setting: it is in Edit… (user 2026-11-11:
        // "bridge的开关是虚拟机属性，不应该在这里出现")
        let (n2, n3, n4, n5) = (name.clone(), name.clone(), name.clone(), name.clone());
        let has_iso = str_of(c, "iso").is_some();
        if has_iso {
            // the installer is plugged in at every start until it is ejected
            eject_a = act(move || {
                edit(&n4, |m| {
                    m.remove("iso");
                });
                render();
            });
        }
        edit_a = act(move || edit_vm(&n5));
        delete_a = act(move || delete(&n2));
        // snapshots and clones are of a machine that stands still (vm/src/snap.rs)
        let n6 = name.clone();
        snap_a = act(move || snapshots_vm(&n6));
        // suspended: its memory is in a file; Start goes on from there (vm/src/vm.rs SAVED)
        let suspended = vm_dir(&name).join("suspend.vzvmsave").exists();
        if suspended {
            run_tip = t("继续", "Resume", "再開");
        }
        run_a = act(move || start(&n3));
        let state = if suspended {
            t("已挂起", "Suspended", "サスペンド中")
        } else if has_iso {
            t("已停止 · 插着安装盘", "Stopped · installer attached", "停止 · インストーラ接続中")
        } else {
            t("已停止", "Stopped", "停止")
        };
        state.to_string()
    };
    let mut controls = lead;
    controls.extend([
        icon_button("doc.on.doc", t("拷贝地址", "Copy Address", "アドレスをコピー"), copy_a),
        icon_button("display", t("控制台", "Console", "コンソール"), console_a),
        icon_button(run_icon, run_tip, run_a),
        icon_button("moon.fill", t("挂起", "Suspend", "サスペンド"), suspend_a),
        icon_button("power", t("停止…", "Stop…", "停止…"), stop_a),
        icon_button("eject.fill", t("弹出安装盘", "Eject Installer", "インストーラを取り出す"), eject_a),
        icon_button("clock.arrow.circlepath", t("快照和克隆…", "Snapshots and Clone…", "スナップショットとクローン…"), snap_a),
        icon_button("slider.horizontal.3", t("编辑…", "Edit…", "編集…"), edit_a),
        icon_button("trash", delete_tip, delete_a),
    ]);
    let refs: Vec<&NSView> = controls.iter().map(|v| &**v).collect();
    let acc = hstack(&refs, 6.0);
    let r = row(Some((icon, color)), &vm.name, Some(&format!("{spec} · {state}")), Some(&acc));
    if let Some(tint) = tint {
        // behind the row's content, a little inside the card's rounded edge
        let ground = NSBox::new(mtm());
        ground.setBoxType(NSBoxType::Custom);
        ground.setTitlePosition(NSTitlePosition::NoTitle);
        ground.setBorderWidth(0.0);
        ground.setCornerRadius(8.0);
        ground.setFillColor(&tint.colorWithAlphaComponent(0.13));
        ground.setTranslatesAutoresizingMaskIntoConstraints(false);
        r.addSubview_positioned_relativeTo(&ground, NSWindowOrderingMode::Below, None);
        ground.leadingAnchor().constraintEqualToAnchor_constant(&r.leadingAnchor(), 2.0).setActive(true);
        ground.trailingAnchor().constraintEqualToAnchor_constant(&r.trailingAnchor(), -2.0).setActive(true);
        ground.topAnchor().constraintEqualToAnchor_constant(&r.topAnchor(), 2.0).setActive(true);
        ground.bottomAnchor().constraintEqualToAnchor_constant(&r.bottomAnchor(), -2.0).setActive(true);
    }
    r
}

// ---- actions --------------------------------------------------------------------------------

/// The VM program: <state>/bin/hypermac-vm (build.sh installs it, signed with the
/// virtualization entitlement), else beside this executable.
fn runner() -> Option<PathBuf> {
    crate::vms::runner(&ui::state())
}

/// `hypermac-vm ARGS`, waited for (the short commands: clone, snapshot, restore): what it
/// printed, or what it said went wrong.
fn vm_cmd(args: &[&str]) -> Result<String, String> {
    let exe = runner().ok_or_else(|| t("找不到虚拟机程序（hypermac-vm）。", "The VM program (hypermac-vm) is missing.", "仮想マシンのプログラム（hypermac-vm）が見つかりません。").to_string())?;
    let out = std::process::Command::new(exe).args(args).stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    // the last line is the error ("Error: ..."); what came before is progress
    Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("?").trim_start_matches("Error: ").to_string())
}

/// The 3D engine for Windows guests beside the VM program (bhyve-3d and its gpu3d folder;
/// hyperMAC.app keeps the folder in Contents/Resources).
fn gpu3d_ok() -> bool {
    runner().and_then(|r| r.parent().map(|d| d.to_path_buf())).is_some_and(|d| d.join("bhyve-3d").exists() && (d.join("gpu3d").exists() || d.join("../Resources/gpu3d").exists()))
}

/// Rosetta for Linux guests is on this Mac (it comes with Rosetta: softwareupdate --install-rosetta).
/// The VM program asks the framework at every start; this is for what the window offers.
fn rosetta_ok() -> bool {
    std::path::Path::new("/Library/Apple/usr/libexec/oah/RosettaLinux/rosetta").exists()
}

/// What a Linux guest runs once to use Rosetta: mount the share at every start, before the
/// system registers binary formats, and register the translator for x86-64 programs.
/// With SELinux (Fedora) the share is mounted labelled as programs: systemd-binfmt may not
/// open the translator otherwise ("Failed to add binary format 'rosetta': Permission denied",
/// Fedora 45, 2026-11-12).
const ROSETTA_GUEST: &str = r#"O=ro,nofail,x-systemd.before=systemd-binfmt.service; if command -v selinuxenabled >/dev/null && selinuxenabled; then O=$O,context=system_u:object_r:bin_t:s0; fi; sudo mkdir -p /media/rosetta && echo "rosetta /media/rosetta virtiofs $O 0 0" | sudo tee -a /etc/fstab && sudo systemctl daemon-reload && sudo mount /media/rosetta && echo ':rosetta:M::\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00:\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:/media/rosetta/rosetta:CF' | sudo tee /etc/binfmt.d/rosetta.conf && sudo systemctl restart systemd-binfmt"#;

/// `hypermac-vm ARGS` as its own session, output to `log`: it outlives this window.
fn spawn_detached(args: &[&str], log: &std::path::Path, env: &[(&str, &str)]) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = runner().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "hypermac-vm is not installed"))?;
    let out = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args).envs(env.iter().copied()).stdin(std::process::Stdio::null()).stdout(out.try_clone()?).stderr(out);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map(|_| ())
}

/// A modal alert; returns the index of the button pressed (0 = the first = the default one).
fn alert(title: &str, text: &str, buttons: &[&str], accessory: Option<&NSView>, warning: bool) -> usize {
    let a = NSAlert::new(mtm());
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
        a.window().setInitialFirstResponder(Some(v));
    }
    // NSAlertFirstButtonReturn = 1000, the second 1001, ...
    (a.runModal() - 1000).max(0) as usize
}

/// The row's Coherence button: on, or off when it is on. A machine made before the agent
/// existed gets a CD with it first.
fn coherence(name: &str, has_agent: bool) {
    let install = t(
        "融合模式要在 Windows 里装一个小程序，它告诉 Mac 各个窗口在哪里。已经给这台虚拟机插上光盘 HMAGENT（运行中的虚拟机要重启一次才看得到）：在 Windows 的「此电脑」里打开它，右键 install.cmd →「以管理员身份运行」。装一次就行，之后再点这个按钮。",
        "Coherence needs a small program in Windows that tells the Mac where the windows are. The CD HMAGENT is now plugged into this machine (a running machine sees it after one restart): open it in This PC in Windows, right-click install.cmd and choose Run as administrator. Once is enough; then click this button again.",
        "コヒーレンスには、Windows に小さなプログラムを入れる必要があります。各ウインドウの位置をMacに伝えるものです。この仮想マシンに CD「HMAGENT」を挿入しました（実行中の仮想マシンでは一度再起動すると見えます）：Windows の「PC」で開き、install.cmd を右クリックして「管理者として実行」を選んでください。インストールは一度だけで、そのあともう一度このボタンをクリックしてください。",
    );
    if !has_agent {
        match vm_cmd(&["agent", name]) {
            Ok(_) => alert(t("先装一次小程序", "One thing to install first", "先に一度インストールが必要です"), install, &[t("好", "OK", "OK")], None, false),
            Err(e) => alert(t("没能执行", "That did not work", "実行できませんでした"), &e, &[t("好", "OK", "OK")], None, true),
        };
        return render();
    }
    // (the windows are a process of this program's: vmwin.rs)
    let status = |n: &str| crate::vmwin::peek(n, "coherence status");
    let on = status(name).and_then(|s| s.get("on").and_then(|v| v.as_bool())).unwrap_or(false);
    match crate::vmwin::request(name, if on { "coherence off" } else { "coherence on" }) {
        Ok(a) => {
            if let Some(e) = str_of(&a, "error") {
                alert(t("没能执行", "That did not work", "実行できませんでした"), e, &[t("好", "OK", "OK")], None, true);
            } else if !on {
                // does the agent answer? (the windows come by themselves when it does) The first
                // time, macOS asks whether hyperMAC may use the local network: time to answer
                let connected = |n: &str| status(n).and_then(|s| str_of(&s, "state").map(str::to_string)).unwrap_or_default();
                let mut state = String::new();
                for _ in 0..16 {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    state = connected(name);
                    if state == "connected" {
                        break;
                    }
                }
                if state != "connected" {
                    let _ = crate::vmwin::request(name, "coherence off");
                    let text = pick(
                        format!("Windows 里的小程序没有回应。先看这三样：Windows 登录到桌面了吗？macOS 刚才问过「本地网络」权限的话，允许之后再拨一次开关（也可以在「系统设置 → 隐私与安全性 → 本地网络」里打开 hyperMAC）。小程序从没装过的话：{install}"),
                        format!("The program in Windows does not answer. Three things to check: is Windows logged on to its desktop? If macOS just asked about the local network, allow it and flip the switch again (or turn hyperMAC on in System Settings → Privacy & Security → Local Network). If the program was never installed: {install}"),
                        format!("Windows 内の小さなプログラムが応答しません。次の3点を確認してください：Windows はデスクトップまでログオンしていますか？ macOS から「ローカルネットワーク」の許可を求められた場合は、許可してからもう一度スイッチを切り替えてください（「システム設定 → プライバシーとセキュリティ → ローカルネットワーク」で hyperMAC をオンにすることもできます）。プログラムを一度もインストールしていない場合：{install}"),
                    );
                    // (the CD again, in case it was ejected since)
                    let _ = vm_cmd(&["agent", name]);
                    alert(t("融合模式没能打开", "Coherence did not start", "コヒーレンスを開始できませんでした"), &text, &[t("好", "OK", "OK")], None, true);
                }
            }
        }
        Err(e) => {
            alert(t("没能执行", "That did not work", "実行できませんでした"), &format!("{e:#}"), &[t("好", "OK", "OK")], None, true);
        }
    }
    render();
}

fn start(name: &str) {
    match spawn_detached(&["run", name], &vm_dir(name).join("run.log"), &[]) {
        Ok(()) => mark(name, Op::Start),
        Err(e) => {
            alert(t("启动失败", "Could not start", "起動できませんでした"), &e.to_string(), &["OK"], None, true);
        }
    }
    render();
}

fn stop(name: &str) {
    let text = t(
        "「关机」请求虚拟机里的系统关机（macOS 会在虚拟机里弹确认框）。「强制关闭」等于拔电源，没保存的东西会丢。",
        "Shut Down asks the guest system to shut down (macOS shows its confirmation in the guest). Force Off is pulling the plug: unsaved work is lost.",
        "「シャットダウン」は仮想マシン内のシステムにシャットダウンを求めます（macOS は仮想マシン内で確認を表示します）。「強制終了」は電源を抜くのと同じで、保存していない内容は失われます。",
    );
    let title = pick(format!("停止「{name}」？"), format!("Stop “{name}”?"), format!("「{name}」を停止しますか？"));
    match alert(&title, text, &[t("关机", "Shut Down", "シャットダウン"), t("强制关闭", "Force Off", "強制終了"), t("取消", "Cancel", "キャンセル")], None, false) {
        0 => ask(name, "stop", Op::Stop),
        1 => ask(name, "kill", Op::Kill),
        _ => render(),
    }
}

fn delete(name: &str) {
    let title = pick(format!("删除「{name}」？"), format!("Delete “{name}”?"), format!("「{name}」を削除しますか？"));
    let text = t("它的磁盘和所有文件都会删掉，不能恢复。", "Its disk and all its files are removed. This cannot be undone.", "ディスクとすべてのファイルが削除されます。元に戻せません。");
    if alert(&title, text, &[t("取消", "Cancel", "キャンセル"), t("删除", "Delete", "削除")], None, true) == 1 {
        // still running (a Windows install in progress): off first; its `create` sees the
        // directory gone and stops
        if ctl_request(name, "kill").is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if let Err(e) = crate::vms::remove_vm_dir(name) {
            alert(t("删除失败", "Could not delete", "削除できませんでした"), &e.to_string(), &["OK"], None, true);
        }
    }
    render();
}


// ---- New Virtual Machine: the wizard --------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Os {
    Mac,
    Windows,
    Linux,
    FreeBsd,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Os,
    Image,
    Settings,
    /// not a step of New Virtual Machine: the same window as a stopped VM's settings (`edit_vm`)
    Edit,
    /// nor this: a stopped VM's snapshots, and cloning it (`snapshots_vm`)
    Snapshots,
}

/// The wizard's state while it is open (Ui.wizard). It has a window of its own (user
/// 2026-11-11), so the list behind it keeps refreshing. Text fields are read into the strings
/// before any re-render of it (`save_fields`).
pub struct Wizard {
    window: Retained<NSWindow>,
    step: Step,
    os: Os,
    image: Option<PathBuf>,
    virtio: Option<PathBuf>,
    name: String,
    cpus: String,
    mem: String,
    disk: String,
    bridged: bool,
    /// Windows: install by itself with the account below; off = the user installs in the Console
    unattended: bool,
    user: String,
    password: String,
    note: String,
    fields: Vec<(&'static str, Retained<NSTextField>)>,
    /// Step::Edit: the VM, its display size, its disk's size now, and the installer to plug in
    /// (Some(None) = eject)
    edit: String,
    w: String,
    h: String,
    disk_now: u64,
    iso: Option<Option<PathBuf>>,
    /// Windows on bhyve: Direct3D on the Mac's GPU (vm.json "gpu3d"); `gpu3d_was`: as the VM has it
    gpu3d: bool,
    gpu3d_was: bool,
    /// Linux: Rosetta for x86-64 programs (vm.json "rosetta")
    rosetta: bool,
    /// start at login (vm.json "autostart")
    autostart: bool,
    /// a Virtualization.framework guest's sound plays on this Mac (vm.json "host_sound")
    host_sound: bool,
    /// Step::Snapshots: the next snapshot's label, the clone's name
    label: String,
    clone: String,
    /// Step::Image: the installers listed, to notice a download that has arrived
    listed: Vec<PathBuf>,
}

fn wiz<R>(f: impl FnOnce(&mut Wizard) -> R) -> Option<R> {
    with(|u| u.wizard.as_mut().map(f))
}

/// New Virtual Machine…: the wizard, in a window of its own.
fn new_vm() {
    // open already: bring it forward
    if let Some(w) = wiz(|w| w.window.clone()) {
        w.makeKeyAndOrderFront(None);
        return;
    }
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm()),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(ui::MAIN_WIDTH, 400.0)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&ns(t("新建虚拟机", "New Virtual Machine", "新規仮想マシン")));
    ui::own_window(&window);
    let user: String = macrdp::account::mac_user().chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).take(20).collect();
    with(|u| {
        u.wizard = Some(Wizard {
            window: window.clone(),
            step: Step::Os,
            os: Os::Mac,
            image: None,
            virtio: None,
            name: String::new(),
            cpus: String::new(),
            mem: String::new(),
            disk: String::new(),
            bridged: true,
            unattended: false,
            user: if user.is_empty() { "win".into() } else { user },
            password: String::new(),
            note: String::new(),
            fields: Vec::new(),
            edit: String::new(),
            w: String::new(),
            h: String::new(),
            disk_now: 0,
            iso: None,
            gpu3d: false,
            gpu3d_was: false,
            rosetta: false,
            autostart: false,
            host_sound: false,
            label: String::new(),
            clone: String::new(),
            listed: Vec::new(),
        })
    });
    render_wizard();
    window.center();
    window.makeKeyAndOrderFront(None);
}

/// Edit…: a VM's settings, in the wizard's window (one of the two at a time). To change while
/// it is stopped, to look at while it runs (`step_edit`).
fn edit_vm(name: &str) {
    if wiz(|_| ()).is_some() {
        close_wizard();
    }
    let Some(c) = std::fs::read(vm_dir(name).join("vm.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return };
    new_vm();
    let disk_now = std::fs::metadata(vm_dir(name).join("disk.img")).map(|m| m.len() >> 30).unwrap_or(0);
    let window = wiz(|w| {
        w.step = Step::Edit;
        w.edit = name.to_string();
        w.os = match str_of(&c, "os") {
            Some("macos") => Os::Mac,
            Some("windows") => Os::Windows,
            Some("freebsd") => Os::FreeBsd,
            _ => Os::Linux,
        };
        w.cpus = num_of(&c, "cpus").to_string();
        w.mem = num_of(&c, "mem_gb").to_string();
        w.w = num_of(&c, "w").to_string();
        w.h = num_of(&c, "h").to_string();
        w.disk = disk_now.to_string();
        w.disk_now = disk_now;
        w.bridged = str_of(&c, "net").is_some();
        w.image = str_of(&c, "iso").map(PathBuf::from);
        let on = |k: &str| c.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        (w.gpu3d, w.gpu3d_was, w.rosetta, w.autostart) = (on("gpu3d"), on("gpu3d"), on("rosetta"), on("autostart"));
        w.host_sound = on("host_sound");
        w.window.clone()
    });
    if let Some(window) = window {
        window.setTitle(&ns(&pick(format!("编辑「{name}」"), format!("Edit “{name}”"), format!("「{name}」を編集"))));
    }
    render_wizard();
}

/// Snapshots and Clone…: a stopped VM's snapshots, in the wizard's window.
fn snapshots_vm(name: &str) {
    if wiz(|_| ()).is_some() {
        close_wizard();
    }
    new_vm();
    let window = wiz(|w| {
        w.step = Step::Snapshots;
        w.edit = name.to_string();
        w.clone = (2..).map(|i| format!("{name}-{i}")).find(|n| !vm_dir(n).exists()).unwrap_or_default();
        w.window.clone()
    });
    if let Some(window) = window {
        window.setTitle(&ns(&pick(format!("「{name}」的快照和克隆"), format!("Snapshots and Clone of “{name}”"), format!("「{name}」のスナップショットとクローン"))));
    }
    render_wizard();
}

/// A VM's snapshots, oldest first: (id, label, taken). They are folders in the VM's
/// (vm/src/snap.rs: snapshots/ID/meta.json).
fn snapshots_of(name: &str) -> Vec<(String, String, u64)> {
    let mut v: Vec<(String, String, u64)> = std::fs::read_dir(vm_dir(name).join("snapshots"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path().join("meta.json")).ok()?).ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), str_of(&m, "label").unwrap_or("").to_string(), num_of(&m, "taken")))
        })
        .collect();
    v.sort();
    v
}

/// "2026-11-12 15:30" in this Mac's time.
fn when(secs: u64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

/// Run one of the VM program's snapshot commands on the wizard's VM; what went wrong is the
/// window's note.
fn snap_do(args: &[&str]) {
    save_fields();
    let r = vm_cmd(args);
    wiz(|w| match r {
        Ok(_) => {
            w.note.clear();
            w.label.clear();
        }
        Err(e) => w.note = e,
    });
    render_wizard();
}

fn step_snapshots(root_stack: &NSStackView, width: f64) {
    let Some((name, label_, clone, note)) = wiz(|w| (w.edit.clone(), w.label.clone(), w.clone.clone(), w.note.clone())) else { return };
    let list = snapshots_of(&name);
    let mut rows: Vec<Retained<NSView>> = list
        .iter()
        .rev()
        .map(|(id, label_, taken)| {
            let title = if label_.is_empty() { when(*taken) } else { label_.clone() };
            let sub = if label_.is_empty() { None } else { Some(when(*taken)) };
            let (n, i, shown) = (name.clone(), id.clone(), title.clone());
            let restore = button(t("恢复…", "Restore…", "復元…"), move || {
                let q = pick(format!("把「{n}」恢复到「{shown}」？"), format!("Restore “{n}” to “{shown}”?"), format!("「{n}」を「{shown}」に復元しますか？"));
                let text = t(
                    "虚拟机会回到拍这个快照时的样子，之后的改动都会丢。想留着现在的样子，先拍一个快照。",
                    "The machine goes back to what it was when this snapshot was taken; everything since is lost. To keep what it is now, take a snapshot first.",
                    "仮想マシンはこのスナップショットを撮った時点の状態に戻り、それ以降の変更はすべて失われます。今の状態を残したい場合は、先にスナップショットを撮ってください。",
                );
                if alert(&q, text, &[t("取消", "Cancel", "キャンセル"), t("恢复", "Restore", "復元")], None, true) == 1 {
                    snap_do(&["restore", &n, &i]);
                }
            });
            let (n, i, shown) = (name.clone(), id.clone(), title.clone());
            let del = button(t("删除…", "Delete…", "削除…"), move || {
                let q = pick(format!("删除快照「{shown}」？"), format!("Delete the snapshot “{shown}”?"), format!("スナップショット「{shown}」を削除しますか？"));
                if alert(&q, t("删掉后不能恢复。虚拟机现在的样子不受影响。", "It cannot be brought back. The machine as it is now is not touched.", "削除すると元に戻せません。仮想マシンの現在の状態には影響しません。"), &[t("取消", "Cancel", "キャンセル"), t("删除", "Delete", "削除")], None, true) == 1 {
                    snap_do(&["snapshot-rm", &n, &i]);
                }
            });
            let acc = hstack(&[&*restore, &*del], 8.0);
            row(Some(("camera.fill", NSColor::systemBlueColor())), &title, sub.as_deref(), Some(&acc))
        })
        .collect();
    let n = name.clone();
    let take = button(t("拍快照", "Take Snapshot", "スナップショットを撮る"), move || {
        save_fields();
        let label_ = wiz(|w| w.label.clone()).unwrap_or_default();
        snap_do(&["snapshot", &n, &label_]);
    });
    let acc = hstack(&[&*text_field("label", &label_, 200.0, false), &*take], 8.0);
    rows.push(row(Some(("plus.circle.fill", NSColor::systemGreenColor())), t("新快照", "New Snapshot", "新しいスナップショット"), Some(t("名字可以不填", "A name is optional", "名前は省略できます")), Some(&acc)));
    section(
        root_stack,
        t("快照", "SNAPSHOTS", "スナップショット"),
        &rows,
        Some(t(
            "快照把停着的虚拟机原样留一份：磁盘、固件设置、TPM。在 APFS 上不额外占空间，之后改动了多少才占多少。删除虚拟机时快照一起删。",
            "A snapshot keeps a stopped machine as it is: its disk, firmware settings and TPM. On APFS it takes no room of its own, only what changes afterwards. Deleting the machine deletes its snapshots.",
            "スナップショットは、停止中の仮想マシンをそのまま残します：ディスク、ファームウェア設定、TPM。APFS 上では追加の容量を使わず、そのあと変更した分だけ使います。仮想マシンを削除するとスナップショットも削除されます。",
        )),
    );
    let n = name.clone();
    let go = button(t("克隆", "Clone", "クローン"), move || {
        save_fields();
        let new = wiz(|w| w.clone.clone()).unwrap_or_default();
        match vm_cmd(&["clone", &n, &new]) {
            // the new machine is in the list behind this window
            Ok(_) => close_wizard(),
            Err(e) => {
                wiz(|w| w.note = e);
                render_wizard();
            }
        }
    });
    let acc = hstack(&[&*text_field("clone", &clone, 160.0, false), &*go], 8.0);
    section(
        root_stack,
        t("克隆", "CLONE", "クローン"),
        &[row(Some(("plus.square.on.square", NSColor::systemOrangeColor())), t("新虚拟机的名称", "The New Machine's Name", "新しい仮想マシンの名前"), Some(t("字母、数字、- 和 _", "Letters, digits, - and _", "英字、数字、- と _")), Some(&acc))],
        Some(t(
            "克隆是另一台独立的虚拟机：磁盘内容相同，网卡地址是新的。系统里的电脑名和账号还和原来一样，需要的话在克隆里改。",
            "A clone is a machine of its own: the same disk contents, a new network address. The computer name and the accounts inside are still the original's: change them in the clone if that matters.",
            "クローンは独立した別の仮想マシンです：ディスクの内容は同じで、ネットワークアドレスは新しくなります。システム内のコンピュータ名とアカウントは元のままなので、必要ならクローンで変更してください。",
        )),
    );
    if !note.is_empty() {
        root_stack.addArrangedSubview(&wrapping(&note, 13.0, &NSColor::systemRedColor(), width - 40.0));
    }
    ui::buttons_right(root_stack, None, &[button(t("完成", "Done", "完了"), close_wizard)]);
}

fn step_edit(root_stack: &NSStackView, width: f64) {
    let Some((name, os, cpus, mem, disk, disk_now, w_, h_, bridged, image, iso, note)) = wiz(|w| {
        (w.edit.clone(), w.os, w.cpus.clone(), w.mem.clone(), w.disk.clone(), w.disk_now, w.w.clone(), w.h.clone(), w.bridged, w.image.clone(), w.iso.clone(), w.note.clone())
    }) else {
        return;
    };
    let bhyve = std::fs::read(vm_dir(&name).join("vm.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).is_some_and(|c| str_of(&c, "engine") == Some("bhyve"));
    let (gpu3d, rosetta, autostart) = wiz(|w| (w.gpu3d, w.rosetta, w.autostart)).unwrap_or_default();
    let host_sound = wiz(|w| w.host_sound).unwrap_or_default();
    let net = switch(bridged, |on| {
        wiz(|w| w.bridged = on);
    });
    let size = hstack(&[&*text_field("w", &w_, 60.0, false), &*label("×", 13.0, unsafe { NSFontWeightRegular }, &NSColor::secondaryLabelColor()), &*text_field("h", &h_, 60.0, false)], 6.0);
    let mut rows = vec![
        row(None, t("CPU 核数", "CPUs", "CPU コア数"), None, Some(&text_field("cpus", &cpus, 60.0, false))),
        row(None, t("内存（GB）", "Memory (GB)", "メモリ（GB）"), None, Some(&text_field("mem", &mem, 60.0, false))),
        row(
            None,
            t("磁盘（GB）", "Disk (GB)", "ディスク（GB）"),
            Some(&pick(format!("现在 {disk_now} GB；只能调大，调大后要在系统里自己扩展分区"), format!("{disk_now} GB now; it only grows, and the system has to extend its partition itself"), format!("現在 {disk_now} GB。大きくすることしかできず、大きくしたらシステム内で自分でパーティションを拡張する必要があります"))),
            Some(&text_field("disk", &disk, 60.0, false)),
        ),
        row(
            None,
            t("屏幕", "Display", "ディスプレイ"),
            Some(if bhyve { t("宽 × 高，最大 1920 × 1200", "Width × height, 1920 × 1200 at most", "幅 × 高さ、最大 1920 × 1200") } else { t("宽 × 高", "Width × height", "幅 × 高さ") }),
            Some(&size),
        ),
        row(
            None,
            t("桥接到局域网", "Bridged to the LAN", "LAN にブリッジ"),
            Some(t("虚拟机在局域网上有自己的地址，别的电脑能直接连", "The VM gets its own LAN address; other computers reach it directly", "仮想マシンが LAN 上に自分のアドレスを持ち、ほかのコンピュータから直接接続できます")),
            Some(&net),
        ),
    ];
    if os != Os::Mac {
        // what will be plugged in at the next start
        let now = match &iso {
            Some(x) => x.clone(),
            None => image.clone(),
        };
        let title = now.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| t("没有插安装盘", "No installer attached", "インストーラなし").to_string());
        let choose = button(t("选择…", "Choose…", "選択…"), || {
            save_fields();
            if let Some(p) = choose_file(t("选一个安装盘（.iso）", "Choose an installer (.iso)", "インストーラ（.iso）を選択")) {
                wiz(|w| w.iso = Some(Some(p)));
            }
            render_wizard();
        });
        let eject = button(t("弹出", "Eject", "取り出す"), || {
            save_fields();
            wiz(|w| w.iso = Some(None));
            render_wizard();
        });
        eject.setEnabled(now.is_some());
        let acc = hstack(&[&*choose, &*eject], 8.0);
        rows.push(row(None, t("安装盘", "Installer", "インストーラ"), Some(&title), Some(&acc)));
    }
    rows.push(row(
        None,
        t("登录后自动启动", "Start at Login", "ログイン時に起動"),
        Some(t("登录这台 Mac 后这台虚拟机自己启动（每次登录一次）", "The VM starts by itself after you log in to this Mac (once per login)", "このMacにログインすると、この仮想マシンが自動的に起動します（ログインごとに1回）")),
        Some(&switch(autostart, |on| {
            wiz(|w| w.autostart = on);
        })),
    ));
    if !bhyve && os != Os::Windows {
        rows.push(row(
            None,
            t("在这台 Mac 上播放声音", "Play Sound on This Mac", "このMacでサウンドを再生"),
            Some(t("虚拟机播放的声音从这台 Mac 出来，窗口关着时也是", "What the VM plays is heard on this Mac, also while its window is closed", "仮想マシンのサウンドをこのMacで再生します（ウインドウを閉じていても再生されます）")),
            Some(&switch(host_sound, |on| {
                wiz(|w| w.host_sound = on);
            })),
        ));
    }
    if os == Os::Windows && bhyve && (gpu3d_ok() || gpu3d) {
        rows.push(row(
            None,
            t("3D 加速", "3D Acceleration", "3D アクセラレーション"),
            Some(t("Direct3D 11，由 Mac 的显卡来画；分辨率跟着控制台窗口的大小变", "Direct3D 11 on the Mac's GPU; the resolution follows the console window's size", "Direct3D 11、Macの GPU で描画します。解像度はコンソールウインドウのサイズに合わせて変わります")),
            Some(&switch(gpu3d, |on| {
                wiz(|w| w.gpu3d = on);
            })),
        ));
    }
    if os == Os::Linux && !bhyve && (rosetta_ok() || rosetta) {
        let sw = switch(rosetta, |on| {
            save_fields();
            wiz(|w| w.rosetta = on);
            render_wizard();
        });
        let cp = button(t("拷贝命令", "Copy Command", "コマンドをコピー"), || copy(ROSETTA_GUEST.into()));
        cp.setEnabled(rosetta);
        let acc = hstack(&[&*cp, &*sw], 8.0);
        rows.push(row(
            None,
            "Rosetta",
            Some(t("虚拟机里能跑 x86-64 的 Linux 程序；那条命令在虚拟机里运行一次", "x86-64 Linux programs run in the VM. Run the command in the VM once", "仮想マシンで x86-64 の Linux プログラムを実行できます。そのコマンドを仮想マシン内で一度実行してください")),
            Some(&acc),
        ));
    }
    // running: the same page to look at, nothing in it to change
    let running = ctl_request(&name, "info").is_ok();
    let foot = if running {
        t("虚拟机正在运行，这里只能查看。要修改，先停止它。", "The VM is running: its settings are shown, not changed. Stop it to change them.", "仮想マシンが実行中のため、設定は表示のみです。変更するには先に停止してください。")
    } else {
        t("下次启动时生效。", "Takes effect at the next start.", "次回の起動時に反映されます。")
    };
    section(root_stack, t("设置", "SETTINGS", "設定"), &rows, Some(foot));
    if running {
        look_only(root_stack);
        return ui::buttons_right(root_stack, None, &[ui::primary(t("完成", "Done", "完了"), close_wizard)]);
    }
    if !note.is_empty() {
        root_stack.addArrangedSubview(&wrapping(&note, 13.0, &NSColor::systemRedColor(), width - 40.0));
    }
    ui::buttons_right(root_stack, None, &[button(t("取消", "Cancel", "キャンセル"), close_wizard), ui::primary(t("保存", "Save", "保存"), save_vm)]);
}

/// Every control under `v` that changes something is switched off: buttons, switches, and the
/// text fields one types in (labels are text fields too, and stay as they are).
fn look_only(v: &NSView) {
    if let Some(f) = v.downcast_ref::<NSTextField>() {
        if f.isEditable() {
            f.setEnabled(false);
        }
    } else if let Some(c) = v.downcast_ref::<objc2_app_kit::NSControl>() {
        c.setEnabled(false);
    }
    for sub in v.subviews().iter() {
        look_only(&sub);
    }
}

fn save_vm() {
    save_fields();
    let Some((name, cpus, mem, disk, disk_now, w_, h_, bridged, iso)) = wiz(|w| (w.edit.clone(), w.cpus.clone(), w.mem.clone(), w.disk.clone(), w.disk_now, w.w.clone(), w.h.clone(), w.bridged, w.iso.clone())) else {
        return;
    };
    let host_cpus = std::thread::available_parallelism().map(|n| n.get() as u64).unwrap_or(4);
    let s = |zh_: &'static str, en: &'static str, ja: &'static str| t(zh_, en, ja).to_string();
    let problem = match (cpus.parse::<u64>(), mem.parse::<u64>(), disk.parse::<u64>(), w_.parse::<u64>(), h_.parse::<u64>()) {
        (Ok(c), ..) if !(1..=host_cpus).contains(&c) => Some(pick(format!("CPU 核数要在 1 到 {host_cpus} 之间。"), format!("CPUs: 1 to {host_cpus}."), format!("CPU コア数は 1〜{host_cpus} にしてください。"))),
        (_, Ok(m), ..) if !(1..=512).contains(&m) => Some(s("内存至少 1 GB。", "Memory: 1 GB at least.", "メモリは 1 GB 以上にしてください。")),
        (_, _, Ok(d), ..) if d < disk_now || d > 8192 => Some(s("磁盘只能调大。", "The disk can only grow.", "ディスクは大きくすることしかできません。")),
        (_, _, _, Ok(w), Ok(h)) if !(640..=7680).contains(&w) || !(480..=4320).contains(&h) => Some(s("屏幕至少 640 × 480。", "Display: 640 × 480 at least.", "ディスプレイは 640 × 480 以上にしてください。")),
        (Ok(_), Ok(_), Ok(_), Ok(_), Ok(_)) => None,
        _ => Some(s("每一项都要填数字。", "Every field takes a number.", "すべての項目に数字を入力してください。")),
    };
    // running meanwhile (started from elsewhere)?
    let problem = problem.or_else(|| ctl_request(&name, "info").is_ok().then(|| s("虚拟机正在运行：先停止它。", "The VM is running: stop it first.", "仮想マシンが実行中です：先に停止してください。")));
    if let Some(p) = problem {
        wiz(|w| w.note = p);
        return render_wizard();
    }
    let (c, m, d, w, h) = (cpus.parse::<u64>().unwrap(), mem.parse::<u64>().unwrap(), disk.parse::<u64>().unwrap(), w_.parse::<u64>().unwrap(), h_.parse::<u64>().unwrap());
    let (gpu3d, gpu3d_was, rosetta, autostart) = wiz(|w| (w.gpu3d, w.gpu3d_was, w.rosetta, w.autostart)).unwrap_or_default();
    let host_sound = wiz(|w| w.host_sound).unwrap_or_default();
    if gpu3d != gpu3d_was {
        // the VM program does it: with the adapter goes a CD with the guest's driver
        if let Err(e) = vm_cmd(&["gpu3d", &name, if gpu3d { "on" } else { "off" }]) {
            wiz(|w| w.note = e);
            return render_wizard();
        }
    }
    if d > disk_now {
        // a sparse file: longer costs nothing until the guest writes there
        let grown = std::fs::OpenOptions::new().write(true).open(vm_dir(&name).join("disk.img")).and_then(|f| f.set_len(d << 30));
        if let Err(e) = grown {
            wiz(|w| w.note = e.to_string());
            return render_wizard();
        }
    }
    edit(&name, |j| {
        j.insert("cpus".into(), c.into());
        j.insert("mem_gb".into(), m.into());
        j.insert("w".into(), w.into());
        j.insert("h".into(), h.into());
        if bridged {
            if !j.contains_key("net") {
                j.insert("net".into(), "bridged".into());
            }
        } else {
            j.remove("net");
        }
        match &iso {
            Some(Some(p)) => {
                j.insert("iso".into(), p.to_string_lossy().into_owned().into());
            }
            Some(None) => {
                j.remove("iso");
            }
            None => {}
        }
        for (k, on) in [("rosetta", rosetta), ("autostart", autostart), ("host_sound", host_sound)] {
            if on {
                j.insert(k.into(), true.into());
            } else {
                j.remove(k);
            }
        }
    });
    close_wizard();
    if gpu3d && !gpu3d_was {
        // the adapter is there from the next start; its driver is the one thing left to the user
        alert(
            t("3D 加速：还差装一次驱动", "3D acceleration: the driver, once", "3D アクセラレーション：あとはドライバのインストールだけ"),
            t(
                "启动这台虚拟机，在 Windows 的「此电脑」里打开光盘 HMGPU3D，右键 install.cmd →「以管理员身份运行」。装好后画面会闪一下，之后就是 3D 加速的了。装驱动之前 Windows 照常用原来的显示方式。",
                "Start the machine; in Windows open the CD HMGPU3D in This PC, right-click install.cmd and choose Run as administrator. The screen blinks once and is 3D accelerated from then on. Until the driver is in, Windows shows its picture as before.",
                "この仮想マシンを起動し、Windows の「PC」で CD「HMGPU3D」を開いて、install.cmd を右クリックし「管理者として実行」を選んでください。インストールすると画面が一度点滅し、以後は 3D アクセラレーションが有効になります。ドライバを入れるまでは、Windows は今までどおりの表示方式で動きます。",
            ),
            &[t("好", "OK", "OK")],
            None,
            false,
        );
    }
}

/// Rebuild the wizard's window for its current step.
fn render_wizard() {
    let Some(window) = wiz(|w| w.window.clone()) else { return };
    let root = ui::vstack(&[], 12.0);
    root.setEdgeInsets(NSEdgeInsets { top: 16.0, left: 20.0, bottom: 16.0, right: 20.0 });
    root.setDistribution(NSStackViewDistribution::Fill);
    ui::own_bind(|| wizard_page(&root, ui::MAIN_WIDTH));
    ui::set_content(&window, &root, ui::MAIN_WIDTH);
}

/// Cancel, or Create went off: close the wizard's window (which ends the wizard: `wizard_closed`).
pub fn close_wizard() {
    if let Some(w) = wiz(|w| w.window.clone()) {
        w.close();
    }
}

/// The wizard's window is closing (its close button, or `close_wizard`): forget the wizard and
/// show the list as it is now (a VM just created is in it).
pub fn wizard_closed() {
    if with(|u| u.wizard.take()).is_some() {
        ui::own_clear();
        render();
    }
}

fn go_step(step: Step) {
    save_fields();
    wiz(|w| {
        w.step = step;
        w.note.clear();
    });
    render_wizard();
}

fn save_fields() {
    wiz(|w| {
        for (k, f) in &w.fields {
            let v = f.stringValue().to_string();
            match *k {
                "name" => w.name = v.trim().to_string(),
                "cpus" => w.cpus = v.trim().to_string(),
                "mem" => w.mem = v.trim().to_string(),
                "disk" => w.disk = v.trim().to_string(),
                "w" => w.w = v.trim().to_string(),
                "h" => w.h = v.trim().to_string(),
                "user" => w.user = v.trim().to_string(),
                "label" => w.label = v.trim().to_string(),
                "clone" => w.clone = v.trim().to_string(),
                "password" => w.password = v,
                _ => {}
            }
        }
    });
}

fn os_name(os: Os) -> &'static str {
    match os {
        Os::Mac => "macOS",
        Os::Windows => "Windows",
        Os::Linux => "Linux",
        Os::FreeBsd => "FreeBSD",
    }
}

fn wizard_page(root_stack: &NSStackView, width: f64) {
    let Some((step, os)) = wiz(|w| {
        w.fields.clear();
        (w.step, w.os)
    }) else {
        return;
    };
    if step == Step::Edit {
        return step_edit(root_stack, width);
    }
    if step == Step::Snapshots {
        return step_snapshots(root_stack, width);
    }
    let (n, what) = match step {
        Step::Edit | Step::Snapshots => unreachable!(),
        Step::Os => (1, t("选择系统", "Choose the system", "システムを選択")),
        Step::Image => (2, t("选择安装映像", "Choose the installer", "インストーラを選択")),
        Step::Settings => (3, t("设置", "Settings", "設定")),
    };
    let title = pick(format!("新建虚拟机 · 第 {n} 步，共 3 步：{what}"), format!("New Virtual Machine · step {n} of 3: {what}"), format!("新規仮想マシン · ステップ {n}/3：{what}"));
    let h = label(&title, 15.0, unsafe { NSFontWeightMedium }, &NSColor::labelColor());
    root_stack.addArrangedSubview(&h);
    match step {
        Step::Os => step_os(root_stack),
        Step::Image => step_image(root_stack, os, width),
        Step::Settings => step_settings(root_stack, os, width),
        Step::Edit | Step::Snapshots => {}
    }
}

fn step_os(root_stack: &NSStackView) {
    let choose = |os: Os| {
        move || {
            wiz(|w| {
                if w.os != os {
                    // another system: its own defaults and image
                    w.image = None;
                    w.name.clear();
                    w.cpus.clear();
                    w.mem.clear();
                    w.disk.clear();
                }
                w.os = os;
            });
            go_step(Step::Image);
        }
    };
    let rows = vec![
        row(
            Some(("apple.logo", NSColor::systemGrayColor())),
            "macOS",
            Some(t("用 .ipsw 恢复映像全自动安装，10–20 分钟", "Installs by itself from a .ipsw restore image, 10–20 minutes", ".ipsw 復元イメージから全自動でインストール、10〜20分")),
            Some(&button(t("选择", "Choose", "選択"), choose(Os::Mac))),
        ),
        row(
            Some(("os.windows", NSColor::systemBlueColor())),
            "Windows 11 / 10",
            Some(t(
                "用微软的 ARM64 .iso，在「控制台」里安装，或者无人值守装到桌面",
                "From Microsoft's ARM64 .iso: install in the Console, or unattended to the desktop",
                "Microsoft の ARM64 .iso から：「コンソール」でインストール、または無人でデスクトップまでインストール",
            )),
            Some(&button(t("选择", "Choose", "選択"), choose(Os::Windows))),
        ),
        row(
            Some(("os.linux", NSColor::systemOrangeColor())),
            "Linux",
            Some(t("从 arm64 安装盘 .iso 启动，在「控制台」里安装", "Boots an arm64 installer .iso: install it in the Console", "arm64 インストーラの .iso から起動し、「コンソール」でインストール")),
            Some(&button(t("选择", "Choose", "選択"), choose(Os::Linux))),
        ),
    ];
    let mut rows = rows;
    // FreeBSD runs on the bhyve engine only
    if bhyve_ok() {
        rows.push(row(
            Some(("os.freebsd", NSColor::systemRedColor())),
            "FreeBSD",
            Some(t("从 arm64 安装盘 .iso 启动，在「控制台」里安装（跑在 bhyve 上）", "Boots an arm64 installer .iso: install it in the Console (runs on bhyve)", "arm64 インストーラの .iso から起動し、「コンソール」でインストール（bhyve で動作）")),
            Some(&button(t("选择", "Choose", "選択"), choose(Os::FreeBsd))),
        ));
    }
    section(root_stack, t("系统", "SYSTEM", "システム"), &rows, None);
    ui::buttons_right(root_stack, None, &[button(t("取消", "Cancel", "キャンセル"), close_wizard)]);
}

/// Folders looked in for installers: hyperMAC's iso folders and Downloads.
fn image_dirs() -> Vec<PathBuf> {
    // the storage folder's iso/ (vms.rs `storage`), the state folder's from before that setting
    let mut dirs = vec![storage().join("iso"), ui::state().join("iso")];
    // an older setup: vms is a link to another disk, its iso folder beside them
    if let Some(p) = std::fs::canonicalize(guests_dir()).ok().and_then(|v| v.parent().map(|p| p.join("iso"))) {
        dirs.push(p);
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Downloads"));
    }
    let mut seen = Vec::new();
    dirs.retain(|d| {
        let c = std::fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        if seen.contains(&c) {
            false
        } else {
            seen.push(c);
            true
        }
    });
    dirs
}

fn files_in(dirs: &[PathBuf], keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = dirs
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()))
        .filter(|p| p.is_file() && p.file_name().is_some_and(|n| keep(&n.to_string_lossy().to_lowercase())))
        .collect();
    v.sort();
    v
}

/// Where Microsoft gives out the Windows 11 ARM64 ISO.
const WINDOWS_PAGE: &str = "https://www.microsoft.com/software-download/windows11arm64";

/// The window's timer: the wizard is at "choose the installer" and a file has come (a download
/// finished) or gone: show the list as it is now.
pub fn wizard_tick() {
    let Some((os, listed)) = wiz(|w| (w.step == Step::Image).then(|| (w.os, w.listed.clone()))).flatten() else { return };
    if candidates(os) != listed {
        render_wizard();
    }
}

/// The installers for `os` the folders hold.
fn candidates(os: Os) -> Vec<PathBuf> {
    files_in(&image_dirs(), |n| match os {
        Os::Mac => n.ends_with(".ipsw"),
        Os::Windows => n.ends_with(".iso") && n.contains("win") && !n.contains("virtio"),
        Os::Linux => n.ends_with(".iso") && !n.contains("win") && !n.contains("freebsd"),
        Os::FreeBsd => n.ends_with(".iso") && n.contains("freebsd"),
    })
}

fn virtio_candidates() -> Vec<PathBuf> {
    files_in(&image_dirs(), |n| n.starts_with("virtio-win") && n.ends_with(".iso"))
}

fn size_text(p: &std::path::Path) -> String {
    let b = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    format!("{:.1} GB", b as f64 / 1e9)
}

fn step_image(root_stack: &NSStackView, os: Os, width: f64) {
    let pick = |p: PathBuf| {
        move || {
            wiz(|w| w.image = Some(p.clone()));
            go_step(Step::Settings);
        }
    };
    let list = candidates(os);
    wiz(|w| w.listed = list.clone());
    let rows: Vec<Retained<NSView>> = list
        .iter()
        .map(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let sub = format!("{} · {}", p.parent().map(|d| d.display().to_string()).unwrap_or_default(), size_text(p));
            row(None, &name, Some(&sub), Some(&button(t("用这个", "Use This", "これを使う"), pick(p.clone()))))
        })
        .collect();
    let mut rows = rows;
    if os == Os::Mac {
        // no file needed: `create --ipsw latest` asks Apple and downloads it (vm/src/vm.rs)
        rows.insert(
            0,
            row(
                Some(("arrow.down.circle.fill", NSColor::systemBlueColor())),
                t("从苹果下载最新的 macOS", "Download the newest macOS from Apple", "Apple から最新の macOS をダウンロード"),
                Some(t("这台 Mac 能跑的最新版，20 多 GB，存到存储位置的 iso 文件夹", "The newest this Mac can run, over 20 GB, kept in the storage folder's iso", "このMacで動く最新版、20 GB 以上。保存場所の iso フォルダに保存されます")),
                Some(&button(t("用这个", "Use This", "これを使う"), pick(PathBuf::from("latest")))),
            ),
        );
    }
    if os == Os::Windows {
        // Microsoft's page hands the ISO to a person in a browser (it asks for the language
        // and checks that it is one); the file lands in Downloads, where this list looks
        rows.push(row(
            Some(("arrow.down.circle.fill", NSColor::systemBlueColor())),
            t("从微软下载 Windows 11 ARM64", "Get Windows 11 ARM64 from Microsoft", "Microsoft から Windows 11 ARM64 を入手"),
            Some(t(
                "打开微软的下载页（约 5 GB）。下到「下载」文件夹后会自己出现在这里",
                "Opens Microsoft's page. The ISO (about 5 GB) shows up here once it is in Downloads",
                "Microsoft のダウンロードページを開きます（約 5 GB）。「ダウンロード」フォルダに入ると、自動的にここに表示されます",
            )),
            Some(&button(t("打开网页", "Open the Page", "ページを開く"), || {
                let _ = std::process::Command::new("/usr/bin/open").arg(WINDOWS_PAGE).status();
            })),
        ));
    }
    let hint = match os {
        Os::Mac => t(
            "也可以用自己的恢复映像（.ipsw，ipsw.me 上有各个版本）；版本不能比这台 Mac 新。",
            "Or use a restore image of your own (.ipsw; ipsw.me has every version); not newer than this Mac's macOS.",
            "自分の復元イメージ（.ipsw。ipsw.me に各バージョンがあります）も使えます。このMacより新しいバージョンは使えません。",
        ),
        Os::Windows => t(
            "在微软官网下载「Windows 11 ARM64」的 ISO（任何语言都行，装好的系统用 ISO 的语言）。Windows 10 ARM64 的 ISO 也能装。",
            "Download Microsoft's “Windows 11 ARM64” ISO (any language: the system gets the ISO's). A Windows 10 ARM64 ISO installs too.",
            "Microsoft の公式サイトで「Windows 11 ARM64」の ISO をダウンロードしてください（どの言語でも可。インストールされるシステムは ISO の言語になります）。Windows 10 ARM64 の ISO もインストールできます。",
        ),
        Os::Linux => t(
            "各发行版的 arm64（aarch64）安装盘：Fedora、Debian、Ubuntu 等。",
            "A distribution's arm64 (aarch64) installer: Fedora, Debian, Ubuntu, …",
            "各ディストリビューションの arm64（aarch64）インストーラ：Fedora、Debian、Ubuntu など。",
        ),
        Os::FreeBsd => t(
            "在 download.freebsd.org 下载 arm64 aarch64 的 disc1.iso（或 bootonly.iso）。",
            "From download.freebsd.org: the arm64 aarch64 disc1.iso (or bootonly.iso).",
            "download.freebsd.org から arm64 aarch64 の disc1.iso（または bootonly.iso）をダウンロードしてください。",
        ),
    };
    if list.is_empty() && os != Os::Mac && os != Os::Windows {
        let where_ = image_dirs().iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join("、");
        let text = macrdp::gui::pick(format!("在 {where_} 里没找到 {} 的安装映像。{hint}", os_name(os)), format!("No {} installer in {where_}. {hint}", os_name(os)), format!("{where_} に {} のインストーラが見つかりません。{hint}", os_name(os)));
        root_stack.addArrangedSubview(&wrapping(&text, 13.0, &NSColor::secondaryLabelColor(), width - 40.0));
    } else {
        section(root_stack, if list.is_empty() { t("安装映像", "INSTALLER", "インストーラ") } else { t("找到的映像", "INSTALLERS FOUND", "見つかったインストーラ") }, &rows, Some(hint));
    }
    ui::buttons_right(
        root_stack,
        Some(as_view(&button(t("上一步", "Back", "戻る"), || go_step(Step::Os)))),
        &[button(t("取消", "Cancel", "キャンセル"), close_wizard), button(t("其他文件…", "Other File…", "ほかのファイル…"), move || other_image(os))],
    );
}

fn other_image(os: Os) {
    let Some(path) = choose_file(match os {
        Os::Mac => t("选一个 macOS 恢复映像（.ipsw）", "Choose a macOS restore image (.ipsw)", "macOS の復元イメージ（.ipsw）を選択"),
        Os::Windows => t("选 Windows 11 或 10 ARM64 的 .iso", "Choose the Windows 11 or 10 ARM64 .iso", "Windows 11 または 10 ARM64 の .iso を選択"),
        Os::Linux => t("选一个 Linux arm64 安装盘（.iso）", "Choose a Linux arm64 installer (.iso)", "Linux arm64 のインストーラ（.iso）を選択"),
        Os::FreeBsd => t("选一个 FreeBSD arm64 安装盘（.iso）", "Choose a FreeBSD arm64 installer (.iso)", "FreeBSD arm64 のインストーラ（.iso）を選択"),
    }) else {
        return;
    };
    let lower = path.to_string_lossy().to_lowercase();
    let ok = if os == Os::Mac { lower.ends_with(".ipsw") } else { lower.ends_with(".iso") };
    if !ok {
        alert(
            t("不是这种映像", "Not that kind of image", "この種類のイメージではありません"),
            if os == Os::Mac { t("要 .ipsw。", "It takes .ipsw.", ".ipsw が必要です。") } else { t("要 .iso。", "It takes .iso.", ".iso が必要です。") },
            &["OK"],
            None,
            true,
        );
        return;
    }
    wiz(|w| w.image = Some(path));
    go_step(Step::Settings);
}

fn choose_file(message: &str) -> Option<PathBuf> {
    let panel = NSOpenPanel::openPanel(mtm());
    panel.setMessage(Some(&ns(message)));
    panel.setCanChooseDirectories(false);
    panel.setAllowsMultipleSelection(false);
    if panel.runModal() != 1 {
        return None;
    }
    panel.URL().and_then(|u| u.path()).map(|p| PathBuf::from(p.to_string()))
}

/// The VM program's helpers a Windows install needs (beside hypermac-vm; winsetup.rs).
fn efiprobe_ok() -> bool {
    runner().and_then(|r| r.parent().map(|d| d.join("efiprobe.efi"))).is_some_and(|p| p.exists())
}

/// The bhyve engine beside hypermac-vm (build.sh installs it): Windows runs on it, and the
/// install then needs neither wimlib nor efiprobe (vm/src/bhyve.rs).
fn bhyve_ok() -> bool {
    // beside the VM program (build.sh), or in hyperMAC.app the firmware is in Contents/Resources
    runner().and_then(|r| r.parent().map(|d| d.to_path_buf())).is_some_and(|d| {
        d.join("bhyve").exists() && (d.join("QEMU_EFI.fd").exists() || d.join("../Resources/QEMU_EFI.fd").exists())
    })
}

fn wimlib_ok() -> bool {
    ["/opt/homebrew/bin/wimlib-imagex", "/usr/local/bin/wimlib-imagex"].iter().any(|p| std::path::Path::new(p).exists())
}

fn text_field(key: &'static str, value: &str, width: f64, secure: bool) -> Retained<NSTextField> {
    let f: Retained<NSTextField> = if secure {
        let s = NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm()), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, 24.0)));
        s.setStringValue(&ns(value));
        s.into_super()
    } else {
        NSTextField::textFieldWithString(&ns(value), mtm())
    };
    fixed_size(&f, width, 24.0);
    wiz(|w| w.fields.push((key, f.clone())));
    f
}

fn step_settings(root_stack: &NSStackView, os: Os, width: f64) {
    // defaults the first time here
    // (looked up before the wizard's state is borrowed: the lookup reads the state directory
    // from the same cell, and doing it inside crashed the app at this step for Windows)
    let found_virtio = if os == Os::Windows { virtio_candidates().into_iter().next() } else { None };
    wiz(|w| {
        let (prefix, mem, disk) = match os {
            Os::Mac => ("mac", 6, 64),
            Os::Windows => ("win", 8, 64),
            Os::Linux => ("linux", 4, 32),
            Os::FreeBsd => ("freebsd", 4, 32),
        };
        if w.name.is_empty() {
            w.name = (1..).map(|i| format!("{prefix}{i}")).find(|n| !vm_dir(n).exists()).unwrap();
        }
        if w.cpus.is_empty() {
            w.cpus = "4".into();
        }
        if w.mem.is_empty() {
            w.mem = mem.to_string();
        }
        if w.disk.is_empty() {
            w.disk = disk.to_string();
        }
        if os == Os::Windows && w.virtio.as_ref().is_none_or(|p| !p.exists()) {
            w.virtio = found_virtio;
        }
    });
    let Some((image, name, cpus, mem, disk, bridged, user, password, virtio, note)) = wiz(|w| {
        (w.image.clone(), w.name.clone(), w.cpus.clone(), w.mem.clone(), w.disk.clone(), w.bridged, w.user.clone(), w.password.clone(), w.virtio.clone(), w.note.clone())
    }) else {
        return;
    };
    let image_name = image.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let image_name = if os == Os::Mac && image_name == "latest" { t("从苹果下载最新的 macOS", "The newest macOS, downloaded from Apple", "Apple からダウンロードする最新の macOS").to_string() } else { image_name };
    let net = switch(bridged, |on| {
        wiz(|w| w.bridged = on);
    });
    let mut rows = vec![
        row(None, t("名称", "Name", "名前"), Some(t("字母、数字、- 和 _", "Letters, digits, - and _", "英字、数字、- と _")), Some(&text_field("name", &name, 160.0, false))),
        row(None, t("CPU 核数", "CPUs", "CPU コア数"), None, Some(&text_field("cpus", &cpus, 60.0, false))),
        row(None, t("内存（GB）", "Memory (GB)", "メモリ（GB）"), None, Some(&text_field("mem", &mem, 60.0, false))),
        row(
            None,
            t("磁盘（GB）", "Disk (GB)", "ディスク（GB）"),
            Some(t("稀疏文件：用多少占多少", "Sparse: takes only what is used", "スパースファイル：使った分だけ容量を使います")),
            Some(&text_field("disk", &disk, 60.0, false)),
        ),
        row(
            None,
            t("桥接到局域网", "Bridged to the LAN", "LAN にブリッジ"),
            Some(t("虚拟机在局域网上有自己的地址，别的电脑能直接连", "The VM gets its own LAN address; other computers reach it directly", "仮想マシンが LAN 上に自分のアドレスを持ち、ほかのコンピュータから直接接続できます")),
            Some(&net),
        ),
        row(None, t("安装映像", "Installer", "インストーラ"), Some(&image_name), None),
    ];
    if os == Os::Mac {
        rows.push(row(None, t("安装", "Install", "インストール"), Some(t("创建后自动安装 macOS，10–20 分钟", "macOS installs by itself after Create, 10–20 minutes", "作成後に macOS が自動でインストールされます、10〜20分")), None));
    }
    if os == Os::Linux && rosetta_ok() {
        let on = wiz(|w| w.rosetta).unwrap_or(false);
        rows.push(row(
            None,
            "Rosetta",
            Some(t("虚拟机里能跑 x86-64 的 Linux 程序；装好后到「编辑…」里拷贝一条命令", "x86-64 Linux programs run in the VM; Edit… has the guest's command", "仮想マシンで x86-64 の Linux プログラムを実行できます。インストール後「編集…」でコマンドをコピーしてください")),
            Some(&switch(on, |on| {
                wiz(|w| w.rosetta = on);
            })),
        ));
    }
    if os == Os::Windows && bhyve_ok() && gpu3d_ok() {
        let on = wiz(|w| w.gpu3d).unwrap_or(false);
        rows.push(row(
            None,
            t("3D 加速", "3D Acceleration", "3D アクセラレーション"),
            Some(t("Direct3D 11，由 Mac 的显卡来画；驱动随安装自动装上", "Direct3D 11, drawn by the Mac's GPU; the driver goes in with the install", "Direct3D 11、Macの GPU で描画します。ドライバはインストール時に自動で入ります")),
            Some(&switch(on, |on| {
                wiz(|w| w.gpu3d = on);
            })),
        ));
    }
    if os == Os::Linux || os == Os::FreeBsd {
        rows.push(row(None, t("安装", "Install", "インストール"), Some(t("创建后点「启动」，在「控制台」里装系统", "After Create: Start it and install in the Console", "作成後「起動」をクリックし、「コンソール」でシステムをインストール")), None));
    }
    section(root_stack, t("虚拟机", "VIRTUAL MACHINE", "仮想マシン"), &rows, None);

    if os == Os::Windows {
        // by hand in the Console (the default, user 2026-11-11), or by itself; the old engine
        // can only do it by itself
        let unattended = wiz(|w| w.unattended).unwrap_or(false) || !bhyve_ok();
        let mut install = Vec::new();
        if bhyve_ok() {
            let sw = switch(unattended, |on| {
                save_fields();
                wiz(|w| w.unattended = on);
                render_wizard();
            });
            install.push(row(
                Some(("wand.and.stars", NSColor::systemPurpleColor())),
                t("无人值守安装", "Unattended install", "無人インストール"),
                Some(t("自己装到桌面，约 10 分钟；关掉就在「控制台」里手动装", "Installs to the desktop by itself, about 10 minutes; off: install by hand in the Console", "デスクトップまで自動でインストール、約10分。オフにすると「コンソール」で手動インストール")),
                Some(&sw),
            ));
        }
        if unattended {
            install.push(row(Some(("person.fill", NSColor::systemBlueColor())), t("用户名", "User name", "ユーザ名"), Some(t("管理员账号，自动登录", "An administrator, logged on automatically", "管理者アカウント、自動ログオン")), Some(&text_field("user", &user, 160.0, false))));
            install.push(row(Some(("key.fill", NSColor::systemOrangeColor())), t("密码", "Password", "パスワード"), Some(t("远程桌面（RDP）登录用", "For Remote Desktop (RDP) logons", "リモートデスクトップ（RDP）のログオン用")), Some(&text_field("password", &password, 160.0, true))));
        }
        section(
            root_stack,
            t("安装 Windows", "INSTALLING WINDOWS", "Windows のインストール"),
            &install,
            Some(if unattended {
                t("语言跟随 ISO，电脑名用虚拟机的名字，装 Pro 版。", "The language is the ISO's, the computer name the VM's; the Pro edition goes in.", "言語は ISO に従い、コンピュータ名は仮想マシンの名前、Pro エディションをインストールします。")
            } else {
                t(
                    "创建后点「启动」，再点「控制台」，像在真机上一样安装。硬件检查（TPM、安全启动）已经替你关掉，网卡驱动会自动装上。装完后关机，点「弹出安装盘」。",
                    "After Create: Start it, open the Console and install as on a real PC. The hardware checks (TPM, Secure Boot) are switched off for you and the network driver goes in by itself. When done, shut down and click Eject Installer.",
                    "作成後「起動」をクリックし、「コンソール」を開いて実機と同じようにインストールしてください。ハードウェアチェック（TPM、セキュアブート）はオフにしてあり、ネットワークドライバは自動で入ります。終わったらシャットダウンして「インストーラを取り出す」をクリックしてください。",
                )
            }),
        );
        let virtio_row = {
            let (title, sub) = match &virtio {
                Some(p) => (p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), p.parent().map(|d| d.display().to_string()).unwrap_or_default()),
                // (the old engine's install wants the file at hand)
                None if bhyve_ok() => (
                    t("virtio-win.iso：创建时自动下载", "virtio-win.iso: downloaded at Create", "virtio-win.iso：作成時に自動ダウンロード").to_string(),
                    t("网卡驱动，约 840 MB，来自 fedorapeople.org", "The network driver, about 840 MB, from fedorapeople.org", "ネットワークドライバ、約 840 MB、fedorapeople.org から").to_string(),
                ),
                None => (
                    t("没找到 virtio-win.iso", "virtio-win.iso not found", "virtio-win.iso が見つかりません").to_string(),
                    t("网卡和显卡的驱动：在 fedorapeople.org 下载 virtio-win.iso", "Drivers for the NIC and graphics: download virtio-win.iso from fedorapeople.org", "ネットワークとグラフィックスのドライバ：fedorapeople.org から virtio-win.iso をダウンロードしてください").to_string(),
                ),
            };
            let b = button(t("选择…", "Choose…", "選択…"), || {
                save_fields();
                if let Some(p) = choose_file(t("选 virtio-win.iso", "Choose virtio-win.iso", "virtio-win.iso を選択")) {
                    wiz(|w| w.virtio = Some(p));
                }
                render_wizard();
            });
            let color = if virtio.is_some() { NSColor::systemGreenColor() } else if bhyve_ok() { NSColor::systemBlueColor() } else { NSColor::systemRedColor() };
            row(Some(("shippingbox.fill", color)), &title, Some(&sub), Some(&b))
        };
        let wim = if wimlib_ok() {
            row(Some(("checkmark.circle.fill", NSColor::systemGreenColor())), "wimlib", Some(t("拆分 install.wim 用，已安装", "Splits install.wim; installed", "install.wim の分割用、インストール済み")), None)
        } else {
            let b = button(t("拷贝命令", "Copy Command", "コマンドをコピー"), || copy("brew install wimlib".into()));
            row(
                Some(("exclamationmark.triangle.fill", NSColor::systemRedColor())),
                t("缺 wimlib", "wimlib is missing", "wimlib がありません"),
                Some(t("在终端运行 brew install wimlib，再回来", "Run brew install wimlib in Terminal, then come back", "ターミナルで brew install wimlib を実行してから戻ってください")),
                Some(&b),
            )
        };
        let mut need = if bhyve_ok() { vec![virtio_row] } else { vec![virtio_row, wim] };
        if !bhyve_ok() && !efiprobe_ok() {
            need.push(row(
                Some(("exclamationmark.triangle.fill", NSColor::systemRedColor())),
                t("缺 efiprobe.efi", "efiprobe.efi is missing", "efiprobe.efi がありません"),
                Some(t("重新运行 build.sh 安装它", "Run build.sh again to install it", "build.sh をもう一度実行してインストールしてください")),
                None,
            ));
        }
        section(root_stack, t("安装需要", "THE INSTALL NEEDS", "インストールに必要なもの"), &need, None);
    }
    if !note.is_empty() {
        root_stack.addArrangedSubview(&wrapping(&note, 13.0, &NSColor::systemRedColor(), width - 40.0));
    }
    ui::buttons_right(
        root_stack,
        Some(as_view(&button(t("上一步", "Back", "戻る"), || go_step(Step::Image)))),
        &[button(t("取消", "Cancel", "キャンセル"), close_wizard), ui::primary(t("创建", "Create", "作成"), create_vm)],
    );
}

fn create_vm() {
    save_fields();
    let Some(w) = with(|u| u.wizard.as_ref().map(|w| (w.os, w.image.clone(), w.virtio.clone(), w.name.clone(), w.cpus.clone(), w.mem.clone(), w.disk.clone(), w.bridged, w.user.clone(), w.password.clone()))) else {
        return;
    };
    let (os, image, virtio, name, cpus, mem, disk, bridged, user, password) = w;
    let manual = os == Os::Windows && bhyve_ok() && !wiz(|w| w.unattended).unwrap_or(false);
    // a manual install has no account to check
    let (user, password) = if manual { ("win".to_string(), "-".to_string()) } else { (user, password) };
    match check(os, &image, &virtio, &name, &cpus, &mem, &disk, &user, &password) {
        Err(e) => {
            wiz(|w| w.note = e);
            render_wizard();
        }
        Ok(()) => {
            let image = image.unwrap_or_default().to_string_lossy().into_owned();
            let mut args: Vec<String> = vec!["create".into(), name.clone()];
            match os {
                Os::Mac => args.extend(["--ipsw".into(), image]),
                Os::Linux => {
                    args.extend(["--os".into(), "linux".into(), "--iso".into(), image]);
                    if wiz(|w| w.rosetta).unwrap_or(false) && rosetta_ok() {
                        args.push("--rosetta".into());
                    }
                }
                Os::FreeBsd => args.extend(["--os".into(), "freebsd".into(), "--iso".into(), image]),
                Os::Windows => {
                    // no driver ISO at hand: the VM program downloads it (vm/src/bhyve.rs fetch_virtio)
                    let virtio = virtio.map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into());
                    args.extend(["--os".into(), "windows".into(), "--iso".into(), image, "--virtio".into(), virtio]);
                    if wiz(|w| w.gpu3d).unwrap_or(false) && bhyve_ok() && gpu3d_ok() {
                        args.push("--gpu3d".into());
                    }
                    if manual {
                        args.push("--manual".into());
                    } else {
                        args.extend(["--user".into(), user]);
                    }
                }
            }
            args.extend(["--cpus".into(), cpus, "--mem-gb".into(), mem, "--disk-gb".into(), disk]);
            if bridged {
                args.extend(["--net".into(), "bridged".into()]);
            }
            let _ = std::fs::create_dir_all(root().join("logs"));
            let log = root().join("logs").join(format!("{name}.create.log"));
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            // the password goes in the environment, not on the command line (ps shows that)
            let env: Vec<(&str, &str)> = if os == Os::Windows { vec![("HYPERMAC_WIN_PASSWORD", password.as_str())] } else { vec![] };
            match spawn_detached(&refs, &log, &env) {
                Ok(()) => close_wizard(),
                Err(e) => {
                    wiz(|w| w.note = e.to_string());
                    render_wizard();
                }
            }
        }
    }
}

/// What is wrong with the wizard's answers, in words.
#[allow(clippy::too_many_arguments)]
fn check(os: Os, image: &Option<PathBuf>, virtio: &Option<PathBuf>, name: &str, cpus: &str, mem: &str, disk: &str, user: &str, password: &str) -> Result<(), String> {
    let s = |zh_: &'static str, en: &'static str, ja: &'static str| t(zh_, en, ja).to_string();
    // ("latest": macOS downloaded from Apple, vm/src/vm.rs)
    let from_apple = os == Os::Mac && image.as_ref().is_some_and(|p| p.as_os_str() == "latest");
    if !from_apple && image.as_ref().is_none_or(|p| !p.exists()) {
        return Err(s("安装映像不见了：点「上一步」重新选。", "The installer is gone: go Back and choose it again.", "インストーラが見つかりません：「戻る」をクリックして選び直してください。"));
    }
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(s("名称只能用字母、数字、- 和 _。", "The name takes letters, digits, - and _ only.", "名前には英字、数字、- と _ だけ使えます。"));
    }
    if vm_dir(name).exists() {
        return Err(s("已经有这个名字的虚拟机了。", "A VM of that name exists.", "その名前の仮想マシンはすでにあります。"));
    }
    let host_cpus = std::thread::available_parallelism().map(|n| n.get() as u64).unwrap_or(4);
    let (min_mem, min_disk) = match os {
        Os::Windows => (4, 64),
        Os::Mac => (4, 32),
        Os::Linux | Os::FreeBsd => (1, 8),
    };
    match cpus.parse::<u64>() {
        Ok(n) if (1..=host_cpus).contains(&n) => {}
        _ => return Err(pick(format!("CPU 核数要在 1 到 {host_cpus} 之间。"), format!("CPUs: 1 to {host_cpus}."), format!("CPU コア数は 1〜{host_cpus} にしてください。"))),
    }
    match mem.parse::<u64>() {
        Ok(n) if (min_mem..=512).contains(&n) => {}
        _ => return Err(pick(format!("内存至少 {min_mem} GB。"), format!("Memory: {min_mem} GB at least."), format!("メモリは {min_mem} GB 以上にしてください。"))),
    }
    match disk.parse::<u64>() {
        Ok(n) if (min_disk..=8192).contains(&n) => {}
        _ => return Err(pick(format!("磁盘至少 {min_disk} GB。"), format!("Disk: {min_disk} GB at least."), format!("ディスクは {min_disk} GB 以上にしてください。"))),
    }
    if os == Os::Windows {
        let user_ok = !user.is_empty() && user.len() <= 20 && user.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && !user.eq_ignore_ascii_case("administrator");
        if !user_ok {
            return Err(s("用户名只能用字母、数字、- _ .，最多 20 个，不能是 Administrator。", "User name: letters, digits, - _ . only, 20 at most, not Administrator.", "ユーザ名には英字、数字、- _ . だけ使えます。20文字まで、Administrator は使えません。"));
        }
        if password.is_empty() {
            return Err(s("要设一个密码：远程桌面登录要用。", "Set a password: Remote Desktop logons need one.", "パスワードを設定してください：リモートデスクトップのログオンに必要です。"));
        }
        // (on bhyve the VM program downloads it when there is none)
        if bhyve_ok() {
            return Ok(());
        }
        if virtio.as_ref().is_none_or(|p| !p.exists()) {
            return Err(s("还没选 virtio-win.iso。", "virtio-win.iso is not chosen yet.", "virtio-win.iso がまだ選択されていません。"));
        }
        if !wimlib_ok() {
            return Err(s("先装 wimlib：brew install wimlib。", "Install wimlib first: brew install wimlib.", "先に wimlib をインストールしてください：brew install wimlib"));
        }
        if !efiprobe_ok() {
            return Err(s("缺 efiprobe.efi：重新运行 build.sh。", "efiprobe.efi is missing: run build.sh again.", "efiprobe.efi がありません：build.sh をもう一度実行してください。"));
        }
    }
    Ok(())
}

/// The row's state while `create` works on the VM (the `installing` file).
fn install_state(what: &str) -> String {
    if let Some(why) = what.strip_prefix("win:failed:") {
        return pick(format!("Windows 安装失败：{why}（详情在 logs 文件夹的 create.log）"), format!("Windows install failed: {why} (details: create.log in the logs folder)"), format!("Windows のインストールに失敗しました：{why}（詳細は logs フォルダの create.log）"));
    }
    match what {
        "win:stick" => t("正在准备安装盘", "Preparing the install media", "インストールメディアを準備中").into(),
        "win:phase1" => t("正在安装 Windows：1/2 复制系统文件", "Installing Windows: 1/2 copying the system", "Windows をインストール中：1/2 システムファイルのコピー").into(),
        "win:phase2" => t("正在安装 Windows：2/2 设置和首次登录", "Installing Windows: 2/2 setup and first logon", "Windows をインストール中：2/2 セットアップと初回ログオン").into(),
        pct => match (pct.strip_prefix("dlv:"), pct.strip_prefix("dl:")) {
            (Some(p), _) => format!("{} {p}%", t("正在下载 virtio 驱动", "Downloading the virtio drivers", "virtio ドライバをダウンロード中")),
            (_, Some(p)) => format!("{} {p}%", t("正在从苹果下载 macOS", "Downloading macOS from Apple", "Apple から macOS をダウンロード中")),
            _ => format!("{} {pct}%", t("正在安装 macOS", "Installing macOS", "macOS をインストール中")),
        },
    }
}
