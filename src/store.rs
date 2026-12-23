//! Read-only access to provider storage. Nothing here writes or deletes.

use crate::model::{Origin, Root, RootKind, RootState};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File, Metadata},
    io::{self, BufRead, Read},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

/// `NotFound` means missing. Every other error, including one for a link, means unreadable.
pub fn entry_metadata(path: &Path) -> io::Result<Metadata> {
    unlinked(fs::symlink_metadata(path)?)
}

/// Refuses a link or another entry that can redirect a path.
pub fn unlinked(metadata: Metadata) -> io::Result<Metadata> {
    #[cfg(windows)]
    let redirects = {
        use std::os::windows::fs::MetadataExt;
        // Junctions and other reparse points can redirect an otherwise normal path.
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let redirects = false;
    if redirects || metadata.file_type().is_symlink() {
        return Err(refused("links are not followed"));
    }
    Ok(metadata)
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

/// Whether a path from session data may be looked at. Anything that is not surely on a drive of this
/// computer may not: only looking would make Windows contact a server that the data names.
#[cfg(windows)]
pub fn on_local_drive(path: &Path) -> bool {
    use std::path::Prefix;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // Works on the text only.
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = [letter.into(), b':'.into(), b'\\'.into(), 0];
    // SAFETY: the string ends with a zero and lives until the call returns.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    // Removable, fixed, CD and RAM disk. Not unknown, no such drive or network.
    matches!(kind, 2 | 3 | 5 | 6)
}

#[cfg(not(windows))]
pub fn on_local_drive(_: &Path) -> bool {
    true
}

/// Checks every component of `path` below `root` and that it ends in a regular file.
pub fn file_metadata(root: &Path, path: &Path) -> io::Result<Metadata> {
    let metadata = metadata_below(root, path)?;
    if metadata.is_file() {
        Ok(metadata)
    } else {
        Err(refused("not a regular file"))
    }
}

/// Checks that no component of `path` below `root` is a link or leaves the root.
pub fn metadata_below(root: &Path, path: &Path) -> io::Result<Metadata> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| refused("outside the root"))?;
    let mut components = relative.components().peekable();
    let mut checked = root.to_path_buf();
    // The store root itself may be a link; only entries below it must not be.
    if !fs::metadata(&checked)?.is_dir() {
        return Err(refused("the root is not a folder"));
    }
    while let Some(Component::Normal(component)) = components.next() {
        checked.push(component);
        let metadata = entry_metadata(&checked)?;
        if components.peek().is_none() {
            return Ok(metadata);
        }
        if !metadata.is_dir() {
            return Err(refused("not a folder"));
        }
    }
    Err(refused("unexpected path"))
}

/// The only way MASKL opens a provider file, except for SQLite's own reads of a Codex database.
/// Credentials are refused by name.
pub fn open(root: &Path, path: &Path) -> io::Result<File> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| refused("outside the root"))?;
    if is_secret(relative) {
        return Err(refused("credentials are never opened"));
    }
    file_metadata(root, path)?;
    File::open(path)
}

pub fn is_secret(relative: &Path) -> bool {
    relative.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        matches!(name.as_str(), "auth.json" | "secrets" | ".credentials.json")
            || name.ends_with(".key")
    })
}

/// Reads a small settings file. `None` means that it does not exist.
pub fn read_settings(root: &Path, name: &str) -> io::Result<Option<String>> {
    let file = match open(root, &root.join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let mut text = String::new();
    if file.take(LIMIT as u64 + 1).read_to_string(&mut text)? > LIMIT {
        return Err(refused("settings file is too large"));
    }
    Ok(Some(text))
}

const LIMIT: usize = 8 * 1024 * 1024;

// Discard oversized records through the next newline, so no suffix can be
// mistaken for a separate record.
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<usize> {
    line.clear();
    let mut count = 0;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(count);
        }
        let end = buf.iter().position(|&b| b == b'\n');
        let n = end.map_or(buf.len(), |i| i + 1);
        count += n;
        if count <= LIMIT {
            line.extend_from_slice(&buf[..n]);
        } else {
            line.clear();
        }
        reader.consume(n);
        if end.is_some() {
            return Ok(count);
        }
    }
}

