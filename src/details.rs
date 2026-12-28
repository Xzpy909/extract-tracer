//! Makes, replaces and removes files, and sets their times, permissions and attributes.
//!
//! What another system does not have is left out: Windows has no permissions as in Unix, and the
//! other systems do not use the attributes and the creation time of Windows. Not every file system
//! has all of these, which is no reason to lose a file. So nothing here fails because of them.

use crate::Details;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(windows)]
mod windows {
    pub(super) const HIDDEN: u32 = 2;
    /// The permission to change times and attributes.
    pub(super) const WRITE_ATTRIBUTES: u32 = 0x100;
    /// Without this, Windows does not open folders.
    pub(super) const FOLDERS_TOO: u32 = 0x0200_0000;
    pub(super) const DELETE_ON_CLOSE: u32 = 0x0400_0000;
}

/// Calls `make` with paths next to this one that are most likely free, until one of them is.
pub(crate) fn beside<T>(
    path: &Path,
    mut make: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<(T, PathBuf)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut tries = 0;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let new = path.with_file_name(format!(".extract-tracer-{}-{n}", std::process::id()));
        match make(&new) {
            Ok(t) => return Ok((t, new)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 100 => tries += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Makes a file. This fails if something is there, even if it is a link.
pub(crate) fn new_file(path: &Path, _details: &Details) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    if _details.hidden {
        // There is no safe function that hides a file later.
        std::os::windows::fs::OpenOptionsExt::attributes(&mut options, windows::HIDDEN);
    }
    options.open(path)
}

fn set_times(file: &File, details: &Details) {
    let mut times = FileTimes::new();
    if let Some(t) = details.modified {
        times = times.set_modified(t);
    }
    #[cfg(windows)]
    if let Some(t) = details.created {
        times = std::os::windows::fs::FileTimesExt::set_created(times, t);
    }
    let _ = file.set_times(times);
}

/// Sets the details of a file from `new_file`, when all of its data was written.
pub(crate) fn set(file: &File, details: &Details) {
    set_times(file, details);
    #[cfg(unix)]
    if let Some(mode) = details.mode {
        use std::os::unix::fs::PermissionsExt;
        // Without the bits that would run a program as another user.
        let _ = file.set_permissions(fs::Permissions::from_mode(mode & 0o777));
    }
    #[cfg(windows)]
    if details.read_only
        && let Ok(m) = file.metadata()
    {
        // This has the other attributes too, so they stay.
        let mut permissions = m.permissions();
        permissions.set_readonly(true);
        let _ = file.set_permissions(permissions);
    }
}

/// Sets the details of a folder, when everything in it was written.
#[cfg(not(windows))]
pub(crate) fn set_folder(path: &Path, details: &Details) {
    // Not all systems can open a folder.
    if let Ok(f) = File::open(path) {
        set(&f, details);
    }
}

/// Sets the details of a folder, when everything in it was written.
#[cfg(windows)]
pub(crate) fn set_folder(path: &Path, details: &Details) {
    use std::os::windows::fs::OpenOptionsExt;
    // This changes the time, so it has to be first.
    let attributes =
        (details.hidden || details.read_only).then(|| folder_attributes(path, details));
    let mut options = OpenOptions::new();
    options
        .access_mode(windows::WRITE_ATTRIBUTES)
        .custom_flags(windows::FOLDERS_TOO);
    if let Ok(f) = options.open(path) {
        set_times(&f, details);
    }
    if let Some(Ok(attributes)) = attributes {
        let _ = fs::set_permissions(path, attributes);
    }
}

/// The standard library can only hide something when it makes a file. But it can give a folder all
/// attributes of a file, so this makes a hidden one for a moment.
#[cfg(windows)]
fn folder_attributes(path: &Path, details: &Details) -> io::Result<fs::Permissions> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut permissions = if details.hidden {
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .attributes(windows::HIDDEN)
            .custom_flags(windows::DELETE_ON_CLOSE);
        let (file, _) = beside(&path.join("x"), |p| options.open(p))?;
        file.metadata()?.permissions()
    } else {
        fs::metadata(path)?.permissions()
    };
    permissions.set_readonly(details.read_only);
    Ok(permissions)
}

/// Makes a file for data that belongs to `path` later. Its name shows that it is not complete, if
/// the program cannot remove it any more.
pub(crate) fn new_part(path: &Path, details: &Details) -> io::Result<(File, PathBuf)> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".part");
    let part = path.with_file_name(name);
    match new_file(&part, details) {
        Ok(file) => Ok((file, part)),
        // The name can be taken, or too long.
        Err(_) => beside(path, |p| new_file(p, details)),
    }
}

/// Gives a finished file its name, if nothing has it.
pub(crate) fn put(new: &Path, path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(new, path),
        Err(e) => Err(e),
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
    }
}

/// Adds the mark that Windows gives to downloads. Not every file system can have it.
#[cfg(windows)]
pub(crate) fn mark(path: &Path, mark: &[u8]) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let _ = fs::write(stream, mark);
}

/// Other systems have no such mark.
#[cfg(not(windows))]
pub(crate) fn mark(_: &Path, _: &[u8]) {}

/// Puts a finished file or link in the place of an old one, which is lost only if this works.
pub(crate) fn replace(new: &Path, old: &Path) -> io::Result<()> {
    // Windows does not replace files that are read-only.
    #[cfg(windows)]
    {
        let m = fs::symlink_metadata(old)?;
        let before = m.permissions();
        if !m.is_symlink() && before.readonly() {
            let mut permissions = before.clone();
            // The lint is about Unix.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(old, permissions)?;
            return fs::rename(new, old).inspect_err(|_| {
                let _ = fs::set_permissions(old, before);
            });
        }
    }
    fs::rename(new, old)
}
