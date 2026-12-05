//! The `keelOS::Agent` dynamic channel (keelOS docs/136, docs/134 §11): this Mac's status for
//! kRDPclient's status bar and Computer Status panel. On a Windows PC keelagent opens the
//! channel inside Microsoft's RDP session; here the service is the RDP server itself, so it
//! opens the channel and says what keelagent says: HELLO, an INFO at once, then an INFO every
//! three seconds while something in it differs. A client that does not know the channel
//! (mstsc, the macOS and iOS kRDPclient today) refuses it and nothing happens.
//!
//! Frames as keelOS::Video's: u16 type, u16 flags (0), u32 body length, body; little-endian.
//!
//! Status only: HELLO's caps say "sends INFO" and nothing else, so the client offers no Log
//! Off / Lock / Restart / Shut Down, and a POWER that comes anyway is not answered. A VM's
//! session (vms.rs) gets nothing: what is known here is the Mac's, not the guest's.
//! MACRDP_AGENT=0 turns the channel off.

use std::collections::BTreeMap;
use std::ffi::{CStr, c_void};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_core::{Encode, EncodeResult, WriteCursor, impl_as_any};
use ironrdp_dvc::{DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor, encode_dvc_messages};
use ironrdp_pdu::PduResult;
use ironrdp_server::{DvcServerFactory, ServerEvent, ServerEventSender};
use ironrdp_svc::ChannelFlags;
use objc2_core_foundation::CFString;
use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

pub const CHANNEL_NAME: &str = "keelOS::Agent";

const HELLO: u16 = 0x81;
const INFO: u16 = 0x82;
/// The protocol's version.
const VERSION: u32 = 1;
/// HELLO's caps, bit 0: INFO is sent. (Bit 1 = takes POWER, bit 2 = may shut down: not here.)
const CAP_INFO: u32 = 1;
/// An INFO goes out this often while it differs from the last (keelagent's pace).
const EVERY: Duration = Duration::from_secs(3);
/// The first INFO's CPU is measured over this long (keelagent's first says 0).
const FIRST: Duration = Duration::from_millis(300);
/// No more programs than this in one INFO.
const MAX_APPS: usize = 64;

const MIB: u64 = 1 << 20;

// --- what INFO says (docs/136 §3) ---------------------------------------------------------------

#[derive(Serialize, PartialEq, Clone, Debug, Default)]
pub struct Info {
    /// "hyperMAC 1.5.1": who sends this (keelagent's own field, `agent`, is its build number
    /// and is left out; a client ignores what it does not know).
    server: String,
    host: String,
    os: String,
    /// When the Mac started, Unix seconds.
    boot: u64,
    /// The whole Mac's, percent, since the previous INFO.
    cpu: u32,
    mem: Memory,
    disks: Vec<Disk>,
    /// Always false: macOS has no "restart pending" to read.
    reboot_pending: bool,
    users: Vec<User>,
    apps: Vec<String>,
    nics: Vec<Nic>,
}

/// MiB.
#[derive(Serialize, PartialEq, Clone, Debug, Default)]
struct Memory {
    total: u64,
    used: u64,
}

/// MiB.
#[derive(Serialize, PartialEq, Clone, Debug)]
struct Disk {
    name: String,
    label: String,
    total: u64,
    free: u64,
}

#[derive(Serialize, PartialEq, Clone, Debug)]
struct User {
    name: String,
    session: u32,
    remote: bool,
    connected: bool,
    me: bool,
}

#[derive(Serialize, PartialEq, Clone, Debug)]
struct Nic {
    name: String,
    mac: String,
    ipv4: Vec<String>,
}

/// The CPU's ticks so far: (busy, all).
#[derive(Clone, Copy, Default)]
pub struct Ticks(u64, u64);

