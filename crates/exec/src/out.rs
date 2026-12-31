//! `kubeclaw-exec out`: the file side of run file export, one JSON spec line on stdin, four operations
//! (clear, list, read, remove) under one root directory. The files are written by untrusted code, so no
//! path string is ever resolved from `/` below the root: the root is opened once with `O_NOFOLLOW`, and every
//! entry after that goes through `openat2` relative to a directory descriptor with symlinks, magic links,
//! `..` escapes and mount crossings refused by the kernel. A kernel without `openat2` is refused, never
//! worked around with path strings.

use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::ExitCode;

const MAX_DEPTH: usize = 8;
const MAX_COMPONENT: usize = 255;
const MAX_PATH: usize = 1024;
const MAX_ENTRIES: usize = 1000;
/// Directory entries one `list` looks at before it gives up and reports `more`.
const MAX_VISIT: usize = 20_000;
/// Directory levels `clear` follows down; a deeper tree is not cleared (the caller replaces the sandbox).
const MAX_CLEAR_DEPTH: usize = 128;
const CLEAR_BATCH: usize = 4096;
const MAX_SPEC_BYTES: usize = 16 * 1024;
const RESOLVE: u64 = libc::RESOLVE_BENEATH
    | libc::RESOLVE_NO_SYMLINKS
    | libc::RESOLVE_NO_MAGICLINKS
    | libc::RESOLVE_NO_XDEV;

/// Run one `out` spec against `root`, writing the answer (or, for `read`, the raw file bytes) to `out`.
pub fn run(root: &Path, spec: &[u8], out: &mut dyn Write) -> ExitCode {
    ExitCode::from(exec(root, spec, out))
}

fn exec(root: &Path, spec: &[u8], out: &mut dyn Write) -> u8 {
    let parsed: Option<Value> = if spec.len() > MAX_SPEC_BYTES {
        None
    } else {
        serde_json::from_slice(spec).ok()
    };
    let Some(v) = parsed.filter(|v| v["v"] == 1) else {
        return answer(out, &json!({"v":1,"error":"bad_spec"}));
    };
    let reply = match v["op"].as_str() {
        Some("clear") => Some(op_clear(root)),
        Some("list") => Some(op_list(root)),
        // Stdout of a read is the raw file stream: a bad spec is an exit status, never a JSON line.
        Some("read") => {
            return match ReadSpec::parse(&v) {
                Some(s) => op_read(root, &s, out),
                None => {
                    eprintln!("kubeclaw-exec out: bad read spec");
                    1
                }
            }
        }
        Some("remove") => RemoveSpec::parse(&v).map(|s| op_remove(root, &s)),
        _ => None,
    };
    answer(out, &reply.unwrap_or(json!({"v":1,"error":"bad_spec"})))
}

fn answer(out: &mut dyn Write, v: &Value) -> u8 {
    match writeln!(out, "{v}").and_then(|_| out.flush()) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// The wire error for a failed `clear` step.
fn classify(errno: i32) -> &'static str {
    match errno {
        libc::EXDEV => "out_cross_mount",
        libc::ENOSYS => "unsupported",
        _ => "clear_failed",
    }
}

fn errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

fn cstr(bytes: &[u8]) -> Option<CString> {
    CString::new(bytes).ok()
}

/// `openat2` relative to `dir` with every `RESOLVE_*` restriction; `Err` is the errno.
fn open_at(dir: RawFd, path: &CStr, flags: i32) -> Result<OwnedFd, i32> {
    // SAFETY: open_how is plain integers; all-zero is a valid value.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = RESOLVE;
    loop {
        // SAFETY: openat2 with a valid NUL-terminated path and a correctly sized open_how.
        let r = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir,
                path.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if r >= 0 {
            // SAFETY: a fresh descriptor we own.
            return Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) });
        }
        match errno() {
            libc::EINTR => continue,
            e => return Err(openat2_errno(e)),
        }
    }
}

/// A seccomp profile that blocks `openat2` answers EPERM; report it like a kernel without the call.
fn openat2_errno(e: i32) -> i32 {
    if e == libc::EPERM {
        libc::ENOSYS
    } else {
        e
    }
}

fn open_root(root: &Path) -> Result<OwnedFd, i32> {
    use std::os::unix::ffi::OsStrExt;
    let path = cstr(root.as_os_str().as_bytes()).ok_or(libc::EINVAL)?;
    loop {
        // SAFETY: open with a valid NUL-terminated path.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: a fresh descriptor we own.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        match errno() {
            libc::EINTR => continue,
            e => return Err(e),
        }
    }
}

fn fstat(fd: RawFd) -> Result<libc::stat, i32> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: fstat writes one stat into the buffer.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(errno());
    }
    // SAFETY: initialised by the successful call.
    Ok(unsafe { st.assume_init() })
}

