use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs, io,
    io::Read,
    path::{Component, Path, PathBuf},
};

#[cfg(windows)]
pub mod mock;
#[cfg(windows)]
pub mod process;

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "unsafe sandbox path")
}

fn resolve(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|p| p == Component::ParentDir) {
        return Err(refused());
    }
    path.canonicalize()
}

#[cfg(windows)]
fn same(a: Component<'_>, b: Component<'_>) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let a: Vec<_> = a.as_os_str().encode_wide().collect();
    let b: Vec<_> = b.as_os_str().encode_wide().collect();
    // Both buffers remain valid for the duration of the comparison.
    unsafe {
        CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
            == CSTR_EQUAL
    }
}

#[cfg(not(windows))]
fn same(a: Component<'_>, b: Component<'_>) -> bool {
    a == b
}

fn contains(parent: &Path, child: &Path) -> bool {
    let mut components = child.components();
    parent
        .components()
        .all(|a| components.next().is_some_and(|b| same(a, b)))
}

pub struct Guard {
    temp: PathBuf,
    protected: Vec<PathBuf>,
}

impl Guard {
    pub fn new(temp: PathBuf, protected: Vec<PathBuf>) -> Self {
        Self { temp, protected }
    }

    pub fn inherited() -> io::Result<Self> {
        Self::from_lookup(env::temp_dir(), |key| env::var_os(key))
    }

    pub fn from_lookup(
        temp: PathBuf,
        mut lookup: impl FnMut(&str) -> Option<OsString>,
    ) -> io::Result<Self> {
        let home = lookup(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .ok_or_else(refused)?;
        let mut protected = vec![home.join(".claude"), home.join(".codex")];
        for key in ["CODEX_HOME", "CODEX_SQLITE_HOME", "CLAUDE_CONFIG_DIR"] {
            if let Some(value) = lookup(key) {
                protected.push(value.into());
            }
        }
        Ok(Self::new(temp, protected))
    }

    pub fn check(&self, path: &Path) -> io::Result<PathBuf> {
        let path = resolve(path)?;
        let temp = resolve(&self.temp)?;
        if !contains(&temp, &path) || contains(&path, &temp) {
            return Err(refused());
        }
        for protected in &self.protected {
            let protected = resolve(protected)?;
            if contains(&protected, &path) || contains(&path, &protected) {
                return Err(refused());
            }
        }
        Ok(path)
    }
}

pub const FOLDERS: [&str; 8] = [
    "profile",
    "codex",
    "sqlite",
    "claude",
    "appdata",
    "localappdata",
    "temp",
    "project",
];

pub struct Sandbox {
    root: PathBuf,
    guard: Guard,
}

impl Sandbox {
    pub fn new() -> io::Result<Self> {
        Self::with_extra_protected([])
    }

    pub fn with_extra_protected(extra: impl IntoIterator<Item = PathBuf>) -> io::Result<Self> {
        let mut guard = Guard::inherited()?;
        guard.protected.extend(extra);
        let temp = resolve(&guard.temp)?;
        for protected in &guard.protected {
            if contains(&resolve(protected)?, &temp) {
                return Err(refused());
            }
        }
        let root = tempfile::Builder::new()
            .prefix("maskl-provider-")
            .tempdir_in(env::temp_dir())?
            .keep();
        guard.check(&root)?;
        let sandbox = Self { root, guard };
        for folder in FOLDERS {
            fs::create_dir(sandbox.root.join(folder))?;
        }
        Ok(sandbox)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn guard(&self) -> &Guard {
        &self.guard
    }
}

fn link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn remove_tree(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if link(&metadata) {
        #[cfg(windows)]
        if metadata.is_dir() || {
            use std::os::windows::fs::FileTypeExt;
            metadata.file_type().is_symlink_dir()
        } {
            return fs::remove_dir(path);
        }
        return fs::remove_file(path);
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            remove_tree(&entry?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.guard.check(&self.root).is_ok()
            && fs::symlink_metadata(&self.root).is_ok_and(|m| !link(&m))
        {
            remove_tree(&self.root).expect("sandbox cleanup failed");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Dir,
    Link,
    File { size: u64, hash: [u8; 32] },
}

pub type Snapshot = BTreeMap<PathBuf, Entry>;

pub fn snapshot(root: &Path) -> io::Result<Snapshot> {
    fn walk(root: &Path, path: &Path, entries: &mut Snapshot) -> io::Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        let state = if link(&metadata) {
            Entry::Link
        } else if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                walk(root, &entry?.path(), entries)?;
            }
            Entry::Dir
        } else if metadata.is_file() {
            let mut file = fs::File::open(path)?;
            let mut hasher = Sha256::new();
            let mut buffer = [0; 8192];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
            }
            Entry::File {
                size: metadata.len(),
                hash: hasher.finalize().into(),
            }
        } else {
            return Err(io::Error::other("unsupported entry type"));
        };
        if path != root {
            entries.insert(path.strip_prefix(root).unwrap().into(), state);
        }
        Ok(())
    }
    let mut entries = Snapshot::new();
    walk(root, root, &mut entries)?;
    Ok(entries)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Diff {
    pub added: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub changed: Vec<PathBuf>,
}

pub fn diff(before: &Snapshot, after: &Snapshot) -> Diff {
    Diff {
        added: after
            .keys()
            .filter(|p| !before.contains_key(*p))
            .cloned()
            .collect(),
        removed: before
            .keys()
            .filter(|p| !after.contains_key(*p))
            .cloned()
            .collect(),
        changed: before
            .iter()
            .filter(|(p, v)| after.get(*p).is_some_and(|new| new != *v))
            .map(|(p, _)| p.clone())
            .collect(),
    }
}