/// Feeds each line until `feed` returns `false`. An oversized, incomplete or non-UTF-8 line is
/// `None`, so the caller cannot take the second record for the first.
pub fn read_lines(
    mut reader: impl BufRead,
    mut feed: impl FnMut(Option<&str>) -> bool,
) -> io::Result<()> {
    let mut line = Vec::new();
    while read_line(&mut reader, &mut line)? != 0 {
        // An oversized line was cleared, so it has no newline either.
        let text = line
            .strip_suffix(b"\n")
            .and_then(|line| std::str::from_utf8(line).ok());
        if !feed(text.map(|text| text.trim_end_matches('\r'))) {
            break;
        }
    }
    Ok(())
}

/// What was read from each file, with the size and time that the file had.
pub type Memo<T> = HashMap<PathBuf, (u64, SystemTime, T)>;

/// Reads a file only if its size or time is new. Without a time it is always read.
pub fn remembered<T: Clone>(
    memo: &mut Memo<T>,
    path: &Path,
    size: u64,
    modified: Option<SystemTime>,
    read: impl FnOnce() -> T,
) -> T {
    if let Some((known_size, known_time, value)) = memo.get(path)
        && *known_size == size
        && Some(*known_time) == modified
    {
        return value.clone();
    }
    let value = read();
    if let Some(modified) = modified {
        memo.insert(path.into(), (size, modified, value.clone()));
    }
    value
}

