use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Desktop,
    /// An icon folder; new subfolders get watched too when `recursive`.
    Icons { recursive: bool },
}

#[derive(Default)]
pub struct Changes {
    pub desktop: bool,
    pub icons: bool,
}

/// An inotify instance watching folders for changed `.desktop` files and
/// icons. Clones share the instance.
#[derive(Clone)]
pub struct DirWatch {
    fd: Rc<OwnedFd>,
    dirs: Rc<RefCell<HashMap<i32, (PathBuf, Kind)>>>,
}

const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_ATTRIB;

impl DirWatch {
    pub fn new(desktop_dirs: &[PathBuf], icon_dirs: &[PathBuf]) -> io::Result<DirWatch> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let watch = DirWatch { fd: Rc::new(unsafe { OwnedFd::from_raw_fd(raw) }), dirs: Default::default() };
        for dir in desktop_dirs {
            watch.add(dir, Kind::Desktop);
        }
        let mut seen = HashSet::new();
        for dir in icon_dirs {
            watch.add_tree(dir, &mut seen);
        }
        Ok(watch)
    }

    /// Also watches the folders holding these icon files (`Icon=/some/path.png`).
    pub fn watch_icon_files<'a>(&self, files: impl IntoIterator<Item = &'a Path>) {
        let parents: HashSet<&Path> = files.into_iter().filter_map(Path::parent).collect();
        for dir in parents {
            let watched = self.dirs.borrow().values().any(|(p, _)| p == dir);
            if !watched {
                self.add(dir, Kind::Icons { recursive: false });
            }
        }
    }

    fn add(&self, dir: &Path, kind: Kind) -> bool {
        let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return false };
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), MASK) };
        if wd < 0 {
            return false;
        }
        let mut dirs = self.dirs.borrow_mut();
        // A folder that is both keeps its desktop role.
        if !matches!(dirs.get(&wd), Some((_, Kind::Desktop))) {
            dirs.insert(wd, (dir.to_path_buf(), kind));
        }
        true
    }

    fn add_tree(&self, dir: &Path, seen: &mut HashSet<(u64, u64)>) {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(dir) else { return };
        if !meta.is_dir() || !seen.insert((meta.dev(), meta.ino())) {
            return;
        }
        if !self.add(dir, Kind::Icons { recursive: true }) {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            self.add_tree(&entry.path(), seen);
        }
    }

    /// Drains pending events and says what they touched.
    pub fn read_changes(&self) -> Changes {
        let mut buf = [0u8; 4096];
        let mut changes = Changes::default();
        let mut new_dirs = Vec::new();
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let header = std::mem::size_of::<libc::inotify_event>();
            let mut off = 0;
            while off + header <= n {
                let ev = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::inotify_event) };
                let name_len = ev.len as usize;
                let name = &buf[off + header..(off + header + name_len).min(n)];
                let name = name.split(|b| *b == 0).next().unwrap_or_default();
                off += header + name_len;

                if ev.mask & libc::IN_IGNORED != 0 {
                    self.dirs.borrow_mut().remove(&ev.wd);
                    continue;
                }
                let Some((dir, kind)) = self.dirs.borrow().get(&ev.wd).cloned() else { continue };
                match kind {
                    Kind::Desktop => changes.desktop |= name.ends_with(b".desktop"),
                    Kind::Icons { recursive } => {
                        changes.icons = true;
                        if recursive && ev.mask & libc::IN_ISDIR != 0 && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                            new_dirs.push(dir.join(std::ffi::OsStr::from_bytes(name)));
                        }
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        for dir in new_dirs {
            self.add_tree(&dir, &mut seen);
        }
        changes
    }
}

impl AsFd for DirWatch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_desktop_and_icon_changes() {
        let root = std::env::temp_dir().join(format!("launcher-watch-{}", std::process::id()));
        let (apps, icons, loose) = (root.join("applications"), root.join("icons/hicolor"), root.join("loose"));
        for d in [&apps, &icons, &loose] {
            std::fs::create_dir_all(d).unwrap();
        }
        let watch = DirWatch::new(&[apps.clone()], &[root.join("icons")]).unwrap();
        watch.watch_icon_files([loose.join("app.png").as_path()]);

        std::fs::write(apps.join("notes.txt"), "").unwrap();
        let c = watch.read_changes();
        assert!(!c.desktop && !c.icons);

        std::fs::write(apps.join("a.desktop"), "").unwrap();
        assert!(watch.read_changes().desktop);

        std::fs::write(icons.join("a.png"), "").unwrap();
        assert!(watch.read_changes().icons);

        // A size folder made after startup is watched from then on.
        std::fs::create_dir(icons.join("48x48")).unwrap();
        assert!(watch.read_changes().icons);
        std::fs::write(icons.join("48x48/a.png"), "").unwrap();
        assert!(watch.read_changes().icons);

        std::fs::write(loose.join("app.png"), "x").unwrap();
        assert!(watch.read_changes().icons);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
