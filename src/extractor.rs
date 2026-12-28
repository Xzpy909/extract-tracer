use crate::names::{folded, is_safe_target, joined, numbered, parts};
use crate::{
    Details, Existing, ExtractHandler, ExtractOptions, ExtractReport, Item, Kind, SkipReason,
};
use crate::{details, names, parallel};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Files up to this size are written several at a time. Making a file can take longer than
/// writing its data, above all on Windows.
const SMALL: usize = 1 << 20;
/// How many files, and how much data, to hold back for that.
const MAX_PENDING: usize = 512;
const MAX_PENDING_SIZE: usize = 1 << 25;
/// How much of a large file to write at once.
const PIECE: usize = 1 << 17;

/// The parts of a path in the folder.
type Parts = Vec<String>;

/// Writes the entries of an archive to a folder.
///
/// Pass all entries to [`entry`](Self::entry), and then call [`finish`](Self::finish). `T` is an
/// entry, and `E` the error of the library that reads the archive. It has to come out of an
/// [`io::Error`] again when it went through [`Read`].
pub struct Extractor<T, E> {
    folder: PathBuf,
    options: ExtractOptions,
    report: ExtractReport<E>,
    /// Folders that are there for sure, and are not links.
    folders: HashSet<String>,
    /// The paths in the archive that were written so far, and where they are now if that is another
    /// path. Later entries with the same path replace them.
    written: HashMap<String, Option<Parts>>,
    /// Names that were made up, because something else had the right one.
    renamed: HashSet<String>,
    /// The first spelling of each path that is there now, by its `folded` form.
    spellings: HashMap<String, Parts>,
    /// The paths that are not those in the archive, because Windows does not allow them, and what
    /// they are in the archive.
    changed: HashMap<String, String>,
    /// Whether names have to be possible on Windows. Tests change this.
    windows: bool,
    /// Makes a link. Tests replace it, as not every system can refuse to.
    symlink: fn(&str, &Path) -> io::Result<()>,
    /// Links and copies to make at the end, with their number to keep their order.
    links: HashMap<Parts, (usize, T)>,
    link_count: usize,
    /// Folders whose details can only be set when nothing more is written to them.
    folder_details: Vec<(PathBuf, Details)>,
    /// Small files that were not written yet.
    pending: Vec<Pending<T>>,
    pending_size: usize,
    keeps_data: bool,
    last_data: Option<LastData>,
}

struct Pending<T> {
    entry: T,
    parts: Parts,
    place: Place,
    data: Arc<Vec<u8>>,
}

/// Data that is needed again, so that it does not have to be unpacked again.
enum LastData {
    Small(Arc<Vec<u8>>),
    /// The file that it was written to, and its size.
    Large(File, u64),
}

/// Where a file or link goes.
struct Place {
    parts: Parts,
    path: PathBuf,
    /// Whether something is there that has to be replaced.
    is_used: bool,
}

/// What to do with an entry.
enum Decision {
    Write(Place),
    Skip(SkipReason),
}

/// Whether extracting can go on.
enum Step<E> {
    Stopped,
    Failed(E),
}

impl<E: From<io::Error>> From<io::Error> for Step<E> {
    fn from(e: io::Error) -> Self {
        Step::Failed(e.into())
    }
}

