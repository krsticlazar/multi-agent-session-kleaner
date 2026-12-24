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
mod claude_delete;
#[cfg(windows)]
mod claude_interactive;
#[cfg(windows)]
mod claude_leftover;
#[cfg(windows)]
mod claude_purge;
#[cfg(windows)]
mod codex_delete;
#[cfg(windows)]
mod executor;
#[cfg(windows)]
mod gui;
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

/// Like `resolve`, but a protected folder that does not exist yet stays protected by its name.
fn resolve_protected(path: &Path) -> io::Result<PathBuf> {
    let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    match resolve(path) {
        // A dangling link also resolves to NotFound, and it must still refuse.
        Err(error) if missing(&error) && fs::symlink_metadata(path).is_err_and(|e| missing(&e)) => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(error);
            };
            Ok(resolve(parent)?.join(name))
        }
        result => result,
    }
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
            let protected = resolve_protected(protected)?;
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
        Self::create(extra, "")
    }

    /// A sandbox whose path, and so every folder in it, also holds `suffix`.
    pub fn named(suffix: &str) -> io::Result<Self> {
        Self::create([], suffix)
    }

    fn create(extra: impl IntoIterator<Item = PathBuf>, suffix: &str) -> io::Result<Self> {
        let mut guard = Guard::inherited()?;
        guard.protected.extend(extra);
        let temp = resolve(&guard.temp)?;
        for protected in &guard.protected {
            if contains(&resolve_protected(protected)?, &temp) {
                return Err(refused());
            }
        }
        let root = tempfile::Builder::new()
            .prefix(&format!("maskl-provider-{suffix}"))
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
            match remove_tree(&self.root) {
                // A second panic would hide the first one.
                Err(error) if std::thread::panicking() => println!("sandbox cleanup: {error}"),
                result => result.expect("sandbox cleanup failed"),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Dir,
    Link(PathBuf),
    File { size: u64, hash: [u8; 32] },
}

pub type Snapshot = BTreeMap<PathBuf, Entry>;

pub fn snapshot(root: &Path) -> io::Result<Snapshot> {
    fn walk(root: &Path, path: &Path, entries: &mut Snapshot) -> io::Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        let state = if link(&metadata) {
            if path == root {
                return Err(refused());
            }
            // A Unix socket is a reparse point without a target, which is not an OS error.
            Entry::Link(match fs::read_link(path) {
                Err(error) if error.raw_os_error().is_none() => PathBuf::new(),
                target => target?,
            })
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

/// Returns the `.claude` or `.codex` folder of `home` that `content` spells out, if any.
pub fn home_mention(home: &Path, content: &[u8]) -> Option<String> {
    fn normal(text: &str) -> String {
        let mut text = text.to_lowercase().replace('\\', "/");
        while text.contains("//") {
            text = text.replace("//", "/");
        }
        text
    }
    // Without the drive, so `C:`, `\\?\C:` and `/c/` spellings all match.
    let home: PathBuf = home
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    let content = normal(&String::from_utf8_lossy(content));
    [".claude", ".codex"]
        .map(|folder| normal(&format!("/{}/{folder}", home.to_string_lossy())))
        .into_iter()
        .find(|needle| content.contains(needle))
}

/// Lists entries under `home`'s `.claude` and `.codex` whose names contain a session ID or the
/// sandbox prefix. Reads names only: opens no file and follows no link.
pub fn traces(home: &Path, ids: &[String]) -> io::Result<Vec<PathBuf>> {
    fn walk(dir: &Path, needles: &[String], found: &mut Vec<PathBuf>) -> io::Result<()> {
        // A live session may remove entries while we walk.
        let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
        let entries = match fs::read_dir(dir) {
            Err(error) if gone(&error) => return Ok(()),
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if needles.iter().any(|needle| name.contains(needle)) {
                found.push(entry.path());
            }
            match entry.metadata() {
                Ok(metadata) if metadata.is_dir() && !link(&metadata) => {
                    walk(&entry.path(), needles, found)?
                }
                Err(error) if !gone(&error) => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
    let mut needles: Vec<_> = ids.iter().map(|id| id.to_lowercase()).collect();
    needles.push("maskl-provider-".into());
    let mut found = Vec::new();
    for folder in [".claude", ".codex"] {
        let root = home.join(folder);
        match fs::symlink_metadata(&root) {
            // Skipping a linked root would pass without having looked.
            Ok(metadata) if link(&metadata) => return Err(refused()),
            Ok(_) => walk(&root, &needles, &mut found)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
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