impl Ticks {
    pub fn now() -> Self {
        let mut load: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
        let mut count = (std::mem::size_of::<libc::host_cpu_load_info>() / std::mem::size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
        // SAFETY: the structure and its size in integers, as host_statistics wants them.
        #[allow(deprecated)]
        let r = unsafe { libc::host_statistics(libc::mach_host_self(), libc::HOST_CPU_LOAD_INFO, (&mut load as *mut libc::host_cpu_load_info).cast(), &mut count) };
        if r != 0 {
            return Self::default();
        }
        // user, system, idle, nice
        let t = load.cpu_ticks.map(u64::from);
        Self(t[0] + t[1] + t[3], t.iter().sum())
    }

    /// Percent busy since `earlier` (the counters are 32 bits wide and wrap).
    fn since(self, earlier: Ticks) -> u32 {
        let busy = self.0.wrapping_sub(earlier.0) & 0xFFFF_FFFF;
        let all = self.1.wrapping_sub(earlier.1) & 0xFFFF_FFFF;
        (busy * 100).checked_div(all).unwrap_or(0).min(100) as u32
    }
}

fn sysctl_string(name: &CStr) -> String {
    let mut buf = [0u8; 128];
    let mut len: libc::size_t = buf.len();
    // SAFETY: a buffer and its length.
    let r = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if r != 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0').to_string()
}

fn sysctl_value<T: Default>(name: &CStr) -> T {
    let mut v = T::default();
    let mut len: libc::size_t = std::mem::size_of::<T>();
    // SAFETY: a plain value and its size.
    unsafe { libc::sysctlbyname(name.as_ptr(), (&mut v as *mut T).cast(), &mut len, std::ptr::null_mut(), 0) };
    v
}

/// "Wanpeng's Mac mini" is what a person calls it; the host name without ".local" otherwise.
fn host() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: a buffer and its length; the name is ended by a zero.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return String::new();
    }
    let name = CStr::from_bytes_until_nul(&buf).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    name.strip_suffix(".local").unwrap_or(&name).to_string()
}

/// "macOS 27.2, build 26C123, Apple M4"
fn os() -> String {
    let mut s = format!("macOS {}, build {}", sysctl_string(c"kern.osproductversion"), sysctl_string(c"kern.osversion"));
    let chip = sysctl_string(c"machdep.cpu.brand_string");
    if !chip.is_empty() {
        s = format!("{s}, {chip}");
    }
    s
}

fn boot() -> u64 {
    let mut t: libc::timeval = unsafe { std::mem::zeroed() };
    let mut len: libc::size_t = std::mem::size_of::<libc::timeval>();
    // SAFETY: a timeval and its size.
    let r = unsafe { libc::sysctlbyname(c"kern.boottime".as_ptr(), (&mut t as *mut libc::timeval).cast(), &mut len, std::ptr::null_mut(), 0) };
    if r == 0 { t.tv_sec.max(0) as u64 } else { 0 }
}

/// Physical memory, and what Activity Monitor calls "Memory Used": app memory (anonymous
/// pages that cannot be thrown away) + wired + compressed.
fn memory() -> Memory {
    let total: u64 = sysctl_value(c"hw.memsize");
    let page: u64 = sysctl_value::<u32>(c"hw.pagesize").into();
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = (std::mem::size_of::<libc::vm_statistics64>() / std::mem::size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
    // SAFETY: the structure and its size in integers, as host_statistics64 wants them.
    #[allow(deprecated)]
    let r = unsafe { libc::host_statistics64(libc::mach_host_self(), libc::HOST_VM_INFO64, (&mut vm as *mut libc::vm_statistics64).cast(), &mut count) };
    let used = if r == 0 {
        let pages = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count)) + u64::from(vm.wire_count) + u64::from(vm.compressor_page_count);
        (pages * page).min(total)
    } else {
        0
    };
    Memory { total: total / MIB, used: used / MIB }
}

/// The startup volume's name: the entry of /Volumes that is a link to "/".
fn root_name() -> Option<String> {
    std::fs::read_dir("/Volumes").ok()?.flatten().find_map(|e| {
        let to = std::fs::read_link(e.path()).ok()?;
        (to == std::path::Path::new("/")).then(|| e.file_name().to_string_lossy().into_owned())
    })
}