#[cfg(unix)]
fn symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &str, link: &Path) -> io::Result<()> {
    let target = target.replace('/', "\\");
    // Windows has to know what the target is.
    if link.parent().is_some_and(|p| p.join(&target).is_dir()) {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[cfg(not(any(unix, windows)))]
fn symlink(_: &str, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn already_exists(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} already exists", path.display()),
    )
}

impl<T: Item, E: From<io::Error> + Send> Extractor<T, E> {
    /// Makes the folder, if it does not exist.
    pub fn new(folder: impl AsRef<Path>, options: &ExtractOptions) -> io::Result<Self> {
        let folder = folder.as_ref().to_owned();
        fs::create_dir_all(&folder)?;
        Ok(Extractor {
            folder,
            options: options.clone(),
            report: ExtractReport::default(),
            folders: HashSet::new(),
            written: HashMap::new(),
            renamed: HashSet::new(),
            spellings: HashMap::new(),
            changed: HashMap::new(),
            windows: cfg!(windows),
            symlink,
            links: HashMap::new(),
            link_count: 0,
            folder_details: Vec::new(),
            pending: Vec::new(),
            pending_size: 0,
            keeps_data: false,
            last_data: None,
        })
    }

    /// Whether it was stopped. Then no more entries are needed.
    pub fn is_stopped(&self) -> bool {
        self.options.stop.is_stopped()
    }

    /// Writes an entry. `data` has the data of a file, and is not used for anything else.
    ///
    /// An error means that extracting has to end, and belongs into [`finish`](Self::finish).
    pub fn entry(
        &mut self,
        entry: &T,
        data: &mut dyn Read,
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<(), E> {
        self.last_data = None;
        let result = self.any_entry(entry, Some(data), handler);
        self.after(entry, result)
    }

    /// Says whether the data of the entries that follow is needed again, for
    /// [`entry_again`](Self::entry_again).
    pub fn keep_data(&mut self, yes: bool) {
        self.keeps_data = yes;
    }

    /// Whether the data of the last entry was kept. This is not so if it was not written.
    pub fn has_data(&self) -> bool {
        self.last_data.is_some()
    }

    /// Writes a file with the same data as the last one.
    pub fn entry_again(&mut self, entry: &T, handler: &mut dyn ExtractHandler<T>) -> Result<(), E> {
        let result = self.any_entry(entry, None, handler);
        self.after(entry, result)
    }

    /// Reports that an entry could not be read. The result is as for [`entry`](Self::entry).
    pub fn fail(&mut self, entry: &T, error: E) -> Result<(), E> {
        self.after(entry, Err(Step::Failed(error)))
    }

    fn after(&mut self, entry: &T, result: Result<(), Step<E>>) -> Result<(), E> {
        match result {
            Ok(()) | Err(Step::Stopped) => Ok(()),
            // Reading can fail because of this.
            Err(Step::Failed(_)) if self.is_stopped() => Ok(()),
            Err(Step::Failed(e)) if self.options.keep_going => {
                self.report.failed.push((entry.path().to_owned(), e));
                Ok(())
            }
            Err(Step::Failed(e)) => Err(e),
        }
    }

    fn skip(&mut self, entry: &T, reason: SkipReason) {
        self.report.skipped.push((entry.path().to_owned(), reason));
    }

    fn path(&self, parts: &[String]) -> PathBuf {
        let mut path = self.folder.clone();
        path.extend(parts);
        path
    }

    /// Whether another entry was written to the same place, because the system does not tell upper
    /// and lower case apart. The file system decides that, and on Windows even each folder.
    fn is_taken(&self, parts: &[String]) -> io::Result<bool> {
        let Some(other) = self.spellings.get(&folded(parts)) else {
            return Ok(false);
        };
        // Below the first difference, both are in the same place if they are there.
        let Some(n) = parts.iter().zip(other).position(|(a, b)| a != b) else {
            return Ok(false);
        };
        // If these are two different things, the folder has both names.
        let (mut has_this, mut has_other) = (false, false);
        for item in fs::read_dir(self.path(&parts[..n]))? {
            let name = item?.file_name();
            has_this |= name == parts[n].as_str();
            has_other |= name == other[n].as_str();
        }
        Ok(!(has_this && has_other))
    }

    fn remember(&mut self, parts: &[String]) {
        self.spellings
            .entry(folded(parts))
            .or_insert_with(|| parts.to_vec());
    }

    /// Makes a folder and those above it. Returns why that is not possible, if it is not safe or
    /// another entry is in the way.
    fn make_folder(&mut self, parts: &[String]) -> Result<Option<SkipReason>, Step<E>> {
        for n in 1..=parts.len() {
            if self.folders.contains(&joined(&parts[..n])) {
                continue;
            }
            // A file with this name in another spelling may not be on the disk yet.
            if self.spellings.contains_key(&folded(&parts[..n])) {
                self.write_pending()?;
            }
            let path = self.path(&parts[..n]);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(m) if m.is_symlink() => return Ok(Some(SkipReason::UnsafePath)),
                Ok(_) if self.is_taken(&parts[..n])? => return Ok(Some(SkipReason::NameTaken)),
                Ok(_) => return Err(already_exists(&path).into()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
                Err(e) => return Err(e.into()),
            }
            self.folders.insert(joined(&parts[..n]));
            self.remember(&parts[..n]);
        }
        Ok(None)
    }

    /// Decides where to write an entry, and asks if something is there already.
    fn decide(
        &mut self,
        entry: &T,
        parts: &[String],
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<Decision, Step<E>> {
        // An earlier entry with the same path may have another name now.
        let before = self.written.get(&joined(parts));
        let is_ours = before.is_some();
        let parts = before.cloned().flatten().unwrap_or_else(|| parts.to_vec());
        // What is on the disk only counts with all files that belong there.
        if self.spellings.contains_key(&folded(&parts)) {
            self.write_pending()?;
        }
        let path = self.path(&parts);
        let is_dir = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Decision::Write(Place {
                    parts,
                    path,
                    is_used: false,
                }));
            }
            Err(e) => return Err(e.into()),
            Ok(m) => m.is_dir(),
        };
        let choice = if is_ours {
            Existing::Replace
        } else if self.renamed.contains(&joined(&parts)) {
            Existing::KeepBoth
        } else if self.is_taken(&parts)? {
            return Ok(Decision::Skip(SkipReason::NameTaken));
        } else {
            handler
                .exists(entry, &path)
                .unwrap_or(self.options.existing)
        };
        match choice {
            Existing::Skip => Ok(Decision::Skip(SkipReason::Exists)),
            Existing::Replace if !is_dir => Ok(Decision::Write(Place {
                parts,
                path,
                is_used: true,
            })),
            Existing::KeepBoth => Ok(Decision::Write(self.other_name(parts)?)),
            Existing::Fail | Existing::Replace => Err(already_exists(&path).into()),
        }
    }

    /// Finds a free name for a file.
    fn other_name(&mut self, mut parts: Parts) -> Result<Place, Step<E>> {
        let name = parts.pop().unwrap_or_default();
        for n in 2.. {
            parts.push(numbered(&name, n));
            let path = self.path(&parts);
            // Files that were not written yet have their names already.
            if !self.spellings.contains_key(&folded(&parts)) {
                match fs::symlink_metadata(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        self.renamed.insert(joined(&parts));
                        return Ok(Place {
                            parts,
                            path,
                            is_used: false,
                        });
                    }
                    Err(e) => return Err(e.into()),
                    Ok(_) => {}
                }
            }
            parts.pop();
        }
        Err(already_exists(&self.path(&parts)).into())
    }

    /// Whether no other entry has these names. Two paths can only become the same if one of them
    /// had to be changed.
    fn is_own_name(&mut self, entry: &T, parts: &[String]) -> bool {
        if entry.kind() == Kind::Directory {
            // Folders can be shared.
            return true;
        }
        let path = joined(parts);
        let Some(original) = names::parts(entry.path(), false).map(|p| joined(&p)) else {
            return false;
        };
        match self.changed.get(&path) {
            Some(other) => *other == original,
            None if path == original => true,
            None if self.written.contains_key(&path) || self.links.contains_key(parts) => false,
            None => {
                self.changed.insert(path, original);
                true
            }
        }
    }

    fn any_entry(
        &mut self,
        entry: &T,
        data: Option<&mut dyn Read>,
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<(), Step<E>> {
        if self.is_stopped() {
            return Err(Step::Stopped);
        }
        let Some(parts) = parts(entry.path(), self.windows) else {
            self.skip(entry, SkipReason::UnsafePath);
            return Ok(());
        };
        if self.windows && !self.is_own_name(entry, &parts) {
            self.skip(entry, SkipReason::NameTaken);
            return Ok(());
        }
        let kind = entry.kind();
        let Some((_, parents)) = parts.split_last() else {
            // This is the folder itself.
            if kind != Kind::Directory {
                self.skip(entry, SkipReason::UnsafePath);
            }
            return Ok(());
        };
        let problem = match kind {
            Kind::Other => Some(SkipReason::NotAFile),
            Kind::Directory => self.make_folder(&parts)?,
            _ => self.make_folder(parents)?,
        };
        if let Some(reason) = problem {
            self.skip(entry, reason);
            return Ok(());
        }
        match kind {
            Kind::Directory => self
                .folder_details
                .push((self.path(&parts), entry.details())),
            Kind::File => {
                self.links.remove(&parts);
                self.file(entry, parts, data, handler)?;
            }
            _ => {
                self.links.insert(parts, (self.link_count, entry.clone()));
                self.link_count += 1;
            }
        }
        Ok(())
    }

    fn file(
        &mut self,
        entry: &T,
        parts: Parts,
        data: Option<&mut dyn Read>,
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<(), Step<E>> {
        let last_data = self.last_data.take();
        let place = match self.decide(entry, &parts, handler)? {
            Decision::Write(place) => place,
            Decision::Skip(reason) => {
                self.skip(entry, reason);
                // Another copy can still use it.
                self.last_data = last_data;
                return Ok(());
            }
        };
        // Someone can have stopped it instead of answering.
        if self.is_stopped() {
            return Err(Step::Stopped);
        }
        let mut large;
        let data: &mut dyn Read = match (data, last_data) {
            (Some(data), _) => data,
            (None, Some(LastData::Small(data))) => {
                handler.progress(entry, data.len() as u64);
                return self.small_file(entry, parts, place, data);
            }
            (None, Some(LastData::Large(mut file, size))) => {
                file.rewind()?;
                large = Exact {
                    from: file,
                    left: size,
                };
                &mut large
            }
            (None, None) => {
                return Err(io::Error::other("the data of the last entry was not kept").into());
            }
        };
        // The size that the archive says could be wrong, so this only believes the data.
        let mut start = Vec::new();
        let mut is_at_end = false;
        while !is_at_end && start.len() <= SMALL {
            let from = start.len();
            (&mut *data).take(PIECE as u64).read_to_end(&mut start)?;
            is_at_end = start.len() - from < PIECE;
            handler.progress(entry, (start.len() - from) as u64);
            if self.is_stopped() {
                return Err(Step::Stopped);
            }
        }
        if is_at_end {
            return self.small_file(entry, parts, place, Arc::new(start));
        }

        let mut size = start.len() as u64;
        let stop = self.options.stop.clone();
        let mark = self.options.mark.clone();
        let file = write_file(&place, &entry.details(), mark.as_deref(), true, |file| {
            file.write_all(&start)?;
            start.truncate(PIECE);
            loop {
                let n = fill(data, &mut start)?;
                file.write_all(&start[..n])?;
                size += n as u64;
                handler.progress(entry, n as u64);
                if stop.is_stopped() {
                    return Err(Step::Stopped);
                }
                if n < start.len() {
                    return Ok(());
                }
            }
        })?;
        if self.keeps_data {
            self.last_data = Some(LastData::Large(file, size));
        }
        self.was_written(parts, place.parts, size);
        Ok(())
    }

    fn was_written(&mut self, parts: Parts, place: Parts, size: u64) {
        self.report.files += 1;
        self.report.bytes += size;
        self.is_there(parts, place);
    }

    fn is_there(&mut self, parts: Parts, place: Parts) {
        self.remember(&place);
        let key = joined(&parts);
        self.written
            .insert(key, Some(place).filter(|p| *p != parts));
    }

    fn small_file(
        &mut self,
        entry: &T,
        parts: Parts,
        place: Place,
        data: Arc<Vec<u8>>,
    ) -> Result<(), Step<E>> {
        if self.keeps_data {
            self.last_data = Some(LastData::Small(data.clone()));
        }
        self.pending_size += data.len();
        self.was_written(parts.clone(), place.parts.clone(), data.len() as u64);
        self.pending.push(Pending {
            entry: entry.clone(),
            parts,
            place,
            data,
        });
        if self.pending.len() >= MAX_PENDING || self.pending_size >= MAX_PENDING_SIZE {
            self.write_pending()?;
        }
        Ok(())
    }

    /// Writes the small files. Only returns an error if extracting has to end.
    fn write_pending(&mut self) -> Result<(), Step<E>> {
        self.pending_size = 0;
        let files = std::mem::take(&mut self.pending);
        let mark = self.options.mark.as_deref();
        let results = parallel::map(&files, |f| {
            write_file(&f.place, &f.entry.details(), mark, false, |file| {
                file.write_all(&f.data)
            })
            .map(drop)
        });
        let mut first = Ok(());
        for (f, result) in files.into_iter().zip(results) {
            let Err(e) = result else {
                continue;
            };
            self.report.files -= 1;
            self.report.bytes -= f.data.len() as u64;
            self.written.remove(&joined(&f.parts));
            let result = self.after(&f.entry, Err(e.into()));
            if first.is_ok() {
                first = result;
            }
        }
        first.map_err(Step::Failed)
    }

    /// Makes the links, sets the details of folders, and says what was done.
    ///
    /// `result` says whether all entries came. If it is an error of [`entry`](Self::entry), or the
    /// archive could not be read, this only makes sure that what is there is complete.
    pub fn finish(
        mut self,
        result: Result<(), E>,
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<ExtractReport<E>, E> {
        let mut result = match result {
            Err(_) if self.is_stopped() => Ok(()),
            Err(e) if self.options.keep_going => {
                self.report.ended_early = Some(e);
                Ok(())
            }
            r => r,
        };
        if let Err(Step::Failed(e)) = self.write_pending() {
            result = result.and(Err(e));
        }
        if result.is_ok() {
            result = self.make_links(handler);
        }
        // Folders inside of others come later, and have to be done first.
        self.folder_details.sort_by(|a, b| b.0.cmp(&a.0));
        for (path, details) in &self.folder_details {
            details::set_folder(path, details);
        }
        self.report.stopped = self.is_stopped();
        result.map(|()| self.report)
    }

    fn make_links(&mut self, handler: &mut dyn ExtractHandler<T>) -> Result<(), E> {
        let mut links: Vec<_> = std::mem::take(&mut self.links).into_iter().collect();
        // First copies, then links, and then other names, which links can have too.
        let order = |k| match k {
            Kind::Copy => 0,
            Kind::Symlink => 1,
            _ => 2,
        };
        links.sort_by_key(|(_, (n, e))| (order(e.kind()), *n));
        for (parts, (_, entry)) in links {
            if self.is_stopped() {
                break;
            }
            let result = self.link(parts, &entry, handler);
            self.after(&entry, result)?;
        }
        match self.write_pending() {
            Err(Step::Failed(e)) => Err(e),
            _ => Ok(()),
        }
    }

    fn link(
        &mut self,
        parts: Parts,
        entry: &T,
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<(), Step<E>> {
        let target = entry.link_target().unwrap_or_default();
        // A folder can be there by now, because other entries are in it.
        if self.folders.contains(&joined(&parts)) {
            self.skip(entry, SkipReason::UnsafePath);
            return Ok(());
        }
        if let Some(reason) = self.make_folder(&parts[..parts.len() - 1])? {
            self.skip(entry, reason);
            return Ok(());
        }
        let is_symlink = entry.kind() == Kind::Symlink;
        let mut from = PathBuf::new();
        if is_symlink {
            if !is_safe_target(target, parts.len() - 1, self.windows) {
                self.skip(entry, SkipReason::UnsafeLink);
                return Ok(());
            }
        } else {
            // Only files that were just written can get another name.
            self.write_pending()?;
            let original = self::parts(target, self.windows).filter(|t| *t != parts);
            let place = original.and_then(|t| {
                let place = self.written.get(&joined(&t))?;
                Some(self.path(place.as_ref().unwrap_or(&t)))
            });
            let Some(place) = place else {
                self.skip(entry, SkipReason::MissingTarget);
                return Ok(());
            };
            from = place;
        }
        if entry.kind() == Kind::Copy {
            // A link that took this place would be read here, but links come later.
            let mut data = File::open(&from)?;
            return self.file(entry, parts, Some(&mut data), handler);
        }

        let place = match self.decide(entry, &parts, handler)? {
            Decision::Write(place) => place,
            Decision::Skip(reason) => {
                self.skip(entry, reason);
                return Ok(());
            }
        };
        if self.is_stopped() {
            return Err(Step::Stopped);
        }
        let make = |path: &Path| {
            if is_symlink {
                (self.symlink)(target, path)
            } else {
                fs::hard_link(&from, path)
            }
        };
        let made = if place.is_used {
            details::beside(&place.path, make).map(|(_, new)| Some(new))
        } else {
            make(&place.path).map(|()| None)
        };
        match made {
            Ok(None) => {}
            Ok(Some(new)) => {
                let result = details::replace(&new, &place.path);
                // If both are names of the same file, renaming does nothing and keeps both.
                if result.is_err() || !is_symlink {
                    let _ = fs::remove_file(&new);
                }
                result?;
            }
            // Windows only lets some users make links, and some file systems have none. That is no
            // reason to lose the rest.
            Err(_) if is_symlink => {
                self.skip(entry, SkipReason::LinkRefused);
                return Ok(());
            }
            Err(_) => {
                // Without other names for files, this has to be a copy.
                let mut data = File::open(&from)?;
                return self.write_copy(entry, parts, place, &mut data, handler);
            }
        }
        if is_symlink {
            self.is_there(parts, place.parts);
        } else {
            self.was_written(parts, place.parts, 0);
        }
        Ok(())
    }

    fn write_copy(
        &mut self,
        entry: &T,
        parts: Parts,
        place: Place,
        data: &mut File,
        handler: &mut dyn ExtractHandler<T>,
    ) -> Result<(), Step<E>> {
        let mut buf = vec![0; PIECE];
        let mut size = 0;
        let stop = self.options.stop.clone();
        let mark = self.options.mark.clone();
        write_file(&place, &entry.details(), mark.as_deref(), true, |file| {
            loop {
                let n = fill(data, &mut buf)?;
                file.write_all(&buf[..n])?;
                size += n as u64;
                handler.progress(entry, n as u64);
                if stop.is_stopped() {
                    return Err(Step::Stopped);
                }
                if n < buf.len() {
                    return Ok(());
                }
            }
        })?;
        self.was_written(parts, place.parts, size);
        Ok(())
    }
}

/// Reads until the buffer is full or the data ends, as many small writes would be slow.
fn fill(from: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match from.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(got) => n += got,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// A file of this size that was just written. It is an error if it is shorter now.
struct Exact {
    from: File,
    left: u64,
}

impl Read for Exact {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let max = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(out.len());
        let n = self.from.read(&mut out[..max])?;
        if n == 0 && max > 0 {
            return Err(io::Error::other("a file was changed while it was unpacked"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Makes a file with the data that `write` writes to it. If that fails, nothing has changed. A
/// large one only gets its name when it is complete, as the program could end before that.
fn write_file<E: From<io::Error>>(
    place: &Place,
    details: &Details,
    mark: Option<&[u8]>,
    is_large: bool,
    write: impl FnOnce(&mut File) -> Result<(), E>,
) -> Result<File, E> {
    let (mut file, path) = if place.is_used {
        details::beside(&place.path, |p| details::new_file(p, details))?
    } else if is_large {
        details::new_part(&place.path, details)?
    } else {
        (details::new_file(&place.path, details)?, place.path.clone())
    };
    let result = write(&mut file).and_then(|()| {
        if let Some(mark) = mark {
            details::mark(&path, mark);
        }
        if place.is_used {
            details::replace(&path, &place.path)?;
        } else if is_large {
            details::put(&path, &place.path)?;
        }
        // This can make it read-only, so it has to be last.
        details::set(&file, details);
        Ok(())
    });
    if let Err(e) = result {
        // Do not leave a file that looks as if it was complete.
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(file)
}

#[cfg(test)]
mod tests;