/// Looks up one environment variable. Passed in, so tests never see the real profile.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// A variable's value; an empty one counts as unset, as it does for both providers.
pub fn var(env: Env, name: &str) -> Option<PathBuf> {
    env(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn user_profile(env: Env) -> Option<PathBuf> {
    var(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
}

/// The provider's home: the folder in `variable`, otherwise `folder` in the user profile.
pub fn home_root(env: Env, kind: RootKind, variable: &str, folder: &str) -> Root {
    if let Some(path) = var(env, variable) {
        return root(kind, Origin::Environment, path);
    }
    match user_profile(env) {
        Some(profile) => root(kind, Origin::Default, profile.join(folder)),
        None => unknown(kind, Origin::Default, "the user profile folder is not set"),
    }
}

pub fn unknown(kind: RootKind, origin: Origin, reason: &'static str) -> Root {
    Root {
        kind,
        origin,
        state: RootState::Unknown(reason),
    }
}

/// Checks one candidate folder. A relative path depends on where the provider was started.
pub fn root(kind: RootKind, origin: Origin, path: PathBuf) -> Root {
    if !path.is_absolute() {
        return unknown(kind, origin, "the configured path is relative");
    }
    let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let state = match fs::read_dir(&path) {
        Ok(_) => RootState::Ready(path),
        // A link with a missing target is not a missing root.
        Err(error)
            if missing(&error) && fs::symlink_metadata(&path).is_err_and(|e| missing(&e)) =>
        {
            RootState::Missing(path)
        }
        Err(_) => RootState::Unreadable(path),
    };
    Root {
        kind,
        origin,
        state,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::{Inventory, Session};

    /// The length of every file below `path`, without following links.
    pub fn measured(path: &Path) -> u64 {
        match entry_metadata(path) {
            Ok(metadata) if metadata.is_dir() => fs::read_dir(path)
                .unwrap()
                .map(|entry| measured(&entry.unwrap().path()))
                .sum(),
            Ok(metadata) => metadata.len(),
            Err(_) => 0,
        }
    }

    /// The sum of all sizes in the inventory.
    pub fn listed(inventory: &Inventory) -> u64 {
        let kept = inventory.sessions.iter().flat_map(|s| &s.kept);
        let kept = kept.chain(&inventory.unassigned);
        inventory.sessions.iter().map(Session::size).sum::<u64>()
            + kept.filter_map(|kept| kept.size).sum::<u64>()
    }

    /// An environment with only the given variables.
    pub fn env(vars: &[(&str, &Path)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.into()))
            .collect();
        move |name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[cfg(windows)]
    pub fn junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(windows)]
    pub fn icacls(folder: &Path, args: [&str; 2]) {
        let status = std::process::Command::new("icacls")
            .arg(folder)
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn lines_are_bounded_and_bad_ones_are_reported() {
        let mut data = b"first\r\n".to_vec();
        data.extend(vec![b'x'; LIMIT + 1]);
        data.extend(b"\n\xff\nlast\npartial");
        let mut lines = Vec::new();
        read_lines(data.as_slice(), |line| {
            lines.push(line.map(str::to_owned));
            true
        })
        .unwrap();
        assert_eq!(
            lines,
            [Some("first".into()), None, None, Some("last".into()), None]
        );

        let mut count = 0;
        read_lines(data.as_slice(), |_| {
            count += 1;
            false
        })
        .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn a_file_is_read_again_only_after_a_change() {
        let mut memo = Memo::new();
        let mut read = |size, seconds: Option<u64>, value: &str| {
            let time = seconds.map(|s| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s));
            remembered(&mut memo, Path::new("a"), size, time, || value.to_owned())
        };
        assert_eq!(read(1, Some(1), "first"), "first");
        assert_eq!(read(1, Some(1), "unused"), "first");
        assert_eq!(read(2, Some(1), "size"), "size");
        assert_eq!(read(2, Some(2), "time"), "time");
        assert_eq!(read(2, None, "no time"), "no time");
        assert_eq!(read(2, Some(2), "unused"), "time");
    }

    #[test]
    fn credentials_and_paths_outside_the_root_are_never_opened() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("secrets")).unwrap();
        fs::write(temp.path().join("outside.txt"), "x").unwrap();
        for name in [
            "auth.json",
            "Auth.JSON",
            ".credentials.json",
            "1.ab.key",
            "secrets/a.txt",
        ] {
            fs::write(root.join(name), "x").unwrap();
            let error = open(&root, &root.join(name)).unwrap_err();
            assert_eq!(error.to_string(), "credentials are never opened", "{name}");
        }
        assert!(open(&root, &temp.path().join("outside.txt")).is_err());
        assert!(open(&root, &root.join("../outside.txt")).is_err());
        assert!(open(&root, &root).is_err());

        fs::write(root.join("a.jsonl"), "x").unwrap();
        assert!(open(&root, &root.join("a.jsonl")).is_ok());
        let error = open(&root, &root.join("b.jsonl")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(windows)]
    #[test]
    fn links_are_refused_below_the_root_but_the_root_may_be_one() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("a.jsonl"), "x").unwrap();
        let link = temp.path().join("link");
        junction(&link, &target);

        assert!(open(&link, &link.join("a.jsonl")).is_ok());
        let error = open(temp.path(), &link.join("a.jsonl")).unwrap_err();
        assert_eq!(error.to_string(), "links are not followed");

        let ready = root(RootKind::CodexHome, Origin::Default, link.clone());
        assert_eq!(ready.ready(), Some(link.as_path()));
        fs::remove_file(target.join("a.jsonl")).unwrap();
        fs::remove_dir(&target).unwrap();
        let dangling = root(RootKind::CodexHome, Origin::Default, link.clone());
        assert_eq!(dangling.state, RootState::Unreadable(link));
    }

    #[cfg(windows)]
    #[test]
    fn only_paths_on_drives_of_this_computer_are_local() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing").display().to_string();
        for local in [&path, &path.replace('\\', "/"), &format!(r"\\?\{path}")] {
            assert!(on_local_drive(Path::new(local)), "{local}");
        }
        // 192.0.2.1 is reserved for documentation, so nothing answers there.
        for remote in [
            r"\\192.0.2.1\share\x",
            "//192.0.2.1/share/x",
            r"\\192.0.2.1",
            r"\\?\UNC\192.0.2.1\share\x",
            r"\\.\UNC\192.0.2.1\share\x",
            r"\\?\GLOBALROOT\Device\Mup\192.0.2.1\share\x",
        ] {
            assert!(!on_local_drive(Path::new(remote)), "{remote}");
        }
    }

    #[test]
    fn missing_and_unreadable_roots_differ() {
        let temp = tempfile::tempdir().unwrap();
        let state = |path: &Path| root(RootKind::CodexHome, Origin::Default, path.into()).state;
        let absent = temp.path().join("absent");
        assert_eq!(state(&absent), RootState::Missing(absent.clone()));
        let file = temp.path().join("file");
        fs::write(&file, "x").unwrap();
        assert_eq!(state(&file), RootState::Unreadable(file.clone()));
        assert!(matches!(
            state(Path::new("relative")),
            RootState::Unknown(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn folder_without_list_permission_is_unreadable() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("denied");
        fs::create_dir(&folder).unwrap();
        // S-1-1-0 is Everyone; RD denies only listing this disposable folder.
        icacls(&folder, ["/deny", "*S-1-1-0:(RD)"]);
        let denied = root(RootKind::CodexHome, Origin::Default, folder.clone());
        icacls(&folder, ["/remove:d", "*S-1-1-0"]);
        assert_eq!(denied.state, RootState::Unreadable(folder.clone()));
        let restored = root(RootKind::CodexHome, Origin::Default, folder.clone());
        assert_eq!(restored.state, RootState::Ready(folder));
    }
}