fn kind(st: &libc::stat) -> u32 {
    st.st_mode & libc::S_IFMT
}

fn mtime_ns(st: &libc::stat) -> i64 {
    st.st_mtime
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_mtime_nsec)
}

/// Up to `limit` entry names of an open directory (not `.` or `..`), read from the start.
fn read_names(dir: &OwnedFd, limit: usize) -> Result<Vec<Vec<u8>>, i32> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: seek and dup on a descriptor we own; the dup is handed to fdopendir, which owns it.
    let dup = unsafe {
        libc::lseek(dir.as_raw_fd(), 0, libc::SEEK_SET);
        libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3)
    };
    if dup < 0 {
        return Err(errno());
    }
    // SAFETY: dup is a directory descriptor.
    let dirp = unsafe { libc::fdopendir(dup) };
    if dirp.is_null() {
        let e = errno();
        // SAFETY: closing the dup fdopendir did not take.
        unsafe { libc::close(dup) };
        return Err(e);
    }
    let mut names = Vec::new();
    let mut result = Ok(());
    while names.len() < limit {
        // SAFETY: errno is thread-local; readdir on a live DIR.
        let ent = unsafe {
            *libc::__errno_location() = 0;
            libc::readdir(dirp)
        };
        if ent.is_null() {
            if errno() != 0 {
                result = Err(errno());
            }
            break;
        }
        // SAFETY: d_name is NUL-terminated within the dirent.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            names.push(std::ffi::OsStr::from_bytes(name).as_bytes().to_vec());
        }
    }
    // SAFETY: closes the DIR and its dup.
    unsafe { libc::closedir(dirp) };
    result.map(|_| names)
}

// ---- clear ----

fn op_clear(root: &Path) -> Value {
    match clear_root(root) {
        Ok(n) => json!({"v":1,"cleared":n}),
        Err(e) => json!({"v":1,"error":classify(e)}),
    }
}

fn clear_root(root: &Path) -> Result<u64, i32> {
    use std::os::unix::ffi::OsStrExt;
    match open_root(root) {
        Ok(fd) => {
            let mut count = 0;
            clear_dir(&fd, 0, &mut count)?;
            Ok(count)
        }
        Err(libc::ENOENT) => Ok(0),
        Err(libc::ELOOP | libc::ENOTDIR) => {
            // A symlink or a file where the directory belongs: unlink the name, follow nothing.
            let path = cstr(root.as_os_str().as_bytes()).ok_or(libc::EINVAL)?;
            // SAFETY: unlink of a valid NUL-terminated path.
            if unsafe { libc::unlink(path.as_ptr()) } != 0 && errno() != libc::ENOENT {
                return Err(errno());
            }
            Ok(1)
        }
        Err(e) => Err(e),
    }
}

fn clear_dir(dir: &OwnedFd, depth: usize, count: &mut u64) -> Result<(), i32> {
    loop {
        let names = read_names(dir, CLEAR_BATCH)?;
        if names.is_empty() {
            return Ok(());
        }
        for name in names {
            clear_entry(dir.as_raw_fd(), &name, depth, count)?;
        }
    }
}

