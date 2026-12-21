//! Sends this Mac's hyperMAC logs to the keelOS maintainers: keelos.dev/up, the page customers
//! send logs from (keelOS docs/35-website.md; kRDPclient's `upload.rs` is the same client).
//! That server never hands anything back. Only when the user asks: the app menu's
//! "Send Logs…" or `hypermac send-log [NOTE]`.
//!
//! Its calls: `POST /up/api/new {"name","size","note","contact"}` gives `{"id","piece"}`;
//! `POST /up/api/put/<id>` with `X-Offset` (the bytes already there) and the next piece as the
//! body, `X-Last: 1` on the last one, gives `{"size"}` or at the end `{"done":true}`.
//! (Cloudflare in front of it turns away some programs' default User-Agent; ours is our own.)

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, ensure, Context as _};
use serde::Deserialize;

const SITE: &str = "https://keelos.dev/up/api";
/// The host, for telling the user where the logs go.
pub const HOST: &str = "keelos.dev";
/// Of each log, what is sent at most: its end.
const MOST: usize = 8 << 20;

#[derive(Deserialize)]
struct New {
    id: String,
    piece: usize,
}

#[derive(Deserialize, Default)]
struct Put {
    #[serde(default)]
    done: bool,
    #[serde(default)]
    error: String,
}

/// The files that go: the service's log, the menu bar program's, and what the extension adds
/// (hyperMAC: each virtual machine's run.log). Title and path.
pub fn files(state: &Path) -> Vec<(String, PathBuf)> {
    let mut v = vec![("hypermac.log".to_string(), state.join("hypermac.log")), ("menu.log".to_string(), state.join("menu.log"))];
    if let Some(e) = crate::ext::get() {
        v.extend(e.logs());
    }
    v.retain(|(_, p)| p.is_file());
    v
}

fn system() -> String {
    let os = Command::new("/usr/bin/sw_vers").arg("-productVersion").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    format!("hyperMAC {} on macOS {os} {}", crate::gui::version(), std::env::consts::ARCH)
}

/// The logs as one text, each under a line that names it.
fn text(state: &Path) -> Vec<u8> {
    let system = system();
    let mut text = Vec::new();
    for (title, file) in files(state) {
        let Ok(log) = std::fs::read(&file) else { continue };
        let from = log.len().saturating_sub(MOST);
        let _ = writeln!(text, "==== {system}: {title} ({} bytes) ====", log.len());
        text.extend_from_slice(&log[from..]);
        text.push(b'\n');
    }
    text
}

/// Gzips the logs and sends them with `note` (what happened, in the user's words). Gives the
/// upload's id, which names it to whoever looks for it on the server.
pub fn send(state: &Path, note: &str) -> anyhow::Result<String> {
    let text = text(state);
    ensure!(!text.is_empty(), "there is no log");
    let mut packer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    packer.write_all(&text)?;
    let packed = packer.finish()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // (the server takes letters, digits and . _ + - in a name)
    let name = format!("hypermac-macos-{}-{now}.log.gz", crate::VERSION);
    let new = serde_json::json!({ "name": name, "size": packed.len(), "note": format!("{}\n{note}", system()), "contact": "" });
    let body = post(&format!("{SITE}/new"), &[("Content-Type", "application/json".into())], new.to_string().as_bytes())?;
    let new: New = serde_json::from_slice(&body).with_context(|| format!("{HOST}: {}", reason(&body)))?;
    let piece = new.piece.max(1);
    let mut sent = 0;
    while sent < packed.len() {
        let end = (sent + piece).min(packed.len());
        let last = end == packed.len();
        let body = post(
            &format!("{SITE}/put/{}", new.id),
            &[("Content-Type", "application/octet-stream".into()), ("X-Offset", sent.to_string()), ("X-Last", if last { "1" } else { "0" }.into())],
            &packed[sent..end],
        )?;
        let put: Put = serde_json::from_slice(&body).with_context(|| format!("{HOST}: {}", reason(&body)))?;
        ensure!(put.error.is_empty(), "{HOST}: {}", put.error);
        ensure!(!last || put.done, "{HOST} did not take the whole log");
        sent = end;
    }
    tracing::info!(id = new.id, name, bytes = packed.len(), "logs sent");
    Ok(new.id)
}

/// One POST with the system's curl (its trust store, as update.rs). The answer's body, also of
/// a refusal: the server says why in it.
fn post(url: &str, headers: &[(&str, String)], body: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut c = Command::new("/usr/bin/curl");
    c.args(["-sS", "--max-time", "300", "-w", "\n%{http_code}", "--data-binary", "@-", "-A"]).arg(format!("hyperMAC/{}", crate::VERSION));
    for (k, v) in headers {
        c.arg("-H").arg(format!("{k}: {v}"));
    }
    let mut child = c.arg(url).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("curl")?;
    // (the answer comes after the whole body is read: no deadlock on the pipes)
    child.stdin.take().context("curl's stdin")?.write_all(body)?;
    let o = child.wait_with_output()?;
    if !o.status.success() {
        bail!("{}", String::from_utf8_lossy(&o.stderr).trim().trim_start_matches("curl: "));
    }
    let cut = o.stdout.iter().rposition(|b| *b == b'\n').unwrap_or(0);
    let (body, code) = (&o.stdout[..cut], String::from_utf8_lossy(&o.stdout[cut..]).trim().to_string());
    ensure!(code.starts_with('2'), "{HOST}: {code} {}", reason(body));
    Ok(body.to_vec())
}

/// The reason in a refusal's body (`{"error": …}`), or the start of what came instead.
fn reason(body: &[u8]) -> String {
    serde_json::from_slice::<Put>(body).ok().map(|p| p.error).filter(|e| !e.is_empty()).unwrap_or_else(|| String::from_utf8_lossy(body).chars().take(120).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_gives_its_reason() {
        assert_eq!(reason(br#"{"error":"too many today"}"#), "too many today");
        assert_eq!(reason(b"<html>1010"), "<html>1010");
    }

    #[test]
    fn only_the_end_of_a_long_log_goes() {
        let d = std::env::temp_dir().join(format!("hm-report-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut log = vec![b'a'; MOST + 10];
        log.extend_from_slice(b"the end");
        std::fs::write(d.join("hypermac.log"), &log).unwrap();
        let t = text(&d);
        assert!(t.len() < MOST + 400 && t.ends_with(b"the end\n"));
        assert!(String::from_utf8_lossy(&t[..300]).contains(&format!("hypermac.log ({} bytes)", log.len())));
        let _ = std::fs::remove_dir_all(&d);
    }
}