/// The volumes Finder shows that are on this Mac: the startup volume and what is under
/// /Volumes on a local disk (no network shares, no disk images that are read-only).
fn disks() -> Vec<Disk> {
    let mut list: *mut libc::statfs = std::ptr::null_mut();
    // SAFETY: getmntinfo lends its own array of `n` entries (not ours to free).
    let n = unsafe { libc::getmntinfo(&mut list, libc::MNT_NOWAIT) };
    if n <= 0 || list.is_null() {
        return Vec::new();
    }
    let mounts = unsafe { std::slice::from_raw_parts(list, n as usize) };
    let mut out = Vec::new();
    for m in mounts {
        // SAFETY: the kernel ends the name with a zero.
        let on = unsafe { CStr::from_ptr(m.f_mntonname.as_ptr()) }.to_string_lossy().into_owned();
        let root = on == "/";
        let flags = m.f_flags;
        let shown = flags & libc::MNT_LOCAL as u32 != 0 && flags & libc::MNT_DONTBROWSE as u32 == 0 && flags & libc::MNT_RDONLY as u32 == 0;
        if !(root || shown && on.starts_with("/Volumes/")) || m.f_blocks == 0 {
            continue;
        }
        let name = if root { root_name().unwrap_or(on) } else { on.rsplit('/').next().unwrap_or(&on).to_string() };
        let size = u64::from(m.f_bsize);
        out.push(Disk { name, label: String::new(), total: m.f_blocks * size / MIB, free: m.f_bavail * size / MIB });
    }
    out
}

/// The people logged on at this Mac (the login window's sessions: the one on the screen and
/// those behind fast user switching). `me` is the account the service runs as, whose desktop
/// the client sees; the others are marked as not connected.
fn users() -> Vec<User> {
    // getutxent's entry is the C library's own, one for the whole process
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock();
    let me = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() { String::new() } else { CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned() }
    };
    let mut names: Vec<String> = Vec::new();
    // SAFETY: the entry is read before the next call; names and lines end with a zero or
    // fill their arrays.
    unsafe {
        libc::setutxent();
        loop {
            let e = libc::getutxent();
            if e.is_null() {
                break;
            }
            let text = |a: &[libc::c_char]| {
                let bytes: Vec<u8> = a.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
                String::from_utf8_lossy(&bytes).into_owned()
            };
            if (*e).ut_type == libc::USER_PROCESS && text(&(*e).ut_line) == "console" {
                let name = text(&(*e).ut_user);
                if !name.is_empty() && !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        libc::endutxent();
    }
    if !me.is_empty() && !names.contains(&me) {
        names.insert(0, me.clone());
    }
    names
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let mine = name == me;
            User { name, session: i as u32, remote: mine, connected: mine, me: mine }
        })
        .collect()
}

