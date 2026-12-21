//! hyperMAC: macRDP (macrdp/: the RDP server for this Mac's own desktop, its window and menu bar
//! icon) plus virtual machines and their management. The virtual machines are further desktops
//! of the same service (vms.rs), a second tab in the window (vmui.rs), and windows of their own
//! on this Mac (vmwin.rs); macRDP knows of them only through `macrdp::ext::Extension`.
//!
//!     hypermac [--listen ADDR:PORT] [--state DIR]      (and macRDP's subcommands, macrdp/src/lib.rs)
//!     hypermac vmwin NAME                              # a bhyve machine's windows (vmwin.rs)

use std::path::Path;

use anyhow::Context;
use macrdp::ext::{Extension, Session};
use macrdp::ironrdp_server::{RdpServerDisplay, RdpServerInputHandler};
use macrdp::gui;
use objc2_app_kit::NSStackView;

mod vms;
mod vmui;
// A bhyve machine's windows in a process of their own (vmwin.rs): the VM program's console and
// coherence code, compiled in here and fed from outside the machine.
#[path = "../vm/src/coherence.rs"]
mod coherence;
#[path = "../vm/src/console.rs"]
mod console;
/// What those two modules call for a menu text (in the VM program: vm/src/main.rs `ui_text`).
pub(crate) fn ui_text(zh: &'static str, en: &'static str, ja: &'static str) -> objc2::rc::Retained<objc2_foundation::NSString> {
    objc2_foundation::NSString::from_str(gui::t(zh, en, ja))
}
mod vmwin;
use vmwin::{bhyve, vgpu, vinput};
mod vmsound;

// One product, one version: the service, the window and the web face say macRDP's
// (macrdp::VERSION), the release is named after this crate's (tools/package.sh).
const _: () = {
    let (a, b) = (env!("CARGO_PKG_VERSION").as_bytes(), macrdp::VERSION.as_bytes());
    assert!(a.len() == b.len(), "Cargo.toml and macrdp/Cargo.toml: the versions differ");
    let mut i = 0;
    while i < a.len() {
        assert!(a[i] == b[i], "Cargo.toml and macrdp/Cargo.toml: the versions differ");
        i += 1;
    }
};

/// The virtual machines, as macRDP sees them.
struct Machines;

impl Extension for Machines {
    fn logs(&self) -> Vec<(String, std::path::PathBuf)> {
        // each virtual machine's run.log (what its process said), not vm.json: that has tokens
        let mut v: Vec<_> = std::fs::read_dir(vms::guests_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| (format!("guests/{}/run.log", e.file_name().to_string_lossy()), e.path().join("run.log")))
            .collect();
        v.sort();
        v
    }

    fn command(&self, argv: &[String]) -> Option<anyhow::Result<()>> {
        match argv.first().map(String::as_str) {
            Some("vmwin") => Some(argv.get(1).context("hypermac vmwin NAME").and_then(|name| vmwin::run(name))),
            _ => None,
        }
    }

    /// The virtual machines that start with the login (vm.json "autostart").
    fn service_start(&self, state: &Path) {
        if std::env::var_os("HYPERMAC_NO_AUTOSTART").is_none() {
            vms::autostart(state);
        }
    }

    /// user name = a VM's name
    fn login(&self, user: &str) -> Option<Result<String, &'static str>> {
        vms::openable(user)
    }

    fn session(&self, s: Session) -> (Box<dyn RdpServerInputHandler>, Box<dyn RdpServerDisplay>) {
        (
            Box::new(vms::Input { slot: s.slot.clone(), mac: s.input, vm: vms::VmInput::new(s.slot.clone()) }),
            Box::new(vms::Display {
                slot: s.slot.clone(),
                mac: s.display,
                vm: vms::VmDisplay::new(s.slot, s.refresh, s.video, s.sound),
                on_vm: None,
            }),
        )
    }

    fn guests(&self, rdp_port: u16) -> Vec<serde_json::Value> {
        vms::guests(rdp_port)
    }

    /// kRDPclient's power buttons on a virtual machine (Start: user, 2026-12-06; the rest:
    /// 2026-12-07), vms::power.
    fn guest_power(&self, state: &std::path::Path, uuid: &str, action: &str) -> Option<Result<(), String>> {
        let vm = vms::list().into_iter().find(|vm| vms::uuid_of(&vm.name) == uuid)?;
        Some(vms::power(state, &vm, action))
    }

    fn tab(&self) -> Option<&'static str> {
        Some(gui::t("虚拟机", "Virtual Machines", "仮想マシン"))
    }

    fn tab_page(&self, root: &NSStackView, width: f64) {
        if vmui::can_virtualize() { vmui::page(root, width) } else { vmui::page_unavailable(root, width) }
    }

    fn tab_snapshot(&self) -> String {
        vmui::snapshot()
    }

    fn tick(&self) {
        vmui::wizard_tick();
    }

    fn window_closed(&self) {
        vmui::wizard_closed();
    }

    fn close_windows(&self) {
        vmui::close_wizard();
    }

    fn without_host(&self) -> Option<&'static str> {
        vmui::can_virtualize().then(|| gui::t("只用虚拟机，跳过", "Virtual Machines Only", "仮想マシンだけ使う"))
    }
}

fn main() -> anyhow::Result<()> {
    macrdp::run(Some(Box::new(Machines)))
}
