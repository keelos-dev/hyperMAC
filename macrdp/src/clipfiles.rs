//! Files on the clipboard (clip.rs), both ways; the same as kRDPclient's Mac side has them
//! (its src/mac/clipfiles.rs, 2026-12-06), from the server's end. User, 2026-12-06, with
//! kRDPclient connected to this Mac and no Paste for a copied file: "做吧".
//!
//! From the Mac: the files and folders copied in the Finder are offered by their names and
//! sizes (a folder with all that is in it), and read from the disk piece by piece when the
//! client pastes them. Nothing is read before that.
//!
//! To the Mac: nothing is fetched when the client copies. The pasteboard gets one item for
//! each file or folder at the top, with its place on this Mac as a file's address that is
//! given later (clip.rs `promise_files`, in the child that holds a promise). Who pastes asks
//! for the address, and waits: then all of the copy is fetched into a folder under the Mac's
//! caches, and the address is given. The Finder waits about three minutes (kRDPclient tried:
//! 150 s yes, 200 s no) and makes a `.fileloc` of an address that comes later: so after
//! `LATE` nothing is given, the files stay where they were fetched, and the promise is put
//! anew: the next paste has them at once.

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL};
use objc2_foundation::NSURL;
use tracing::{info, warn};

/// No more entries than this in one copy (a folder's whole tree counts).
const MOST_ENTRIES: usize = 20_000;
/// A piece of a file asked of the client at a time.
const PIECE: u32 = 256 * 1024;
/// The most the client is given in one piece, whatever it asks for.
const MOST_GIVEN: u32 = 4 * 1024 * 1024;
/// How long a piece may take to come.
const PATIENCE: Duration = Duration::from_secs(60);
/// Longer than this, and who pasted no longer waits for the files.
pub const LATE: Duration = Duration::from_secs(160);
/// A name with the folders above it is at most this long on the channel (the list's field
/// is 260 characters with its end): a longer one is left out, as IronRDP leaves it out of
/// the list it sends, and the numbers the client asks by are those of that list.
const LONGEST: usize = 259;

// ---- from the Mac ----

/// What a descriptor is known by in the list the client was sent.
pub type Key = (Option<String>, String);

/// The files copied on the Mac, as they are offered.
#[derive(Default)]
pub struct Offer {
    pub descriptors: Vec<FileDescriptor>,
    /// Where each one is on this Mac.
    pub paths: HashMap<Key, PathBuf>,
}

/// The files and folders the pasteboard holds (copied in the Finder); under clip.rs's lock.
pub fn pasteboard_paths(board: &NSPasteboard) -> Vec<PathBuf> {
    let Some(items) = board.pasteboardItems() else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for item in &items {
        // SAFETY: the pasteboard's type of a file's URL.
        let Some(text) = item.stringForType(unsafe { NSPasteboardTypeFileURL }) else {
            continue;
        };
        // (the Finder may give a file's reference, "file:///.file/id=…": its path is asked)
        let path = NSURL::URLWithString(&text)
            .and_then(|url| url.filePathURL())
            .and_then(|url| url.path())
            .map(|path| PathBuf::from(path.to_string()));
        if let Some(path) = path {
            paths.push(path);
        }
    }
    paths
}

/// `paths` as the channel names them: each file and folder, and all that is in the folders,
/// by name and the folders above it (with `\` between them, as Windows writes a path).
pub fn offer(paths: &[PathBuf]) -> Offer {
    let mut offer = Offer::default();
    for path in paths {
        add(&mut offer, path, None);
    }
    offer
}