/// The programs with a window, "program: window title", as keelagent has them. Every desktop
/// (Space) counts, and minimized windows; the window titles need the screen recording
/// permission the service has anyway (without it: the programs' names alone, once each).
fn apps() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // SAFETY: the list is ours to release; what is got from it is not.
    unsafe {
        // kCGWindowListExcludeDesktopElements
        let list = cg::CGWindowListCopyWindowInfo(16, 0);
        if list.is_null() {
            return out;
        }
        let me = std::process::id() as i32;
        let number = |dict: *const c_void, key: *const c_void| -> Option<i32> {
            let n = cg::CFDictionaryGetValue(dict, key);
            let mut v = 0i32;
            // kCFNumberSInt32Type
            (!n.is_null() && cg::CFNumberGetValue(n, 3, (&mut v as *mut i32).cast()) != 0).then_some(v)
        };
        let string = |dict: *const c_void, key: *const c_void| -> String {
            let s = cg::CFDictionaryGetValue(dict, key);
            if s.is_null() { String::new() } else { (*(s as *const CFString)).to_string() }
        };
        let mut untitled: Vec<String> = Vec::new();
        for i in 0..cg::CFArrayGetCount(list) {
            let dict = cg::CFArrayGetValueAtIndex(list, i);
            // layer 0 = ordinary windows (not the menu bar, the Dock, status items, overlays)
            if number(dict, cg::kCGWindowLayer) != Some(0) || number(dict, cg::kCGWindowOwnerPID) == Some(me) {
                continue;
            }
            let owner = string(dict, cg::kCGWindowOwnerName);
            let title = string(dict, cg::kCGWindowName);
            if owner.is_empty() {
                continue;
            }
            if title.is_empty() {
                // programs keep nameless windows that nobody sees: only counted when the
                // program has no window with a title
                if !untitled.contains(&owner) {
                    untitled.push(owner);
                }
                continue;
            }
            let line = format!("{owner}: {title}");
            if !out.contains(&line) {
                out.push(line);
            }
        }
        cg::CFRelease(list);
        if out.is_empty() {
            // no title at all: the permission is missing
            out = untitled;
        }
    }
    out.sort_by_key(|s| s.to_lowercase());
    out.truncate(MAX_APPS);
    out
}

/// The network interfaces that are up and have an IPv4 address (no loopback, no link-local).
fn nics() -> Vec<Nic> {
    let mut found: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    // SAFETY: getifaddrs' list is walked and freed once; an address is read as its family says.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return Vec::new();
        }
        let mut p = list;
        while !p.is_null() {
            let e = &*p;
            p = e.ifa_next;
            let up = e.ifa_flags & libc::IFF_UP as u32 != 0 && e.ifa_flags & libc::IFF_RUNNING as u32 != 0 && e.ifa_flags & libc::IFF_LOOPBACK as u32 == 0;
            if e.ifa_addr.is_null() || !up {
                continue;
            }
            let name = CStr::from_ptr(e.ifa_name).to_string_lossy().into_owned();
            match i32::from((*e.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let sin = &*(e.ifa_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !ip.is_link_local() {
                        found.entry(name).or_default().1.push(ip.to_string());
                    }
                }
                libc::AF_LINK => {
                    let dl = &*(e.ifa_addr as *const libc::sockaddr_dl);
                    if dl.sdl_alen == 6 {
                        let at = (dl.sdl_data.as_ptr() as *const u8).add(dl.sdl_nlen as usize);
                        let mac = std::slice::from_raw_parts(at, 6);
                        found.entry(name).or_default().0 = mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":");
                    }
                }
                _ => {}
            }
        }
        libc::freeifaddrs(list);
    }
    let ports = ports();
    found
        .into_iter()
        .filter(|(_, (_, ipv4))| !ipv4.is_empty())
        .map(|(device, (mac, ipv4))| match ports.get(&device) {
            Some((port, real)) => Nic { name: format!("{port} ({device})"), mac: real.clone(), ipv4 },
            // macOS hands a program that is not Apple's this address for every interface
            None => Nic { name: device, mac: if mac == "02:00:00:00:00:00" { String::new() } else { mac }, ipv4 },
        })
        .collect()
}

/// The hardware ports as System Settings names them: device ("en0") to ("Ethernet", its MAC
/// address). getifaddrs no longer tells the real address (seen on macOS 27: 02:00:00:00:00:00
/// for every interface), `networksetup` does. Asked once: the ports of a Mac seldom change.
fn ports() -> &'static BTreeMap<String, (String, String)> {
    static PORTS: std::sync::OnceLock<BTreeMap<String, (String, String)>> = std::sync::OnceLock::new();
    PORTS.get_or_init(|| {
        let text = std::process::Command::new("/usr/sbin/networksetup")
            .arg("-listallhardwareports")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        parse_ports(&text)
    })
}

fn parse_ports(text: &str) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let (mut port, mut device) = (String::new(), String::new());
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Hardware Port: ") {
            port = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Device: ") {
            device = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Ethernet Address: ") {
            let mac = v.trim().to_lowercase();
            // "N/A" for a port without one
            let mac = if mac.len() == 17 { mac } else { String::new() };
            if !device.is_empty() {
                out.insert(std::mem::take(&mut device), (std::mem::take(&mut port), mac));
            }
        }
    }
    out
}

