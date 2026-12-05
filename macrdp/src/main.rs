//! macRDP: an RDP server for this Mac's own desktop. All of it is the library (lib.rs); a
//! program that adds desktops of its own (hyperMAC: virtual machines) passes an extension.

fn main() -> anyhow::Result<()> {
    macrdp::run(None)
}