fn clear_entry(parent: RawFd, name: &[u8], depth: usize, count: &mut u64) -> Result<(), i32> {
    let name = cstr(name).ok_or(libc::EINVAL)?;
    let unlink = |flags: i32| -> Result<(), i32> {
        // SAFETY: unlinkat relative to a live directory descriptor.
        if unsafe { libc::unlinkat(parent, name.as_ptr(), flags) } == 0 {
            return Ok(());
        }
        match errno() {
            libc::ENOENT => Ok(()),
            e => Err(e),
        }
    };
    let probe = match open_at(parent, &name, libc::O_PATH | libc::O_NOFOLLOW) {
        Ok(fd) => fd,
        Err(libc::ENOENT) => return Ok(()),
        Err(libc::ELOOP) => {
            unlink(0)?;
            *count += 1;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let st = fstat(probe.as_raw_fd())?;
    drop(probe);
    if kind(&st) != libc::S_IFDIR {
        unlink(0)?;
        *count += 1;
        return Ok(());
    }
    if depth >= MAX_CLEAR_DEPTH {
        return Err(libc::ENAMETOOLONG);
    }
    for attempt in 0..3 {
        let dir = match open_at(
            parent,
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        ) {
            Ok(fd) => fd,
            Err(libc::ENOENT) => return Ok(()),
            Err(e) => return Err(e),
        };
        clear_dir(&dir, depth + 1, count)?;
        drop(dir);
        // SAFETY: unlinkat relative to a live directory descriptor.
        if unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
            return Ok(());
        }
        match errno() {
            libc::ENOENT => return Ok(()),
            // Something created an entry in the meantime: try again, a few times.
            libc::ENOTEMPTY | libc::EEXIST if attempt < 2 => {}
            e => return Err(e),
        }
    }
    Err(libc::ENOTEMPTY)
}

// ---- list ----

struct Entry {
    path: Vec<u8>,
    /// `Ok((size, dev, ino, mtime_ns))` for a regular file, `Err(why)` for a refusal.
    what: Result<(u64, u64, u64, i64), &'static str>,
    shown: String,
}

fn op_list(root: &Path) -> Value {
    let dir = match open_root(root) {
        Ok(fd) => fd,
        Err(libc::ENOENT) => return json!({"v":1,"files":[],"refused":[],"more":false}),
        Err(_) => return json!({"v":1,"error":"out_not_directory"}),
    };
    let mut entries = Vec::new();
    let mut visited = 0;
    let complete = match walk(&dir, &[], 1, &mut entries, &mut visited) {
        Ok(done) => done,
        Err(e) => return json!({"v":1,"error":classify(e)}),
    };
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let more = !complete || entries.len() > MAX_ENTRIES;
    entries.truncate(MAX_ENTRIES);
    let mut files = Vec::new();
    let mut refused = Vec::new();
    for e in entries {
        match e.what {
            Ok((size, dev, ino, mtime_ns)) => files
                .push(json!({"path":e.shown,"size":size,"dev":dev,"ino":ino,"mtime_ns":mtime_ns})),
            Err(why) => refused.push(json!({"path":e.shown,"why":why})),
        }
    }
    json!({"v":1,"files":files,"refused":refused,"more":more})
}

/// A path safe to print: valid UTF-8 with no control characters (anything else is replaced).
fn display(path: &[u8]) -> String {
    String::from_utf8_lossy(path)
        .chars()
        .map(|c| if spoofing(c) { '\u{fffd}' } else { c })
        .collect()
}

/// Characters that can make a name read differently from what it is: control characters plus the Unicode
/// format (Cf) and line/paragraph separator (Zl, Zp) characters.
fn spoofing(c: char) -> bool {
    c.is_control()
        || matches!(c as u32,
            0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2 | 0x180e
            | 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x206f | 0xfeff
            | 0xfff9..=0xfffb | 0x110bd | 0x110cd | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f)
}

fn name_ok(name: &[u8], path_len: usize) -> bool {
    name.len() <= MAX_COMPONENT
        && path_len <= MAX_PATH
        && std::str::from_utf8(name).is_ok_and(|s| !s.chars().any(spoofing))
}

/// Collect the entries below `dir` (whose own path is `prefix`, at component depth `depth - 1`).
/// `Ok(false)` when the visit budget ran out; `Err(errno)` only when the kernel lacks `openat2`.
fn walk(
    dir: &OwnedFd,
    prefix: &[u8],
    depth: usize,
    entries: &mut Vec<Entry>,
    visited: &mut usize,
) -> Result<bool, i32> {
    let names = read_names(dir, MAX_VISIT).unwrap_or_default();
    for name in names {
        *visited += 1;
        if *visited > MAX_VISIT {
            return Ok(false);
        }
        let mut path = prefix.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        let refuse = |why| Entry {
            shown: display(&path),
            path: path.clone(),
            what: Err(why),
        };
        if !name_ok(&name, path.len()) {
            entries.push(refuse("bad_name"));
            continue;
        }
        if depth > MAX_DEPTH {
            entries.push(refuse("too_deep"));
            continue;
        }
        let Some(c) = cstr(&name) else {
            entries.push(refuse("bad_name"));
            continue;
        };
        let probe = match open_at(dir.as_raw_fd(), &c, libc::O_PATH | libc::O_NOFOLLOW) {
            Ok(fd) => fd,
            Err(libc::ENOENT) => continue,
            Err(libc::ENOSYS) => return Err(libc::ENOSYS),
            Err(_) => {
                entries.push(refuse("not_regular"));
                continue;
            }
        };
        let Ok(st) = fstat(probe.as_raw_fd()) else {
            continue;
        };
        match kind(&st) {
            libc::S_IFREG => entries.push(Entry {
                shown: display(&path),
                path: path.clone(),
                what: Ok((st.st_size as u64, st.st_dev, st.st_ino, mtime_ns(&st))),
            }),
            libc::S_IFDIR => {
                drop(probe);
                let sub = open_at(
                    dir.as_raw_fd(),
                    &c,
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                );
                let Ok(sub) = sub else { continue };
                if fstat(sub.as_raw_fd())
                    .is_ok_and(|s2| s2.st_ino == st.st_ino && s2.st_dev == st.st_dev)
                    && !walk(&sub, &path, depth + 1, entries, visited)?
                {
                    return Ok(false);
                }
            }
            _ => entries.push(refuse("not_regular")),
        }
    }
    Ok(true)
}

// ---- read and remove ----

/// A relative path the walk could have produced: non-empty components, no `.` or `..`.
fn valid_rel(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH
        && !path.contains('\0')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

fn uint(v: &Value, key: &str) -> Option<u64> {
    v[key].as_u64()
}

struct ReadSpec {
    path: String,
    size: u64,
    dev: u64,
    ino: u64,
}

impl ReadSpec {
    fn parse(v: &Value) -> Option<ReadSpec> {
        let path = v["path"].as_str().filter(|p| valid_rel(p))?.to_string();
        Some(ReadSpec {
            path,
            size: uint(v, "size")?,
            dev: uint(v, "dev")?,
            ino: uint(v, "ino")?,
        })
    }
}

struct RemoveSpec {
    path: String,
    size: u64,
    dev: u64,
    ino: u64,
    mtime_ns: i64,
}

impl RemoveSpec {
    fn parse(v: &Value) -> Option<RemoveSpec> {
        let path = v["path"].as_str().filter(|p| valid_rel(p))?.to_string();
        Some(RemoveSpec {
            path,
            size: uint(v, "size")?,
            dev: uint(v, "dev")?,
            ino: uint(v, "ino")?,
            mtime_ns: v["mtime_ns"].as_i64()?,
        })
    }
}

fn is_regular_with(st: &libc::stat, dev: u64, ino: u64, size: u64) -> bool {
    kind(st) == libc::S_IFREG && st.st_dev == dev && st.st_ino == ino && st.st_size as u64 == size
}

/// Exactly `size` raw bytes of the named file, or no success: any mismatch, short read or write error exits 1.
fn op_read(root: &Path, s: &ReadSpec, out: &mut dyn Write) -> u8 {
    let fail = |why: &str| {
        eprintln!("kubeclaw-exec out: read refused: {why}");
        1
    };
    let Ok(rootfd) = open_root(root) else {
        return fail("root");
    };
    let Some(path) = cstr(s.path.as_bytes()) else {
        return fail("path");
    };
    // Look first without opening: a device node, FIFO or socket is never opened.
    let Ok(probe) = open_at(rootfd.as_raw_fd(), &path, libc::O_PATH | libc::O_NOFOLLOW) else {
        return fail("open");
    };
    match fstat(probe.as_raw_fd()) {
        Ok(st) if is_regular_with(&st, s.dev, s.ino, s.size) => {}
        _ => return fail("the file is not the one that was listed"),
    }
    drop(probe);
    // O_NONBLOCK and O_NOCTTY as defence in depth should the name be swapped between the probe and the open.
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    let Ok(file) = open_at(rootfd.as_raw_fd(), &path, flags) else {
        return fail("open");
    };
    let fd = file.as_raw_fd();
    let before = match fstat(fd) {
        Ok(st) if is_regular_with(&st, s.dev, s.ino, s.size) => st,
        _ => return fail("the file is not the one that was listed"),
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut left = s.size;
    while left > 0 {
        let want = buf.len().min(left as usize);
        // SAFETY: read into a buffer at least `want` long.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), want) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n <= 0 {
            return fail("short read");
        }
        if out.write_all(&buf[..n as usize]).is_err() {
            return fail("write");
        }
        left -= n as u64;
    }
    if out.flush().is_err() {
        return fail("write");
    }
    // Any write to the file while it was copied (even one that kept the length) makes the bytes sent a mix.
    match fstat(fd) {
        Ok(after) if same_version(&before, &after) => 0,
        _ => fail("the file changed while it was read"),
    }
}

fn same_version(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_dev == b.st_dev
        && a.st_ino == b.st_ino
        && a.st_size == b.st_size
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
        && a.st_ctime == b.st_ctime
        && a.st_ctime_nsec == b.st_ctime_nsec
}

fn op_remove(root: &Path, s: &RemoveSpec) -> Value {
    json!({"v":1,"removed":remove(root, s).unwrap_or(false)})
}

fn remove(root: &Path, s: &RemoveSpec) -> Option<bool> {
    let rootfd = open_root(root).ok()?;
    let (dir, base) = match s.path.rsplit_once('/') {
        Some((d, b)) => (Some(d), b),
        None => (None, s.path.as_str()),
    };
    let parent = match dir {
        Some(d) => Some(
            open_at(
                rootfd.as_raw_fd(),
                &cstr(d.as_bytes())?,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
            .ok()?,
        ),
        None => None,
    };
    let parent_fd = parent
        .as_ref()
        .map_or(rootfd.as_raw_fd(), |p| p.as_raw_fd());
    let base = cstr(base.as_bytes())?;
    let probe = open_at(parent_fd, &base, libc::O_PATH | libc::O_NOFOLLOW).ok()?;
    let st = fstat(probe.as_raw_fd()).ok()?;
    if !is_regular_with(&st, s.dev, s.ino, s.size) || mtime_ns(&st) != s.mtime_ns {
        return Some(false);
    }
    // SAFETY: unlinkat relative to a live directory descriptor; it never follows a trailing symlink.
    Some(unsafe { libc::unlinkat(parent_fd, base.as_ptr(), 0) } == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, MetadataExt};
    use std::path::PathBuf;

    struct Env {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        root: PathBuf,
    }

    fn env() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        let root = base.join("out");
        std::fs::create_dir(&root).unwrap();
        Env {
            _tmp: tmp,
            base,
            root,
        }
    }

    fn call(root: &Path, spec: &Value) -> (u8, Vec<u8>) {
        let mut out = Vec::new();
        let code = exec(root, spec.to_string().as_bytes(), &mut out);
        (code, out)
    }

    fn call_json(root: &Path, spec: &Value) -> Value {
        let (code, out) = call(root, spec);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "one line: {text:?}");
        serde_json::from_str(&text).unwrap()
    }

    fn list(root: &Path) -> Value {
        call_json(root, &json!({"v":1,"op":"list"}))
    }

    fn clear(root: &Path) -> Value {
        call_json(root, &json!({"v":1,"op":"clear"}))
    }

    fn write(root: &Path, rel: &str, data: &[u8]) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    fn paths(v: &Value, key: &str) -> Vec<String> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    }

    fn read_spec(root: &Path, rel: &str) -> Value {
        let m = std::fs::metadata(root.join(rel)).unwrap();
        json!({"v":1,"op":"read","path":rel,"size":m.len(),"dev":m.dev(),"ino":m.ino()})
    }

    fn remove_spec(root: &Path, rel: &str) -> Value {
        let m = std::fs::metadata(root.join(rel)).unwrap();
        let ns = m.mtime() * 1_000_000_000 + m.mtime_nsec();
        json!({"v":1,"op":"remove","path":rel,"dev":m.dev(),"ino":m.ino(),"size":m.len(),"mtime_ns":ns})
    }

    #[test]
    fn clear_empties_nested_trees_and_counts() {
        let e = env();
        write(&e.root, "a/b/c.bin", b"x");
        write(&e.root, "d.txt", b"y");
        let v = clear(&e.root);
        assert_eq!(v, json!({"v":1,"cleared":2}));
        assert!(e.root.is_dir());
        assert_eq!(std::fs::read_dir(&e.root).unwrap().count(), 0);
    }

    #[test]
    fn clear_unlinks_symlinks_without_following() {
        let e = env();
        let outside = e.base.join("outside.txt");
        std::fs::write(&outside, b"keep").unwrap();
        let outdir = e.base.join("outdir");
        std::fs::create_dir(&outdir).unwrap();
        std::fs::write(outdir.join("f"), b"keep").unwrap();
        symlink(&outside, e.root.join("link")).unwrap();
        symlink(&outdir, e.root.join("dirlink")).unwrap();
        let v = clear(&e.root);
        assert_eq!(v["cleared"], 2);
        assert_eq!(std::fs::read_dir(&e.root).unwrap().count(), 0);
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        assert_eq!(std::fs::read(outdir.join("f")).unwrap(), b"keep");
    }

    #[test]
    fn clear_unlinks_a_symlinked_root() {
        let e = env();
        let target = e.base.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("f"), b"keep").unwrap();
        let link = e.base.join("lnk");
        symlink(&target, &link).unwrap();
        let v = clear(&link);
        assert!(v["cleared"].is_u64());
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(std::fs::read(target.join("f")).unwrap(), b"keep");
    }

    #[test]
    fn clear_and_list_of_a_missing_root() {
        let e = env();
        let gone = e.base.join("missing");
        assert_eq!(clear(&gone), json!({"v":1,"cleared":0}));
        assert_eq!(
            list(&gone),
            json!({"v":1,"files":[],"refused":[],"more":false})
        );
    }

    #[test]
    fn list_orders_by_path_and_reports_identity() {
        let e = env();
        write(&e.root, "b.bin", b"bb");
        write(&e.root, "a/z.bin", b"zzz");
        write(&e.root, "a.b", b"q");
        let v = list(&e.root);
        assert_eq!(paths(&v, "files"), ["a.b", "a/z.bin", "b.bin"]);
        assert_eq!(v["more"], false);
        for f in v["files"].as_array().unwrap() {
            let m = std::fs::metadata(e.root.join(f["path"].as_str().unwrap())).unwrap();
            assert_eq!(f["size"], m.len());
            assert_eq!(f["dev"], m.dev());
            assert_eq!(f["ino"], m.ino());
            assert_eq!(f["mtime_ns"], m.mtime() * 1_000_000_000 + m.mtime_nsec());
        }
    }

    #[test]
    fn list_refuses_symlinks_fifos_sockets_as_not_regular() {
        let e = env();
        std::fs::write(e.base.join("t"), b"t").unwrap();
        symlink(e.base.join("t"), e.root.join("sym")).unwrap();
        symlink(&e.base, e.root.join("dsym")).unwrap();
        let fifo = std::ffi::CString::new(e.root.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let _sock = std::os::unix::net::UnixListener::bind(e.root.join("sock")).unwrap();
        write(&e.root, "ok.bin", b"1");
        let v = list(&e.root);
        assert_eq!(paths(&v, "files"), ["ok.bin"]);
        assert_eq!(paths(&v, "refused"), ["dsym", "fifo", "sock", "sym"]);
        for r in v["refused"].as_array().unwrap() {
            assert_eq!(r["why"], "not_regular");
        }
    }

    #[test]
    fn list_refuses_control_characters() {
        let e = env();
        write(&e.root, "a\nb", b"1");
        write(&e.root, "\x07", b"1");
        write(&e.root, "dir with space/ü%.bin", b"1");
        let v = list(&e.root);
        assert_eq!(paths(&v, "files"), ["dir with space/ü%.bin"]);
        let r = v["refused"].as_array().unwrap();
        assert_eq!(r.len(), 2);
        for x in r {
            assert_eq!(x["why"], "bad_name");
            let p = x["path"].as_str().unwrap();
            assert!(!p.chars().any(|c| c.is_control()), "{p:?}");
        }
    }

    #[test]
    fn list_refuses_invalid_utf8_names() {
        let e = env();
        let name = std::ffi::OsStr::from_bytes(b"bad\xff\xfe.bin");
        std::fs::write(e.root.join(name), b"1").unwrap();
        let v = list(&e.root);
        assert!(paths(&v, "files").is_empty());
        assert_eq!(v["refused"][0]["why"], "bad_name");
    }

    #[test]
    fn list_refuses_long_components_paths_and_depth() {
        let e = env();
        // (a 256-byte component cannot exist on Linux; the check is defensive)
        write(&e.root, &"n".repeat(255), b"1");
        // 5 components of 250 bytes: the path is over 1024 bytes
        let long = vec!["m".repeat(250); 5].join("/");
        write(&e.root, &long, b"1");
        write(&e.root, "1/2/3/4/5/6/7/8.bin", b"1");
        write(&e.root, "1/2/3/4/5/6/7/8/9.bin", b"1");
        let v = list(&e.root);
        assert_eq!(
            paths(&v, "files"),
            ["1/2/3/4/5/6/7/8.bin".to_string(), "n".repeat(255)]
        );
        let refused: Vec<(String, String)> = v["refused"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["path"].as_str().unwrap().to_string(),
                    r["why"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(refused.len(), 2, "{refused:?}");
        assert!(refused
            .iter()
            .any(|(p, w)| p == "1/2/3/4/5/6/7/8/9.bin" && w == "too_deep"));
        assert_eq!(refused.iter().filter(|(_, w)| w == "bad_name").count(), 1);
    }

    #[test]
    fn list_stops_at_1000_entries_with_more() {
        let e = env();
        for i in 0..1000 {
            write(&e.root, &format!("f{i:04}"), b"1");
        }
        let v = list(&e.root);
        assert_eq!(v["files"].as_array().unwrap().len(), 1000);
        assert_eq!(v["more"], false);
        write(&e.root, "g", b"1");
        let v = list(&e.root);
        assert_eq!(v["files"].as_array().unwrap().len(), 1000);
        assert_eq!(v["more"], true);
        assert_eq!(paths(&v, "files")[0], "f0000");
    }

    #[test]
    fn list_of_a_non_directory_root_is_an_error() {
        let e = env();
        let f = e.base.join("file");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(list(&f), json!({"v":1,"error":"out_not_directory"}));
        let l = e.base.join("l");
        symlink(&e.root, &l).unwrap();
        assert_eq!(list(&l), json!({"v":1,"error":"out_not_directory"}));
    }

    #[test]
    fn read_writes_exact_raw_bytes() {
        let e = env();
        let mut data: Vec<u8> = (0..=255u8).collect();
        data.extend_from_slice(&[0, 0xff, 0xfe, 0xc0, b'\n', b'\r', 0]);
        data.extend(std::iter::repeat_n(0xab, 200_000));
        write(&e.root, "d/x.bin", &data);
        let (code, out) = call(&e.root, &read_spec(&e.root, "d/x.bin"));
        assert_eq!(code, 0);
        assert_eq!(out, data);
        write(&e.root, "empty", b"");
        let (code, out) = call(&e.root, &read_spec(&e.root, "empty"));
        assert_eq!((code, out.len()), (0, 0));
    }

    #[test]
    fn read_refuses_a_replaced_inode() {
        let e = env();
        write(&e.root, "f", b"original");
        let spec = read_spec(&e.root, "f");
        // Move the original aside instead of deleting it: a freed inode is often handed straight back (ext4), and a new file with the
        // same inode and size is the same identity. The original stays alive, so the replacement's inode differs.
        std::fs::rename(e.root.join("f"), e.root.join("f.old")).unwrap();
        write(&e.root, "f", b"original");
        assert_ne!(
            std::fs::metadata(e.root.join("f")).unwrap().ino(),
            spec["ino"].as_u64().unwrap()
        );
        let (code, out) = call(&e.root, &spec);
        assert_ne!(code, 0);
        assert!(out.is_empty());
    }

    /// Rewrites the file in place (same length) after the first chunk has been written.
    struct RewriteMidRead {
        path: PathBuf,
        done: bool,
        out: Vec<u8>,
    }

    impl Write for RewriteMidRead {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.out.extend_from_slice(b);
            if !self.done {
                self.done = true;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&self.path)
                    .unwrap();
                f.write_all(b"X").unwrap();
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn read_refuses_a_same_length_rewrite_during_the_copy() {
        let e = env();
        write(&e.root, "f", &vec![b'a'; 200_000]);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let spec = read_spec(&e.root, "f");
        let mut w = RewriteMidRead {
            path: e.root.join("f"),
            done: false,
            out: Vec::new(),
        };
        let code = exec(&e.root, spec.to_string().as_bytes(), &mut w);
        assert_ne!(code, 0);
    }

    #[test]
    fn read_never_opens_a_fifo() {
        let e = env();
        let fifo = std::ffi::CString::new(e.root.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // A writer-less FIFO opened O_RDONLY without O_NONBLOCK would block; opened with one it would
        // succeed. Either way the kind check refuses it before the open: exit 1, no bytes.
        let fm = std::fs::symlink_metadata(e.root.join("fifo")).unwrap();
        let s = json!({"v":1,"op":"read","path":"fifo","size":0,"dev":fm.dev(),"ino":fm.ino()});
        let (code, out) = call(&e.root, &s);
        assert_eq!(code, 1);
        assert!(out.is_empty());
    }

    #[test]
    fn list_refuses_format_and_separator_characters() {
        let e = env();
        for (i, c) in [
            '\u{202e}', '\u{200b}', '\u{2066}', '\u{feff}', '\u{2028}', '\u{2029}', '\u{890}',
            '\u{891}',
        ]
        .into_iter()
        .enumerate()
        {
            write(&e.root, &format!("f{i}{c}.bin"), b"1");
        }
        write(&e.root, "ok-ü-日本.bin", b"1");
        let v = list(&e.root);
        assert_eq!(paths(&v, "files"), ["ok-ü-日本.bin"]);
        let r = v["refused"].as_array().unwrap();
        assert_eq!(r.len(), 8);
        for x in r {
            assert_eq!(x["why"], "bad_name");
            assert!(!x["path"].as_str().unwrap().chars().any(spoofing));
        }
    }

    #[test]
    fn read_refuses_a_changed_size() {
        let e = env();
        write(&e.root, "f", b"original");
        let spec = read_spec(&e.root, "f");
        std::fs::OpenOptions::new()
            .append(true)
            .open(e.root.join("f"))
            .unwrap()
            .write_all(b"more")
            .unwrap();
        let (code, out) = call(&e.root, &spec);
        assert_ne!(code, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn read_refuses_links_special_files_and_escapes() {
        let e = env();
        std::fs::write(e.base.join("secret"), b"secret").unwrap();
        symlink(e.base.join("secret"), e.root.join("sym")).unwrap();
        symlink(&e.base, e.root.join("dsym")).unwrap();
        write(&e.root, "real/x", b"1");
        let m = std::fs::metadata(e.base.join("secret")).unwrap();
        for path in [
            "sym",
            "dsym/secret",
            "../secret",
            "/etc/passwd",
            "real/../real/x",
            "",
            "a//b",
            ".",
        ] {
            let s =
                json!({"v":1,"op":"read","path":path,"size":m.len(),"dev":m.dev(),"ino":m.ino()});
            let (code, out) = call(&e.root, &s);
            assert_ne!(code, 0, "{path}");
            assert!(out.is_empty(), "{path}");
        }
        let fifo = std::ffi::CString::new(e.root.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let fm = std::fs::symlink_metadata(e.root.join("fifo")).unwrap();
        let s = json!({"v":1,"op":"read","path":"fifo","size":0,"dev":fm.dev(),"ino":fm.ino()});
        let (code, out) = call(&e.root, &s);
        assert_ne!(code, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn an_intermediate_symlink_inside_the_root_is_not_followed() {
        let e = env();
        write(&e.root, "real/x", b"abc");
        symlink("real", e.root.join("rl")).unwrap();
        let mut spec = read_spec(&e.root, "real/x");
        spec["path"] = json!("rl/x");
        let (code, out) = call(&e.root, &spec);
        assert_ne!(code, 0);
        assert!(out.is_empty());
        let mut spec = remove_spec(&e.root, "real/x");
        spec["path"] = json!("rl/x");
        assert_eq!(call_json(&e.root, &spec)["removed"], false);
        assert!(e.root.join("real/x").exists());
    }

    #[test]
    fn remove_unlinks_a_matching_file() {
        let e = env();
        write(&e.root, "a/f", b"abc");
        let v = call_json(&e.root, &remove_spec(&e.root, "a/f"));
        assert_eq!(v, json!({"v":1,"removed":true}));
        assert!(!e.root.join("a/f").exists());
    }

    #[test]
    fn remove_keeps_a_changed_file() {
        let e = env();
        write(&e.root, "f", b"abc");
        let spec = remove_spec(&e.root, "f");
        // same size, new mtime
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(e.root.join("f"))
            .unwrap();
        f.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000),
        )
        .unwrap();
        drop(f);
        let v = call_json(&e.root, &spec);
        assert_eq!(v, json!({"v":1,"removed":false}));
        assert!(e.root.join("f").exists());
        // changed size
        let spec = remove_spec(&e.root, "f");
        std::fs::write(e.root.join("f"), b"abcdef").unwrap();
        let v = call_json(&e.root, &spec);
        assert_eq!(v["removed"], false);
        // a replaced inode
        let spec = remove_spec(&e.root, "f");
        std::fs::remove_file(e.root.join("f")).unwrap();
        write(&e.root, "f", b"abcdef");
        let v = call_json(&e.root, &spec);
        assert_eq!(v["removed"], false);
        assert!(e.root.join("f").exists());
        // a vanished file
        std::fs::remove_file(e.root.join("f")).unwrap();
        assert_eq!(call_json(&e.root, &spec)["removed"], false);
    }

    #[test]
    fn remove_never_follows_a_symlink() {
        let e = env();
        std::fs::write(e.base.join("t"), b"t").unwrap();
        symlink(e.base.join("t"), e.root.join("sym")).unwrap();
        let m = std::fs::metadata(e.base.join("t")).unwrap();
        let ns = m.mtime() * 1_000_000_000 + m.mtime_nsec();
        let s = json!({"v":1,"op":"remove","path":"sym","dev":m.dev(),"ino":m.ino(),"size":m.len(),"mtime_ns":ns});
        assert_eq!(call_json(&e.root, &s)["removed"], false);
        assert!(e.base.join("t").exists());
        assert!(std::fs::symlink_metadata(e.root.join("sym")).is_ok());
    }

    #[test]
    fn remove_of_a_hard_link_removes_only_that_name() {
        let e = env();
        write(&e.root, "one", b"abc");
        std::fs::hard_link(e.root.join("one"), e.root.join("two")).unwrap();
        let v = call_json(&e.root, &remove_spec(&e.root, "one"));
        assert_eq!(v["removed"], true);
        assert!(!e.root.join("one").exists());
        assert_eq!(std::fs::read(e.root.join("two")).unwrap(), b"abc");
    }

    #[test]
    fn a_bad_spec_is_answered_in_band() {
        let e = env();
        for s in [
            json!({"v":2}),
            json!({"v":1}),
            json!({"v":1,"op":"explode"}),
            json!([1]),
            json!({"v":1,"op":"remove","path":"x"}),
        ] {
            assert_eq!(call_json(&e.root, &s), json!({"v":1,"error":"bad_spec"}));
        }
        let mut out = Vec::new();
        assert_eq!(exec(&e.root, b"not json", &mut out), 0);
        let line: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(line, json!({"v":1,"error":"bad_spec"}));
    }

    #[test]
    fn exdev_maps_to_out_cross_mount() {
        assert_eq!(classify(libc::EXDEV), "out_cross_mount");
        assert_eq!(classify(libc::ENOSYS), "unsupported");
        assert_eq!(classify(libc::EIO), "clear_failed");
        // A seccomp-blocked openat2 (EPERM) is reported like a missing one.
        assert_eq!(classify(openat2_errno(libc::EPERM)), "unsupported");
        assert_eq!(classify(openat2_errno(libc::ENOSYS)), "unsupported");
        assert_eq!(openat2_errno(libc::EXDEV), libc::EXDEV);
    }
}