fn add(offer: &mut Offer, path: &Path, under: Option<&str>) {
    if offer.descriptors.len() >= MOST_ENTRIES {
        return;
    }
    let (Some(name), Ok(about)) = (path.file_name().and_then(|n| n.to_str()), std::fs::metadata(path)) else {
        return;
    };
    // (the Finder's own notes are of no use on the other side)
    if name == ".DS_Store" {
        return;
    }
    // (see `LONGEST`)
    if under.map_or(0, |under| under.chars().count() + 1) + name.chars().count() > LONGEST {
        warn!(name, "CLIPRDR: a file whose name with its folders is too long for the channel is left out");
        return;
    }
    let mut descriptor = FileDescriptor::new(name);
    if let Some(under) = under {
        descriptor = descriptor.with_relative_path(under);
    }
    if let Some(time) = about.modified().ok().and_then(filetime) {
        descriptor = descriptor.with_last_write_time(time);
    }
    let key = (under.map(str::to_owned), name.to_owned());
    if about.is_dir() {
        offer
            .descriptors
            .push(descriptor.with_attributes(ClipboardFileAttributes::DIRECTORY).with_file_size(0));
        offer.paths.insert(key, path.to_owned());
        let inside = match under {
            Some(under) => format!("{under}\\{name}"),
            None => name.to_owned(),
        };
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .map(|entries| entries.filter_map(|entry| entry.ok().map(|e| e.path())).collect())
            .unwrap_or_default();
        entries.sort();
        for entry in entries {
            add(offer, &entry, Some(&inside));
        }
    } else if about.is_file() {
        offer.descriptors.push(
            descriptor
                .with_attributes(ClipboardFileAttributes::NORMAL)
                .with_file_size(about.len()),
        );
        offer.paths.insert(key, path.to_owned());
    }
}

/// A time as Windows counts it: hundreds of nanoseconds since 1601.
fn filetime(time: std::time::SystemTime) -> Option<u64> {
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((since.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(since.subsec_nanos()) / 100)
}

/// The key of a descriptor of the list that was sent.
pub fn key(descriptor: &FileDescriptor) -> Key {
    (descriptor.relative_path.clone(), descriptor.name.clone())
}

/// The client asks for a file's size or a piece of it: read from the disk now.
pub fn answer(path: Option<&Path>, request: &FileContentsRequest) -> FileContentsResponse<'static> {
    let stream = request.stream_id;
    let Some(path) = path else {
        return FileContentsResponse::new_error(stream);
    };
    let Ok(about) = std::fs::metadata(path) else {
        return FileContentsResponse::new_error(stream);
    };
    let size = if about.is_dir() { 0 } else { about.len() };
    if request.flags.contains(FileContentsFlags::SIZE) {
        return FileContentsResponse::new_size_response(stream, size);
    }
    // Past the file's end: not this file (it changed, or the request is for another list's).
    // Nothing given would be taken for the file's end, and a shorter file written with no word
    // of it (2026-12-07).
    if !about.is_dir() && request.position > size {
        return FileContentsResponse::new_error(stream);
    }
    if about.is_dir() || request.position == size {
        return FileContentsResponse::new_data_response(stream, Vec::new());
    }
    let wanted = u64::from(request.requested_size.min(MOST_GIVEN)).min(size - request.position) as usize;
    let mut piece = vec![0u8; wanted];
    let read = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(request.position))?;
        file.read_exact(&mut piece)
    });
    match read {
        Ok(()) => FileContentsResponse::new_data_response(stream, piece),
        Err(error) => {
            warn!(%error, "a copied file could not be read");
            FileContentsResponse::new_error(stream)
        }
    }
}

// ---- to the Mac ----

/// The pieces being waited for, by their stream's number.
static WAITING: Mutex<Option<HashMap<u32, std::sync::mpsc::Sender<Option<Vec<u8>>>>>> = Mutex::new(None);
static STREAM: AtomicU32 = AtomicU32::new(1);

fn waiting() -> std::sync::MutexGuard<'static, Option<HashMap<u32, std::sync::mpsc::Sender<Option<Vec<u8>>>>>> {
    WAITING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The client's answer to a question of ours (the session's thread): handed to who waits
/// for it.
pub fn answered(response: &FileContentsResponse<'_>) {
    let waiter = waiting().as_mut().and_then(|all| all.remove(&response.stream_id()));
    if let Some(waiter) = waiter {
        let _ = waiter.send((!response.is_error()).then(|| response.data().to_vec()));
    }
}

/// How a question gets to the client (clip.rs: the connection's sender; false: it is gone).
pub type Send = Box<dyn Fn(ClipboardMessage) -> bool + std::marker::Send + Sync>;

/// A name of the client's as a place under a folder here: its parts, none of them a way
/// out of the folder. None: such a name is not taken.
fn place_of(windows_path: &str) -> Option<PathBuf> {
    let mut place = PathBuf::new();
    for part in windows_path.split('\\') {
        if part.is_empty() || part == "." || part == ".." || part.contains('/') || part.contains('\0') {
            return None;
        }
        place.push(part);
    }
    Some(place)
}

