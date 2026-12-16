//! Where a copy was made, as the name of a registered clipboard format that goes with it.
//!
//! Two PCs connected to this Mac, and to each other, make a ring: a copy made on one came back
//! to it by the other way round as the Mac's, took the place of the real one, and each then
//! asked the next for data nobody had (user, 2026-12-16: a pasted picture was empty). So a copy
//! is sent on with a mark that says where it was made and which copy it is; `rdpclip.exe` and
//! whatever else passes a clipboard on by format names keeps it. A copy that comes back to
//! where it was made is dropped, and so is one that is already here.
//!
//! The mark has no data. kRDPclient has the same (its IronRDP patch, windows/origin.rs): the
//! two must agree on PREFIX.

use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

/// `<PREFIX><16 hex digits: the place>.<number of the copy>`
const PREFIX: &str = "kRDPclient.Origin.";

/// Numbers of copies in use: Windows never frees a registered name before the logoff, so there
/// must not be one for every copy.
const COPIES: isize = 64;

/// This Mac, for as long as the service runs.
fn place() -> &'static str {
    static PLACE: OnceLock<String> = OnceLock::new();
    PLACE.get_or_init(|| {
        let id = std::collections::hash_map::RandomState::new().build_hasher().finish();
        format!("{PREFIX}{id:016x}.")
    })
}

/// The mark among a format list's names, if it has one.
pub fn of<'a>(mut names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    names.find(|name| name.starts_with(PREFIX))
}

/// Whether the copy with this mark was made on this Mac.
pub fn is_own(mark: &str) -> bool {
    mark.starts_with(place())
}

/// The mark of what the pasteboard holds at `count`, which came with none.
pub fn mark(count: isize) -> String {
    format!("{}{}", place(), count.rem_euclid(COPIES))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_made_here_is_known_again_and_another_is_not() {
        let own = mark(130);
        assert!(own.ends_with(".2"));
        assert_eq!(of(["PNG", own.as_str()].into_iter()), Some(own.as_str()));
        assert!(is_own(&own));
        assert!(!is_own("kRDPclient.Origin.0123456789abcdef.2"));
        assert_eq!(of(["PNG", "HTML Format"].into_iter()), None);
    }
}