/// This Mac now; `cpu` is the caller's (it is measured between two INFOs).
pub fn collect(cpu: u32) -> Info {
    Info {
        server: format!("hyperMAC {}", env!("CARGO_PKG_VERSION")),
        host: host(),
        os: os(),
        boot: boot(),
        cpu,
        mem: memory(),
        disks: disks(),
        reboot_pending: false,
        users: users(),
        apps: apps(),
        nics: nics(),
    }
}

mod cg {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFRelease(cf: *const c_void);
        pub fn CFArrayGetCount(array: *const c_void) -> isize;
        pub fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        pub fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        pub fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub static kCGWindowLayer: *const c_void;
        pub static kCGWindowOwnerPID: *const c_void;
        pub static kCGWindowOwnerName: *const c_void;
        pub static kCGWindowName: *const c_void;
        pub fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
    }
}

// --- the channel ---------------------------------------------------------------------------------

fn frame(ty: u16, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + body.len());
    m.extend_from_slice(&ty.to_le_bytes());
    m.extend_from_slice(&0u16.to_le_bytes());
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m.extend_from_slice(body);
    m
}

fn hello() -> Vec<u8> {
    let mut body = Vec::with_capacity(12);
    body.extend_from_slice(&VERSION.to_le_bytes());
    // keelagent's build number; this is not keelagent
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&CAP_INFO.to_le_bytes());
    frame(HELLO, &body)
}

struct Msg(Vec<u8>);

impl Encode for Msg {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "keelOS::Agent"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Msg {}

#[derive(Default)]
struct State {
    /// The open channel's id, and which opening it is (a thread of an earlier one ends).
    channel: Option<u32>,
    opened: u64,
}

/// One connection's keelOS::Agent.
#[derive(Clone)]
pub struct Agent {
    state: Arc<Mutex<State>>,
    sender: Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>,
    /// The VM this connection's login named (vms.rs); None = this Mac's own desktop.
    vm: crate::ext::Slot,
}

pub struct Factory(Agent);

impl Agent {
    pub fn new(vm: crate::ext::Slot) -> Factory {
        Factory(Agent { state: Default::default(), sender: Default::default(), vm })
    }

    /// False: the channel is gone (or the connection is).
    fn send(&self, opened: u64, message: Vec<u8>) -> bool {
        let (sink, channel) = {
            let s = self.state.lock().unwrap();
            (self.sender.lock().unwrap().clone(), s.channel.filter(|_| s.opened == opened))
        };
        let (Some(tx), Some(channel)) = (sink, channel) else { return false };
        match encode_dvc_messages(channel, vec![Box::new(Msg(message)) as DvcMessage], ChannelFlags::SHOW_PROTOCOL) {
            Ok(m) => tx.send(ServerEvent::Dvc(m)).is_ok(),
            Err(e) => {
                warn!("keelOS::Agent message: {e}");
                false
            }
        }
    }

    /// HELLO, an INFO, then one every three seconds while it differs, until the channel closes.
    fn run(self, opened: u64) {
        if self.vm.lock().unwrap().is_some() {
            info!("keelOS::Agent: a VM's session, nothing is said");
            return;
        }
        if !self.send(opened, hello()) {
            return;
        }
        let mut ticks = Ticks::now();
        let mut last: Option<Info> = None;
        let mut wait = FIRST;
        loop {
            std::thread::sleep(wait);
            wait = EVERY;
            let now = Ticks::now();
            let info = collect(now.since(ticks));
            ticks = now;
            if last.as_ref() == Some(&info) {
                // nothing to say; is the channel still there?
                if self.state.lock().unwrap().opened != opened {
                    return;
                }
                continue;
            }
            let Ok(json) = serde_json::to_vec(&info) else { return };
            if !self.send(opened, frame(INFO, &json)) {
                return;
            }
            if last.is_none() {
                info!(host = %info.host, bytes = json.len(), "keelOS::Agent: the first INFO is out");
            }
            last = Some(info);
        }
    }
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.0.sender.lock().unwrap() = Some(sender);
    }
}