/// What a client copied, while it is the newest such copy.
pub struct Remote {
    files: Vec<FileDescriptor>,
    send: Send,
    /// The client's hold on what it copied, for as long as it is fetched.
    lock: Option<u32>,
    /// Which copy this is: fetching stops when it is no longer the newest.
    number: u64,
    /// Its fetching: not begun, or how it ended, and when it began.
    fetched: Mutex<(Option<bool>, Instant)>,
}

static NUMBER: AtomicU64 = AtomicU64::new(1);

/// The client copied something that is no files (or another client copied): what was being
/// fetched is let go.
pub fn forget_remote() {
    NUMBER.fetch_add(1, Ordering::Relaxed);
}

/// Where the copies are fetched to.
fn cache() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join("Library/Caches/hyperMAC/clipboard")
}

/// How a paste's wait for the files ended.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Came {
    /// They are in the copy's folder.
    Here,
    /// They are there, but who pasted waits no longer.
    Late,
    No,
}

impl Remote {
    pub fn new(files: &[FileDescriptor], send: Send, lock: Option<u32>) -> Arc<Self> {
        let number = NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
        Arc::new(Self { files: files.to_vec(), send, lock, number, fetched: Mutex::new((None, Instant::now())) })
    }

    fn is_folder(file: &FileDescriptor) -> bool {
        file.attributes
            .is_some_and(|attributes| attributes.contains(ClipboardFileAttributes::DIRECTORY))
    }

    /// How much there is to fetch, as the client says.
    pub fn bytes(&self) -> u64 {
        self.files.iter().filter_map(|file| file.file_size).sum()
    }

    /// How many files (the folders not counted).
    pub fn count(&self) -> usize {
        self.files.iter().filter(|file| !Self::is_folder(file)).count()
    }

    pub fn newest(&self) -> bool {
        NUMBER.load(Ordering::Relaxed) == self.number
    }

    /// The folder of this copy under the Mac's caches.
    pub fn folder(&self) -> PathBuf {
        cache().join(self.number.to_string())
    }

    /// The names at the top that are taken (`place_of`), as the pasteboard gets them.
    pub fn tops(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|file| file.relative_path.as_deref().is_none_or(str::is_empty))
            .filter(|file| place_of(&file.name).is_some())
            .map(|file| file.name.clone())
            .collect()
    }

    /// One question to the client, and its answer waited for (not on the session's thread).
    /// None: refused, or it did not come.
    fn ask(&self, index: i32, flags: FileContentsFlags, position: u64, size: u32) -> Option<Vec<u8>> {
        let stream = STREAM.fetch_add(1, Ordering::Relaxed);
        let (tell, told) = std::sync::mpsc::channel();
        waiting().get_or_insert_with(HashMap::new).insert(stream, tell);
        let sent = (self.send)(ClipboardMessage::SendFileContentsRequest(FileContentsRequest {
            stream_id: stream,
            index,
            flags,
            position,
            requested_size: size,
            data_id: self.lock,
        }));
        let answer = if sent { told.recv_timeout(PATIENCE).ok().flatten() } else { None };
        if let Some(all) = waiting().as_mut() {
            all.remove(&stream);
        }
        answer
    }

    /// One file of the client's, fetched into `path`.
    fn fetch(&self, index: i32, size: Option<u64>, path: &Path) -> std::io::Result<()> {
        let gone = || std::io::Error::other("the client no longer gives the file");
        let size = match size {
            Some(size) => size,
            None => {
                let answer = self.ask(index, FileContentsFlags::SIZE, 0, 8).ok_or_else(gone)?;
                u64::from_le_bytes(answer.get(..8).and_then(|b| b.try_into().ok()).ok_or_else(gone)?)
            }
        };
        let mut file = std::fs::File::create(path)?;
        let mut at = 0u64;
        while at < size {
            if !self.newest() {
                return Err(std::io::Error::other("another copy took its place"));
            }
            let want = u64::from(PIECE).min(size - at) as u32;
            let piece = self.ask(index, FileContentsFlags::RANGE, at, want).ok_or_else(gone)?;
            if piece.is_empty() {
                return Err(gone());
            }
            file.write_all(&piece)?;
            at += piece.len() as u64;
        }
        file.flush()
    }

    /// All of it into its folder: the files and folders at the top as they are named.
    fn fetch_all(&self) -> std::io::Result<()> {
        // (the copies before are of no use any more)
        let _ = std::fs::remove_dir_all(cache());
        let folder = self.folder();
        std::fs::create_dir_all(&folder)?;
        for (index, file) in self.files.iter().enumerate() {
            let mut place = folder.clone();
            if let Some(above) = file.relative_path.as_deref().filter(|path| !path.is_empty()) {
                let Some(above) = place_of(above) else { continue };
                place.push(above);
            }
            let Some(name) = place_of(&file.name) else {
                warn!(name = file.name, "CLIPRDR: a file of the client's with such a name is left out");
                continue;
            };
            place.push(name);
            if Self::is_folder(file) {
                std::fs::create_dir_all(&place)?;
            } else {
                if let Some(parent) = place.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                self.fetch(index as i32, file.file_size, &place)?;
            }
        }
        Ok(())
    }

    /// A paste asks for the files: fetched once, and waited for here (the thread that
    /// answers the promise's child, clip.rs).
    pub fn here(&self) -> Came {
        let mut fetched = self.fetched.lock().unwrap_or_else(|e| e.into_inner());
        match fetched.0 {
            Some(true) => return Came::Here,
            Some(false) => return Came::No,
            None => {}
        }
        let (count, bytes) = (self.count(), self.bytes());
        info!(count, bytes, "CLIPRDR: the client's files are pasted on the Mac: fetching");
        let start = Instant::now();
        fetched.1 = start;
        let result = self.fetch_all();
        let ms = start.elapsed().as_millis() as u64;
        fetched.0 = Some(result.is_ok());
        match result {
            Ok(()) if start.elapsed() > LATE => {
                info!(count, bytes, ms, "CLIPRDR: the client's files are on this Mac, later than the paste waited: for the next paste");
                Came::Late
            }
            Ok(()) => {
                info!(count, bytes, ms, "CLIPRDR: the client's files are on this Mac");
                Came::Here
            }
            Err(error) => {
                warn!(%error, ms, "CLIPRDR: the client's files did not come");
                Came::No
            }
        }
    }

    /// The promise is put anew after a paste that got nothing: what did not come is fetched
    /// again by the next paste.
    pub fn again(&self) {
        let mut fetched = self.fetched.lock().unwrap_or_else(|e| e.into_inner());
        if fetched.0 == Some(false) {
            fetched.0 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_offered_with_all_that_is_in_it() {
        let top = std::env::temp_dir().join(format!("macrdp-clipfiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(top.join("d/sub")).unwrap();
        std::fs::write(top.join("a.txt"), b"hello").unwrap();
        std::fs::write(top.join("d/b.bin"), [7u8; 10]).unwrap();
        std::fs::write(top.join("d/sub/c"), b"").unwrap();
        let offer = offer(&[top.join("a.txt"), top.join("d")]);
        let names: Vec<(Option<&str>, &str, Option<u64>)> = offer
            .descriptors
            .iter()
            .map(|d| (d.relative_path.as_deref(), d.name.as_str(), d.file_size))
            .collect();
        assert_eq!(
            names,
            vec![
                (None, "a.txt", Some(5)),
                (None, "d", Some(0)),
                (Some("d"), "b.bin", Some(10)),
                (Some("d"), "sub", Some(0)),
                (Some("d\\sub"), "c", Some(0)),
            ]
        );
        // a piece of a file, and its size
        let path = offer.paths.get(&(Some("d".to_owned()), "b.bin".to_owned())).unwrap();
        let ask = |flags, position, requested_size| FileContentsRequest {
            stream_id: 9,
            index: 2,
            flags,
            position,
            requested_size,
            data_id: None,
        };
        assert_eq!(answer(Some(path), &ask(FileContentsFlags::SIZE, 0, 8)).data_as_size().unwrap(), 10);
        assert_eq!(answer(Some(path), &ask(FileContentsFlags::RANGE, 4, 100)).data(), &[7u8; 6]);
        assert!(answer(None, &ask(FileContentsFlags::SIZE, 0, 8)).is_error());
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn a_remote_name_stays_inside_its_folder() {
        assert_eq!(place_of("a\\b.txt"), Some(PathBuf::from("a/b.txt")));
        assert_eq!(place_of("..\\b.txt"), None);
        assert_eq!(place_of("a/b"), None);
        assert_eq!(place_of(""), None);
    }
}