impl DvcServerFactory for Factory {
    fn build(&self) -> Box<dyn DvcServerProcessor> {
        Box::new(Channel(self.0.clone()))
    }
}

struct Channel(Agent);

impl_as_any!(Channel);

impl Channel {
    fn end(&self) {
        let mut s = self.0.state.lock().unwrap();
        s.channel = None;
        s.opened += 1;
    }
}

impl DvcProcessor for Channel {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        info!(channel_id, "keelOS::Agent: the client opened the channel");
        let opened = {
            let mut s = self.0.state.lock().unwrap();
            s.channel = Some(channel_id);
            s.opened += 1;
            s.opened
        };
        let agent = self.0.clone();
        std::thread::spawn(move || agent.run(opened));
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // POWER is all a client has to say, and HELLO's caps did not offer it
        debug!(len = payload.len(), "keelOS::Agent: a message from the client, not answered");
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        info!("keelOS::Agent: channel closed");
        self.end();
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // the connection ended without a close: the thread stops at its next INFO
        self.end();
    }
}

impl DvcServerProcessor for Channel {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_is_version_1_and_info_only() {
        let h = hello();
        assert_eq!(&h[..8], &[0x81, 0, 0, 0, 12, 0, 0, 0]);
        assert_eq!(&h[8..12], &1u32.to_le_bytes());
        assert_eq!(&h[16..20], &1u32.to_le_bytes());
    }

    #[test]
    fn cpu_percent() {
        assert_eq!(Ticks(150, 400).since(Ticks(100, 200)), 25);
        assert_eq!(Ticks(5, 5).since(Ticks(5, 5)), 0);
        // the 32-bit counters went round
        assert_eq!(Ticks(10, 100).since(Ticks(0xFFFF_FFF0, 0xFFFF_FF9C)), 13);
    }

    #[test]
    fn hardware_ports() {
        let p = parse_ports("\nHardware Port: Ethernet\nDevice: en0\nEthernet Address: 1C:F6:4C:00:00:01\n\nHardware Port: Thunderbolt Bridge\nDevice: bridge0\nEthernet Address: N/A\n");
        assert_eq!(p["en0"], ("Ethernet".to_string(), "1c:f6:4c:00:00:01".to_string()));
        assert_eq!(p["bridge0"], ("Thunderbolt Bridge".to_string(), String::new()));
    }

    /// What kRDPclient reads (its agent.rs): the names and the kinds of docs/136 §3.
    #[test]
    fn info_has_the_documented_fields() {
        let before = Ticks::now();
        std::thread::sleep(Duration::from_millis(200));
        let info = collect(Ticks::now().since(before));
        let v: serde_json::Value = serde_json::from_slice(&serde_json::to_vec(&info).unwrap()).unwrap();
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
        assert!(!v["host"].as_str().unwrap().is_empty());
        assert!(v["os"].as_str().unwrap().starts_with("macOS "));
        assert!(v["boot"].as_u64().unwrap() > 1_600_000_000);
        assert!(v["cpu"].as_u64().unwrap() <= 100);
        let (total, used) = (v["mem"]["total"].as_u64().unwrap(), v["mem"]["used"].as_u64().unwrap());
        assert!(total >= 4096 && used > 0 && used <= total);
        let disk = &v["disks"][0];
        assert!(disk["total"].as_u64().unwrap() > 0 && disk["free"].as_u64().unwrap() <= disk["total"].as_u64().unwrap());
        assert_eq!(v["users"].as_array().unwrap().iter().filter(|u| u["me"] == true).count(), 1);
        assert!(v["apps"].is_array() && v["nics"].is_array());
        assert_eq!(v["reboot_pending"], false);
    }
}
